//! Sizing a bug report's `traffic.pcap`.
//!
//! A report is only useful if it can be attached to a GitHub
//! issue, so the pcap gets whatever the report's other files
//! leave of the target size, and says what it had to leave out.

#[cfg(feature = "capture")]
use std::sync::Arc;
#[cfg(feature = "capture")]
use std::time::Duration;

use serde::Serialize;

/// GitHub's limit for a file attached to an issue or comment.
/// A bug report is only useful if it can be attached, so reports
/// are sized to fit under it.
pub const GITHUB_ATTACHMENT_LIMIT_BYTES: u64 = 25 * 1000 * 1000;

/// Size a bug-report zip aims for: a megabyte under
/// `GITHUB_ATTACHMENT_LIMIT_BYTES`. The pcap gets whatever the
/// report's other files leave of it.
const REPORT_TARGET_BYTES: usize = 24 * 1000 * 1000;

/// Room left for what is sized only after the pcap is chosen:
/// `metadata.json` (which records the pcap's summary), any
/// `disconnect-cause.json`, and the zip's own headers. Each of
/// those is a few kilobytes.
pub(crate) const REPORT_OVERHEAD_BYTES: usize = 256 * 1024;

/// The least traffic a report keeps, even when its other files
/// (an unusually large screenshot) leave less than this of
/// `REPORT_TARGET_BYTES`. The zip is then over the target, and the
/// GUI says so when it saves it.
const MIN_REPORT_PCAP_BYTES: usize = 4 * 1024 * 1024;

/// pcap's file header, and the record header before each packet.
#[cfg(feature = "capture")]
const PCAP_FILE_HEADER_BYTES: usize = 24;
#[cfg(feature = "capture")]
const PCAP_RECORD_HEADER_BYTES: usize = 16;

/// What a report's `traffic.pcap` holds. Written to
/// `metadata.json` as `traffic_capture`, so an analyst can tell
/// traffic that was cut to fit the report from a session that
/// simply had no more.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct TrafficCaptureSummary {
    /// Bytes the pcap was allowed to use.
    pub budget_bytes: u64,
    /// Size of the `traffic.pcap` written.
    pub written_bytes: u64,
    /// Packets (TCP segments) in the pcap.
    pub packets_written: u64,
    /// Older packets in the ring buffer that were left out to
    /// stay within `budget_bytes`.
    pub packets_omitted: u64,
    /// Frame bytes of the packets left out.
    pub bytes_omitted: u64,
    /// Session uptime of the oldest packet kept: the capture
    /// covers from here to the report. `None` for an empty pcap.
    pub oldest_packet_secs: Option<f64>,
    /// True when older traffic was left out.
    pub truncated: bool,
}

/// Index of the oldest of `segments` (in time order) that a pcap
/// of `segments[start..]` can begin at and stay within
/// `budget_bytes`. The newest traffic is kept, since it is the
/// run-up to whatever the report is about.
///
/// The cut moves forward past any segments sharing a timestamp
/// with the newest one left out. A SPICE message too large for
/// one frame is several segments with one timestamp, and a pcap
/// holding only the tail of one would not decode.
#[cfg(feature = "capture")]
fn newest_within_budget(segments: &[(Duration, Arc<[u8]>)], budget_bytes: usize) -> usize {
    let mut used = PCAP_FILE_HEADER_BYTES;
    let mut start = segments.len();
    while start > 0 {
        let cost = PCAP_RECORD_HEADER_BYTES + segments[start - 1].1.len();
        if used + cost > budget_bytes {
            break;
        }
        used += cost;
        start -= 1;
    }
    if start > 0 {
        let cut = segments[start - 1].0;
        while start < segments.len() && segments[start].0 == cut {
            start += 1;
        }
    }
    start
}

/// Write the newest of `segments` that fit in `budget_bytes` as a
/// pcap, and say what was kept and what was left out.
#[cfg(feature = "capture")]
pub(super) fn write_newest_pcap(
    segments: &[(Duration, Arc<[u8]>)],
    budget_bytes: usize,
) -> Option<(Vec<u8>, TrafficCaptureSummary)> {
    use pcap_file::pcap::{PcapPacket, PcapWriter};

    let start = newest_within_budget(segments, budget_bytes);
    let (omitted, kept) = segments.split_at(start);

    let mut output = Vec::new();
    let written: Result<(), pcap_file::pcap::PcapError> = (|| {
        let mut pcap = PcapWriter::with_header(&mut output, crate::capture::pcap_header())?;
        for (ts, seg) in kept {
            pcap.write_packet(&PcapPacket::new(*ts, seg.len() as u32, &seg[..])?)?;
        }
        Ok(())
    })();
    // A packet the pcap refuses, whether on construction or on write,
    // would leave a pcap that silently disagrees with the summary
    // below, so the report goes without one.
    if let Err(e) = written {
        tracing::warn!(
            "bugreport: traffic.pcap left out, the pcap writer failed: {}",
            e
        );
        return None;
    }

    let summary = TrafficCaptureSummary {
        budget_bytes: budget_bytes as u64,
        written_bytes: output.len() as u64,
        packets_written: kept.len() as u64,
        packets_omitted: omitted.len() as u64,
        bytes_omitted: omitted.iter().map(|(_, seg)| seg.len() as u64).sum(),
        oldest_packet_secs: kept.first().map(|(ts, _)| ts.as_secs_f64()),
        truncated: !omitted.is_empty(),
    };
    Some((output, summary))
}

/// The pcap budget for a report whose other files come to
/// `other_bytes`: what they leave of `REPORT_TARGET_BYTES`, but
/// never less than `MIN_REPORT_PCAP_BYTES`.
pub(crate) fn report_pcap_budget(other_bytes: usize) -> usize {
    REPORT_TARGET_BYTES
        .saturating_sub(other_bytes)
        .max(MIN_REPORT_PCAP_BYTES)
}

/// The size of the zip at `path` when it is over
/// `GITHUB_ATTACHMENT_LIMIT_BYTES`, so the caller can tell the
/// user it can't be attached to an issue as it is. `None` when it
/// fits, or its size can't be read.
pub fn oversized_for_attachment(path: &std::path::Path) -> Option<u64> {
    let size = std::fs::metadata(path).ok()?.len();
    (size > GITHUB_ATTACHMENT_LIMIT_BYTES).then_some(size)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "capture")]
    use crate::bugreport::{BugReport, BugReportType};
    use crate::testsupport::temp_dir;
    #[cfg(feature = "capture")]
    use crate::testsupport::{stub_metrics, zip_entry_bytes, TestSources};
    #[cfg(feature = "capture")]
    use crate::traffic::TrafficBuffers;
    #[cfg(feature = "capture")]
    use serde_json::json;

    /// `n` one-segment packets of `len` bytes, a millisecond apart.
    #[cfg(feature = "capture")]
    fn segments(n: u64, len: usize) -> Vec<(Duration, Arc<[u8]>)> {
        (0..n)
            .map(|i| (Duration::from_millis(i), Arc::from(vec![0u8; len])))
            .collect()
    }

    #[cfg(feature = "capture")]
    #[test]
    fn newest_within_budget_keeps_everything_that_fits() {
        let segs = segments(10, 100);
        let whole = PCAP_FILE_HEADER_BYTES + 10 * (PCAP_RECORD_HEADER_BYTES + 100);
        assert_eq!(newest_within_budget(&segs, whole), 0);
        assert_eq!(newest_within_budget(&segs, usize::MAX), 0);
    }

    #[cfg(feature = "capture")]
    #[test]
    fn newest_within_budget_leaves_out_the_oldest() {
        let segs = segments(10, 100);
        // Room for exactly three packets, and one byte short of four.
        let three = PCAP_FILE_HEADER_BYTES + 3 * (PCAP_RECORD_HEADER_BYTES + 100);
        assert_eq!(newest_within_budget(&segs, three), 7);
        assert_eq!(
            newest_within_budget(&segs, three + PCAP_RECORD_HEADER_BYTES + 99),
            7
        );
        // Not even one packet fits.
        assert_eq!(newest_within_budget(&segs, PCAP_FILE_HEADER_BYTES), 10);
    }

    #[cfg(feature = "capture")]
    #[test]
    fn newest_within_budget_never_keeps_part_of_a_message() {
        // A message split into three segments shares one timestamp:
        // segments 4, 5 and 6 here.
        let mut segs = segments(10, 100);
        segs[5].0 = segs[4].0;
        segs[6].0 = segs[4].0;
        // Room for five packets would start at segment 5, inside the
        // message. The cut moves past the whole of it instead.
        let five = PCAP_FILE_HEADER_BYTES + 5 * (PCAP_RECORD_HEADER_BYTES + 100);
        assert_eq!(newest_within_budget(&segs, five), 7);
    }

    #[cfg(feature = "capture")]
    #[test]
    fn drain_within_budget_keeps_the_newest_and_says_so() {
        let buffers = TrafficBuffers::new();
        for i in 0..200u16 {
            let mut msg = vec![0u8; 1000];
            msg[..2].copy_from_slice(&i.to_le_bytes());
            buffers.record_received("display", 302, "draw_copy", &msg);
        }

        let (whole, summary) = buffers
            .drain_channel_pcap_within("display", usize::MAX)
            .unwrap();
        assert!(!summary.truncated);
        assert_eq!(summary.packets_written, 200);
        assert_eq!(summary.packets_omitted, 0);
        assert_eq!(summary.written_bytes, whole.len() as u64);

        let budget = whole.len() / 4;
        let (pcap, summary) = buffers
            .drain_channel_pcap_within("display", budget)
            .unwrap();
        assert!(summary.truncated);
        assert!(pcap.len() <= budget);
        assert_eq!(summary.written_bytes, pcap.len() as u64);
        assert_eq!(summary.budget_bytes, budget as u64);
        assert_eq!(summary.packets_written + summary.packets_omitted, 200);
        assert!(summary.packets_written > 0);
        assert!(summary.bytes_omitted > 0);

        // What was kept is the tail of the whole capture: the newest
        // packets, ending with the last one recorded.
        assert!(whole.ends_with(&pcap[PCAP_FILE_HEADER_BYTES..]));
        let oldest = summary.oldest_packet_secs.unwrap();
        let entries = buffers.display.lock().unwrap();
        let first_kept = &entries.entries()[summary.packets_omitted as usize];
        assert_eq!(oldest, first_kept.timestamp.as_secs_f64());
    }

    #[test]
    fn report_pcap_budget_is_what_the_other_files_leave() {
        assert_eq!(report_pcap_budget(0), REPORT_TARGET_BYTES);
        assert_eq!(
            report_pcap_budget(5_000_000),
            REPORT_TARGET_BYTES - 5_000_000
        );
        // A huge screenshot still leaves the report some traffic.
        assert_eq!(report_pcap_budget(30_000_000), MIN_REPORT_PCAP_BYTES);
    }

    /// The case from #563: a full 32 MiB display ring made a 32 MB
    /// Display report, too big to attach to a GitHub issue.
    #[cfg(feature = "capture")]
    #[test]
    fn display_report_with_a_full_ring_fits_a_github_attachment() {
        let src = TestSources::new();
        // 30 MB of large display messages, each split into two
        // segments, all of which the 32 MiB ring keeps.
        for _ in 0..300 {
            src.traffic
                .record_received("display", 302, "draw_copy", &vec![7u8; 100_000]);
        }
        assert!(src.traffic.display.lock().unwrap().total_bytes() > REPORT_TARGET_BYTES);

        let pixels = vec![0u8; 4 * 4 * 4];
        let report = BugReport::assemble(
            BugReportType::Display,
            "full ring".to_string(),
            None,
            "10.0.0.1:5900",
            &src.traffic,
            &src.snapshots,
            &src.app_snapshot,
            &src.notifications,
            Some((&pixels, 4, 4)),
            stub_metrics(),
            None,
            None,
        )
        .unwrap();

        let metadata: serde_json::Value = serde_json::from_str(&report.metadata_json).unwrap();
        let capture = &metadata["traffic_capture"];
        assert_eq!(capture["truncated"], json!(true));
        assert!(capture["packets_omitted"].as_u64().unwrap() > 0);
        assert!(capture["written_bytes"].as_u64().unwrap() > MIN_REPORT_PCAP_BYTES as u64);

        let tmp = temp_dir();
        let path = report.write_zip(tmp.path()).unwrap();
        let size = std::fs::metadata(&path).unwrap().len();
        assert!(size <= REPORT_TARGET_BYTES as u64, "zip is {size} bytes");
        assert_eq!(oversized_for_attachment(&path), None);

        // Every packet the summary counts is in the pcap and parses,
        // including each message's first, full-size segment, which a
        // 65535-byte snaplen used to make the writer drop.
        let pcap = zip_entry_bytes(&path, "traffic.pcap");
        let mut reader = pcap_file::pcap::PcapReader::new(&pcap[..]).unwrap();
        let mut packets = 0u64;
        while let Some(packet) = reader.next_packet() {
            packet.unwrap();
            packets += 1;
        }
        assert_eq!(packets, capture["packets_written"].as_u64().unwrap());
        // Whole messages only: two segments each.
        assert_eq!(packets % 2, 0);
    }

    #[test]
    fn oversized_for_attachment_reports_only_what_is_over_the_limit() {
        let dir = temp_dir();
        let tmp = dir.path();

        let small = tmp.join("small.zip");
        std::fs::write(&small, b"small").unwrap();
        assert_eq!(oversized_for_attachment(&small), None);

        // Sparse, so the test writes no 25 MB.
        let big = tmp.join("big.zip");
        let file = std::fs::File::create(&big).unwrap();
        file.set_len(GITHUB_ATTACHMENT_LIMIT_BYTES + 1).unwrap();
        assert_eq!(
            oversized_for_attachment(&big),
            Some(GITHUB_ATTACHMENT_LIMIT_BYTES + 1)
        );

        assert_eq!(oversized_for_attachment(&tmp.join("missing.zip")), None);
    }
}
