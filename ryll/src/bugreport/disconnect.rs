//! Disconnect diagnostics for bug reports: why a channel ended and the
//! per-channel snapshot embedded in a disconnect report.
//!
//! Only `app/`'s disconnect-snapshot hook builds a `DisconnectCause`, and
//! `app/` is gated behind the `gui` feature, so a
//! `--no-default-features` build compiles these types without
//! constructing them.  Suppress that at the module level only on slim
//! builds so the code stays compiled (and therefore type-checked)
//! without poisoning `-D warnings`.

#![cfg_attr(not(feature = "gui"), allow(dead_code))]

use std::collections::BTreeMap;

use serde::Serialize;

use shakenfist_spice_renderer::snapshots::ChannelSnapshots;

/// Per-channel diagnostic snapshot embedded in
/// `disconnect-cause.json`. Lets a maintainer reading the zip
/// compare the channel that fired the disconnect against the
/// other channels' last-known state — were they all silent at
/// the same time, or just the one that dropped?
#[derive(Debug, Clone, Default, Serialize)]
pub struct PerChannelDiagnostics {
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub last_recv_ts_secs: Option<f64>,
    pub last_send_ts_secs: Option<f64>,
    pub ping_recv_count: u32,
    pub pong_send_count: u32,
    pub last_ping_recv_ts_secs: Option<f64>,
    /// Whether the channel had ended when the report was written.
    pub state: ChannelState,
    /// How it ended, as in [`DisconnectCause::disconnect_kind`], when
    /// `state` is `ended`.
    pub ended_by: Option<String>,
    /// Session uptime when it ended, when `state` is `ended`.
    pub ended_at_secs: Option<f64>,
}

/// A channel's state when a disconnect report was written, as far as
/// the app had heard. The report is written once the UI frame's queued
/// events are handled, so a channel whose end arrived in a later frame
/// is still `Open` here.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelState {
    /// No end reported yet. The channel was up, as far as ryll knew.
    #[default]
    Open,
    /// The channel reported that it ended.
    Ended,
    /// No end reported, and nothing ever received: most likely a
    /// channel the server never offered, such as USB or WebDAV.
    NoTraffic,
}

/// How and when one channel ended, kept by the app for the session so
/// a disconnect report can say which channels were still up.
#[derive(Debug, Clone, PartialEq)]
pub struct ChannelEnd {
    /// As in [`DisconnectCause::disconnect_kind`].
    pub kind: String,
    /// Session uptime when it ended.
    pub at_secs: f64,
}

/// Structured cause record for an auto-disconnect bug report.
/// Goal: a maintainer reading the resulting zip should be able
/// to tell which side dropped the connection and what each
/// channel was doing at the moment of failure, without having
/// to re-run the session.
#[derive(Debug, Clone, Serialize)]
pub struct DisconnectCause {
    /// Channel name that fired the disconnect signal. Both
    /// `ChannelEvent::Disconnected` and `ChannelEvent::Error`
    /// carry a structured `ChannelType`, so attribution is
    /// always known.
    pub channel: String,
    /// Free-form cause / reason captured at the disconnect
    /// site (the `info!`/`error!` log line text).
    pub error_message: String,
    /// `std::io::ErrorKind` debug string when known. None for
    /// EOF / clean close / our own keepalive timeout.
    pub error_kind: Option<String>,
    /// How the connection ended:
    /// - `ServerClosed`: a read returned no bytes, so the server
    ///   closed the socket cleanly;
    /// - `ServerAnnounced`: the server sent the main channel's
    ///   `DISCONNECTING`;
    /// - `KeepaliveTimeout`: the main channel heard nothing for its
    ///   keepalive timeout, and ryll gave up;
    /// - `Error`: the channel failed, as `error_message` says;
    /// - `ConnectFailed`: a connection attempt failed.
    pub disconnect_kind: String,
    /// True if the main-channel client-side keepalive timeout
    /// (`main_channel.rs`, 30 s) fired. Distinguishes "we
    /// timed ourselves out" from a real EOF/RST.
    pub keepalive_timeout_fired: bool,
    /// Session uptime at the moment of failure.
    pub session_uptime_secs: f64,
    /// Per-channel last-known state. Keys are channel names
    /// ("main", "display", "inputs", "cursor", "playback",
    /// "usbredir", "webdav").
    pub per_channel: BTreeMap<String, PerChannelDiagnostics>,
}

impl DisconnectCause {
    /// Snapshot every channel's last-known diagnostic state into
    /// a `BTreeMap` keyed by channel name. Used by the
    /// disconnect-snapshot hook to populate
    /// `DisconnectCause::per_channel`.
    pub fn collect_per_channel(
        snapshots: &ChannelSnapshots,
        ends: &BTreeMap<String, ChannelEnd>,
    ) -> BTreeMap<String, PerChannelDiagnostics> {
        let mut out = BTreeMap::new();
        if let Ok(s) = snapshots.main.lock() {
            out.insert(
                "main".to_string(),
                PerChannelDiagnostics {
                    bytes_in: s.bytes_in,
                    bytes_out: s.bytes_out,
                    last_recv_ts_secs: s.last_recv_ts_secs,
                    last_send_ts_secs: s.last_send_ts_secs,
                    ping_recv_count: s.ping_recv_count,
                    pong_send_count: s.pong_send_count,
                    last_ping_recv_ts_secs: s.last_ping_recv_ts_secs,
                    ..Default::default()
                },
            );
        }
        if let Ok(s) = snapshots.display.lock() {
            out.insert(
                "display".to_string(),
                PerChannelDiagnostics {
                    bytes_in: s.bytes_in,
                    bytes_out: s.bytes_out,
                    last_recv_ts_secs: s.last_recv_ts_secs,
                    last_send_ts_secs: s.last_send_ts_secs,
                    ping_recv_count: s.ping_recv_count,
                    pong_send_count: s.pong_send_count,
                    last_ping_recv_ts_secs: s.last_ping_recv_ts_secs,
                    ..Default::default()
                },
            );
        }
        if let Ok(s) = snapshots.inputs.lock() {
            out.insert(
                "inputs".to_string(),
                PerChannelDiagnostics {
                    bytes_in: s.bytes_in,
                    bytes_out: s.bytes_out,
                    last_recv_ts_secs: s.last_recv_ts_secs,
                    last_send_ts_secs: s.last_send_ts_secs,
                    ping_recv_count: s.ping_recv_count,
                    pong_send_count: s.pong_send_count,
                    last_ping_recv_ts_secs: s.last_ping_recv_ts_secs,
                    ..Default::default()
                },
            );
        }
        if let Ok(s) = snapshots.cursor.lock() {
            out.insert(
                "cursor".to_string(),
                PerChannelDiagnostics {
                    bytes_in: s.bytes_in,
                    bytes_out: s.bytes_out,
                    last_recv_ts_secs: s.last_recv_ts_secs,
                    last_send_ts_secs: s.last_send_ts_secs,
                    ping_recv_count: s.ping_recv_count,
                    pong_send_count: s.pong_send_count,
                    last_ping_recv_ts_secs: s.last_ping_recv_ts_secs,
                    ..Default::default()
                },
            );
        }
        if let Ok(s) = snapshots.playback.lock() {
            out.insert(
                "playback".to_string(),
                PerChannelDiagnostics {
                    bytes_in: s.bytes_in,
                    bytes_out: s.bytes_out,
                    last_recv_ts_secs: s.last_recv_ts_secs,
                    last_send_ts_secs: s.last_send_ts_secs,
                    ping_recv_count: s.ping_recv_count,
                    pong_send_count: s.pong_send_count,
                    last_ping_recv_ts_secs: s.last_ping_recv_ts_secs,
                    ..Default::default()
                },
            );
        }
        if let Ok(s) = snapshots.usbredir.lock() {
            out.insert(
                "usbredir".to_string(),
                PerChannelDiagnostics {
                    bytes_in: s.bytes_in,
                    bytes_out: s.bytes_out,
                    last_recv_ts_secs: s.last_recv_ts_secs,
                    last_send_ts_secs: s.last_send_ts_secs,
                    ping_recv_count: s.ping_recv_count,
                    pong_send_count: s.pong_send_count,
                    last_ping_recv_ts_secs: s.last_ping_recv_ts_secs,
                    ..Default::default()
                },
            );
        }
        if let Ok(s) = snapshots.webdav.lock() {
            out.insert(
                "webdav".to_string(),
                PerChannelDiagnostics {
                    bytes_in: s.bytes_in,
                    bytes_out: s.bytes_out,
                    last_recv_ts_secs: s.last_recv_ts_secs,
                    last_send_ts_secs: s.last_send_ts_secs,
                    ping_recv_count: s.ping_recv_count,
                    pong_send_count: s.pong_send_count,
                    last_ping_recv_ts_secs: s.last_ping_recv_ts_secs,
                    ..Default::default()
                },
            );
        }
        for (name, diag) in out.iter_mut() {
            diag.set_state(ends.get(name));
        }
        out
    }
}

impl PerChannelDiagnostics {
    /// Fill in `state` from the channel's end, if it has one.
    fn set_state(&mut self, end: Option<&ChannelEnd>) {
        match end {
            Some(end) => {
                self.state = ChannelState::Ended;
                self.ended_by = Some(end.kind.clone());
                self.ended_at_secs = Some(end.at_secs);
            }
            None if self.bytes_in == 0 && self.last_recv_ts_secs.is_none() => {
                self.state = ChannelState::NoTraffic;
            }
            None => self.state = ChannelState::Open,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_collect_per_channel_round_trips_keepalive_and_traffic() {
        let snapshots = ChannelSnapshots::new();
        {
            let mut s = snapshots.main.lock().unwrap();
            s.bytes_in = 1234;
            s.bytes_out = 5678;
            s.last_recv_ts_secs = Some(12.5);
            s.last_send_ts_secs = Some(11.5);
            s.ping_recv_count = 3;
            s.pong_send_count = 3;
            s.last_ping_recv_ts_secs = Some(12.5);
            s.keepalive_timeout_fired = true;
        }
        {
            let mut s = snapshots.display.lock().unwrap();
            s.bytes_in = 99;
        }

        let per_channel = DisconnectCause::collect_per_channel(&snapshots, &BTreeMap::new());
        let main = per_channel.get("main").expect("main entry missing");
        assert_eq!(main.bytes_in, 1234);
        assert_eq!(main.bytes_out, 5678);
        assert_eq!(main.last_recv_ts_secs, Some(12.5));
        assert_eq!(main.ping_recv_count, 3);
        assert_eq!(main.pong_send_count, 3);

        // keepalive_timeout_fired isn't in PerChannelDiagnostics; it
        // is read separately at the disconnect site, but we verify
        // here that the snapshot retains the flag the caller set.
        assert!(snapshots.main.lock().unwrap().keepalive_timeout_fired);

        // Every channel name should appear, even ones we didn't touch.
        for ch in [
            "main", "display", "inputs", "cursor", "playback", "usbredir", "webdav",
        ] {
            assert!(per_channel.contains_key(ch), "per_channel missing {}", ch);
        }
    }

    /// A channel that reported its end says how and when; one that
    /// carried traffic and reported nothing is open; one that never
    /// received anything is told apart from both.
    #[test]
    fn test_collect_per_channel_marks_each_channels_state() {
        let snapshots = ChannelSnapshots::new();
        {
            let mut s = snapshots.inputs.lock().unwrap();
            s.bytes_in = 9686;
            s.last_recv_ts_secs = Some(356.8);
        }
        {
            let mut s = snapshots.display.lock().unwrap();
            s.bytes_in = 61_065_200;
            s.last_recv_ts_secs = Some(358.2);
        }
        let mut ends = BTreeMap::new();
        ends.insert(
            "inputs".to_string(),
            ChannelEnd {
                kind: "ServerClosed".to_string(),
                at_secs: 358.3,
            },
        );

        let per_channel = DisconnectCause::collect_per_channel(&snapshots, &ends);

        let inputs = &per_channel["inputs"];
        assert_eq!(inputs.state, ChannelState::Ended);
        assert_eq!(inputs.ended_by.as_deref(), Some("ServerClosed"));
        assert_eq!(inputs.ended_at_secs, Some(358.3));
        let display = &per_channel["display"];
        assert_eq!(display.state, ChannelState::Open);
        assert_eq!(display.ended_by, None);
        assert_eq!(per_channel["usbredir"].state, ChannelState::NoTraffic);
    }
}
