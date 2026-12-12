/// Auto-snapshot bug-report mode.
///
/// When `--auto-snapshot-interval N` is set, a background task fires a
/// complete `BugReport` every N seconds into a rolling
/// `<bug-report-dir>/auto-snapshots/` subdirectory. The rolling cap is
/// enforced by pruning the oldest zips once the count exceeds
/// `--auto-snapshot-cap` (default 20) or the directory exceeds
/// `DEFAULT_AUTO_SNAPSHOT_BYTE_CAP`, whichever binds first.
///
/// The task runs on its own tokio runtime in a dedicated std::thread so
/// the GUI thread is never blocked. All data it needs is Arc'd — the
/// same `Arc<TrafficBuffers>`, `ChannelSnapshots` (internally
/// Arc-backed), `Arc<Mutex<AppSnapshot>>`, and `SharedNotifications`
/// that the GUI and connection threads already share.
///
/// Error handling:
///   - write_zip failures: always `warn!`. A `NotifySeverity::Warn`
///     notification is pushed once per 5-minute window so the operator
///     knows something is wrong without being spammed.
///   - prune failures: `warn!` only; the interval loop continues. Two
///     exceptions, both because an absent path is routine rather than
///     a fault (see `path_is_absent`): a directory that does not exist
///     yet logs at `debug`, which is every run's startup listing, and
///     a zip another process removed before the prune reached it is
///     not a failure at all. A prune that could not list the
///     directory returns `None` and leaves the on-disk reading
///     standing, rather than overwriting it with a zero nothing
///     measured.
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tracing::{debug, info, warn};

use crate::bugreport::{BugReport, BugReportType};
use crate::notifications::{NotificationEntry, NotificationSource, SharedNotifications};
use crate::snapshot::AppSnapshot;
use crate::traffic::TrafficBuffers;
use shakenfist_spice_protocol::NotifySeverity;
use shakenfist_spice_renderer::snapshots::ChannelSnapshots;

/// Default rolling cap on the number of auto-snapshot zips kept on disk.
pub const DEFAULT_AUTO_SNAPSHOT_CAP: usize = 20;

/// Default rolling cap on the total bytes of auto-snapshot zips kept on
/// disk, in bytes.
///
/// Every report's pcap is trimmed to fit `REPORT_TARGET_BYTES` (24 MB),
/// and an auto-snapshot has no screenshot to push it over, so 20
/// full-size snapshots come to about 480 MB and the count cap binds in
/// busy and quiet sessions alike. 512 MiB is a backstop for the case
/// that budget does not cover: a snapshot that goes over it, which the
/// 4 MiB pcap floor allows only when the other files are unexpectedly
/// large.
pub const DEFAULT_AUTO_SNAPSHOT_BYTE_CAP: u64 = 512 * 1024 * 1024;

/// Cool-down between failure notifications so a persistent error (e.g.
/// disk full) does not spam the operator notification panel.
const FAILURE_NOTIFY_COOLDOWN: Duration = Duration::from_secs(5 * 60);

/// State bundle for the auto-snapshot interval task.
///
/// Constructed at each session bring-up (after `SessionInitialized`)
/// and moved into the background thread. All handles are cheap to
/// clone (Arc) so no extra locking is required at construction time.
///
/// The `cancel` flag is owned by the spawning `RyllApp` and used to
/// retire this task on reconnect — the app stores the same `Arc`
/// alongside its `AutoSnapshotState`, sets it to `true` before
/// constructing a fresh state with new `traffic` / `channel_snapshots`
/// Arcs on reconnect, then re-spawns. Without the retire-and-respawn
/// pattern the first task would continue holding Arcs to the previous
/// session's TrafficBuffers and ChannelSnapshots (which `reconnect()`
/// replaces with fresh instances), so every subsequent zip would
/// capture empty / stale data from a session that no longer exists.
pub struct AutoSnapshotState {
    pub traffic: Arc<TrafficBuffers>,
    pub channel_snapshots: ChannelSnapshots,
    pub app_snapshot: Arc<Mutex<AppSnapshot>>,
    pub notifications: SharedNotifications,
    pub target: String,
    /// Resolved output directory: `<bug_report_dir>/auto-snapshots/`.
    pub output_dir: PathBuf,
    pub interval: Duration,
    pub cap: usize,
    /// Byte budget for `output_dir`, enforced alongside `cap` on every
    /// prune. See `DEFAULT_AUTO_SNAPSHOT_BYTE_CAP` for why a count cap
    /// alone is not enough.
    pub byte_cap: u64,
    /// Shutdown signal. Polled between snapshot ticks; when set to
    /// `true`, the loop exits cleanly at the next interval boundary
    /// (or sooner — see `wait_with_cancel`). Set by `RyllApp` on
    /// reconnect to retire this task before respawning a fresh one
    /// with new state Arcs.
    pub cancel: Arc<AtomicBool>,
}

/// Generate a filesystem-safe filename for an auto-snapshot zip.
///
/// Format: `ryll-auto-snapshot-<utc-iso-safe>-T+<uptime_secs>.zip`
/// where `<utc-iso-safe>` is the current UTC time with colons replaced
/// by hyphens for filesystem portability.
///
/// Example: `ryll-auto-snapshot-2026-05-18T20-37-42Z-T+47.3s.zip`
pub fn auto_snapshot_filename(uptime_secs: f64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs();
    let ts = format_utc_iso_safe(now);
    format!("ryll-auto-snapshot-{}-T+{:.1}s.zip", ts, uptime_secs)
}

/// Format a unix timestamp as a filesystem-safe ISO-8601 UTC string
/// (colons replaced with hyphens so the name is valid on every OS).
///
/// Example: 1747600662 → "2026-05-18T20-37-42Z"
fn format_utc_iso_safe(unix_secs: u64) -> String {
    let s = unix_secs % 60;
    let m = (unix_secs / 60) % 60;
    let h = (unix_secs / 3600) % 24;
    let total_days = unix_secs / 86400;
    let (y, mo, d) = days_to_ymd(total_days);
    format!("{:04}-{:02}-{:02}T{:02}-{:02}-{:02}Z", y, mo, d, h, m, s)
}

/// Convert a count of days since the Unix epoch (1970-01-01) to a
/// (year, month, day) tuple in the proleptic Gregorian calendar.
/// Month is 1-based (1 = January).
///
/// Algorithm from http://www.howardhinnant.com/date_algorithms.html
/// "Civil from days" — public domain.
fn days_to_ymd(days: u64) -> (u64, u64, u64) {
    let z = days as i64 + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y as u64, m, d)
}

/// What a prune did, and what it left behind.
///
/// `remaining` is why this is a struct rather than a count: it is the
/// number of auto-snapshot zips on disk after the prune, which the
/// stats bar renders over the retention cap. Only a listing of the
/// directory knows it, because the directory can hold zips this
/// session did not write -- an operator reusing one `--bug-report-dir`
/// across restarts inherits the last run's -- so no counter of this
/// session's writes can be turned into it. See issue #433.
///
/// Deliberately not `Default`. The whole point of the
/// `Option<PruneOutcome>` [`prune_to_cap`] returns is that
/// `remaining: 0` cannot stand in for "could not list the directory",
/// and a `Default` impl would let a future `prune_to_cap(..)
/// .unwrap_or_default()` compile and reintroduce exactly that. Without
/// one, the mistake is a compile error rather than a doc comment
/// nobody reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PruneOutcome {
    /// Files this prune deleted. Not the same as files it took off
    /// disk: a zip someone else removed between the listing and the
    /// removal is gone without this prune having deleted it, so it
    /// lowers `remaining` without raising this.
    pub deleted: usize,
    /// Files left in the directory afterwards.
    pub remaining: usize,
}

/// Whether a filesystem error on a path in the output directory means
/// the path simply is not there, as opposed to being there and
/// refusing us.
///
/// Both of this module's filesystem failure paths turn on it, and both
/// read an absence as routine rather than as a fault:
///
///   - A `read_dir` that cannot find the directory. The startup
///     seeding listing runs before the first tick's `create_dir_all`,
///     so on a first run -- or any run with a fresh
///     `--bug-report-dir` -- `NotFound` is the expected answer, and
///     warning about it would put `cannot read output dir` in the log
///     of a perfectly healthy startup.
///   - A `remove_file` that cannot find the zip it was pruning. A
///     second ryll on the same directory, or an operator tidying up,
///     can take it between [`list_auto_snapshots`] and the removal.
///     The zip is not on disk, so counting it as deleted is the
///     honest reading; counting it as remaining reports a file that
///     is gone, and warning reports a success as a failure.
///
/// Every other error means the path is there and we could not act on
/// it, which is worth saying out loud at every call site.
///
/// A named predicate rather than an inline `== NotFound` because what
/// a healthy session is allowed to log, and what counts as on disk,
/// are decisions -- and this is where a test can hold them.
fn path_is_absent(kind: std::io::ErrorKind) -> bool {
    kind == std::io::ErrorKind::NotFound
}

/// The auto-snapshot zips in `dir`, as `(path, size in bytes)` sorted
/// lexicographically by filename.
///
/// Lex order equals chronological order by construction: the filename
/// embeds a UTC timestamp as its leading component.
///
/// Shared by [`prune_to_cap`] and by the one listing
/// [`run_auto_snapshot_loop`] takes before its first tick, so the
/// definition of "an auto-snapshot zip in this directory" lives in one
/// place. A file that disappears between `read_dir` and its metadata
/// call (an operator tidying up, a second ryll on the same directory)
/// is dropped rather than counted at zero. An unreadable directory
/// yields `None`, which callers distinguish from an empty one.
///
/// `context` names the caller in the log line, because the two reach
/// here at very different moments and only one of them can legitimately
/// find no directory.
///
/// A failure [`path_is_absent`] calls an absence logs at `debug`;
/// anything else logs at `warn`.
fn list_auto_snapshots(dir: &std::path::Path, context: &str) -> Option<Vec<(PathBuf, u64)>> {
    let mut files: Vec<(PathBuf, u64)> = match std::fs::read_dir(dir) {
        Ok(rd) => rd
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_str()
                    .map(|n| n.starts_with("ryll-auto-snapshot-") && n.ends_with(".zip"))
                    .unwrap_or(false)
            })
            .filter_map(|e| e.metadata().ok().map(|m| (e.path(), m.len())))
            .collect(),
        Err(e) if path_is_absent(e.kind()) => {
            debug!(
                "auto-snapshot: output dir {} is not there yet ({}): {}",
                dir.display(),
                context,
                e
            );
            return None;
        }
        Err(e) => {
            warn!(
                "auto-snapshot: cannot read output dir {} ({}): {}",
                dir.display(),
                context,
                e
            );
            return None;
        }
    };
    files.sort();
    Some(files)
}

/// Prune the oldest auto-snapshot zips in `dir` until at most `cap`
/// files remain and their combined size is at most `byte_cap` bytes.
///
/// Returns a [`PruneOutcome`]: the files this prune deleted, and the
/// files left in the directory afterwards. `None` when the directory
/// could not be listed, so nothing was deleted and nothing is *known*
/// about what is on disk -- which is not the same as knowing the
/// directory is empty, and callers must not conflate the two. A
/// `PruneOutcome { deleted: 0, remaining: 0 }` means a listing found an
/// empty directory.
///
/// Both budgets are enforced because neither alone bounds the
/// directory: a count cap says nothing about size (see
/// `DEFAULT_AUTO_SNAPSHOT_BYTE_CAP`), and a byte cap alone would let a
/// quiet session accumulate an unbounded number of tiny zips. Whichever
/// binds first decides how many files go.
///
/// The oldest go first: [`list_auto_snapshots`] returns them in
/// chronological order.
///
/// Errors from `std::fs::remove_file` are logged at `warn` level but do
/// not abort the prune — we delete as many as we can, and the next tick
/// retries whatever is still over budget. A zip [`path_is_absent`]
/// says was already gone is the exception: see [`prune_listed`].
pub fn prune_to_cap(dir: &std::path::Path, cap: usize, byte_cap: u64) -> Option<PruneOutcome> {
    // An unlistable directory is reported by the helper and yields
    // `None`, not a zero outcome: a fabricated `remaining: 0` would
    // overwrite a known on-disk count with the same kind of dishonest
    // number this module exists to stop rendering.
    let files = list_auto_snapshots(dir, "for pruning")?;
    Some(prune_listed(&files, cap, byte_cap))
}

/// Enforce both budgets over an already-taken listing.
///
/// Split from [`prune_to_cap`] so that `files` is an argument rather
/// than something a test has to arrange on disk. The case that needs
/// it is the one the listing cannot represent: an entry that was real
/// when the directory was read and is gone by the time
/// `remove_file` reaches it, because a second ryll on the same
/// directory or an operator tidying up took it in between. Passing a
/// path that does not exist *is* that race, with no second process to
/// orchestrate.
fn prune_listed(files: &[(PathBuf, u64)], cap: usize, byte_cap: u64) -> PruneOutcome {
    // Walk oldest-first, accruing the deletion set until what would
    // remain satisfies both budgets.
    let mut remaining_count = files.len();
    let mut remaining_bytes: u64 = files.iter().map(|(_, len)| *len).sum();
    let mut to_delete = 0usize;
    while to_delete < files.len() && (remaining_count > cap || remaining_bytes > byte_cap) {
        remaining_count -= 1;
        remaining_bytes = remaining_bytes.saturating_sub(files[to_delete].1);
        to_delete += 1;
    }

    // Two counts, not one, because they answer different questions:
    // `deleted` is what this prune removed and feeds the session's
    // lifetime prune counter, while a zip someone else removed is off
    // disk without this prune having pruned it. Only `remaining`
    // cares about the second.
    let mut deleted = 0usize;
    let mut already_gone = 0usize;
    for (path, len) in files.iter().take(to_delete) {
        match std::fs::remove_file(path) {
            Ok(()) => {
                debug!("auto-snapshot: pruned {} ({} bytes)", path.display(), len);
                deleted += 1;
            }
            // Already gone -- a second ryll on this directory, or an
            // operator tidying up, between the listing and this call.
            // The zip is off disk, which is the state the prune was
            // reaching for, so it lowers `remaining` and says so at
            // `debug`. Lumping it in with the failures would both warn
            // about a success and leave `remaining` claiming a file
            // that is not there.
            Err(e) if path_is_absent(e.kind()) => {
                debug!(
                    "auto-snapshot: {} was already gone when pruning: {}",
                    path.display(),
                    e
                );
                already_gone += 1;
            }
            Err(e) => {
                warn!("auto-snapshot: failed to prune {}: {}", path.display(), e);
            }
        }
    }
    PruneOutcome {
        deleted,
        // What the listing found, less everything that is no longer on
        // disk, so a `remove_file` that genuinely failed (EPERM,
        // EBUSY) is still counted as present -- which it is -- while
        // one that found the zip already gone is not.
        remaining: files.len() - deleted - already_gone,
    }
}

/// Yield until `cancel` becomes `true`. Polls every 500 ms so a
/// retire signal is acted on quickly even when `interval` is much
/// longer (the default auto-snapshot cadence is 30 s but operators
/// may use longer values for long-running sessions).
async fn wait_for_cancel(cancel: &AtomicBool) {
    while !cancel.load(Ordering::Relaxed) {
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Record the auto-snapshot zips already in `dir` on `app_snapshot`,
/// before any snapshot of this session's has been written.
///
/// `auto_snapshots_on_disk` is otherwise written only after a
/// successful write and prune, so it stays unset for a full interval
/// (60 s and up, for the sessions operators arm this on). The case
/// issue #433 is about -- an operator reusing one `--bug-report-dir`
/// across restarts -- is exactly the one where the directory already
/// holds `cap` zips at startup, so the stats bar would read
/// `Auto-snapshot: ?/20` with 20 zips on disk, and before the field
/// became an `Option`, the worse `Auto-snapshot: 0/20`: the same
/// dishonest number as the `97/20` that issue reported.
///
/// A listing, not a prune. Enforcing the budget is the write path's
/// job, and pruning here would delete the previous run's snapshots
/// before this session has written one of its own.
///
/// A directory that cannot be listed -- including the usual case of one
/// that does not exist yet, since this runs before the first tick's
/// `create_dir_all` -- leaves the field alone rather than asserting
/// zero; `list_auto_snapshots` has already logged it, at `debug` for a
/// missing directory and `warn` for an unreadable one.
///
/// Leaving it alone is not enough on its own: when this is the first
/// listing of the session and it fails, "alone" is whatever the field
/// started as. That is why the field is an `Option` rather than a
/// `u64` -- a directory whose mode bits permit a write but not a
/// `read_dir` lets every write succeed while every prune returns
/// `None`, so a `u64` would sit at its 0 default for the whole
/// session and render `Auto-snapshot: 0/20` over 20 real zips.
fn seed_on_disk_count(dir: &std::path::Path, app_snapshot: &Arc<Mutex<AppSnapshot>>) {
    let Some(files) = list_auto_snapshots(dir, "when seeding the on-disk count") else {
        return;
    };
    if let Ok(mut snap) = app_snapshot.lock() {
        snap.auto_snapshots_on_disk = Some(files.len() as u64);
    }
}

/// Record one completed write and the prune that followed it on
/// `app_snapshot`.
///
/// `prune` is `None` when the prune could not list the directory. The
/// write still happened, so `auto_snapshots_saved` advances either
/// way, but nothing was learned about the directory: a `None` leaves
/// `auto_snapshots_on_disk` standing at whatever the last successful
/// listing -- a previous prune, or [`seed_on_disk_count`] at startup --
/// found, or at `None` if none ever has, rather than overwriting it
/// with a zero no listing supports. A transient `read_dir` failure
/// (EMFILE, a permission change, the directory swapped under the
/// process) would otherwise render `Auto-snapshot: 0/20` with 20 zips
/// present: the same
/// dishonest number as the `97/20` of issue #433, arrived at from the
/// other direction.
///
/// `auto_snapshots_pruned` is likewise only advanced by a prune that
/// ran, since a prune that never listed deleted nothing.
///
/// A separate function from the loop because driving the loop body
/// costs a real tick, and a real tick assembles a whole `BugReport`:
/// this is where the choice lives, so this is what most of the tests
/// drive. One does pay for the tick, to pin the fact that the loop
/// calls this at all
/// (`run_auto_snapshot_loop_records_the_write_and_its_prune`).
fn record_write_and_prune(app_snapshot: &Arc<Mutex<AppSnapshot>>, prune: Option<PruneOutcome>) {
    let Ok(mut snap) = app_snapshot.lock() else {
        return;
    };
    snap.auto_snapshots_saved = snap.auto_snapshots_saved.saturating_add(1);
    if let Some(prune) = prune {
        snap.auto_snapshots_pruned = snap
            .auto_snapshots_pruned
            .saturating_add(prune.deleted as u64);
        // An absolute reading, not a delta: it is what the prune just
        // counted in the directory, so it stays right when the
        // directory holds zips from an earlier run. `Some` because a
        // prune that listed knows the answer, including when the
        // answer is a genuine zero.
        snap.auto_snapshots_on_disk = Some(prune.remaining as u64);
    }
}

/// Run the auto-snapshot interval loop.
///
/// This function is async and is intended to be called from a
/// `tokio::spawn`ed task within a dedicated std::thread. It loops until
/// `state.cancel` is set or the tokio runtime shuts down.
///
/// Before the first tick, one listing of `state.output_dir` seeds
/// `auto_snapshots_on_disk` so the stats bar is right about an
/// inherited directory from session start rather than from the first
/// write (issue #433).
///
/// Each tick:
///   1. Assemble a `BugReport` via `BugReport::new` (blocks ~2 s on a
///      `spawn_blocking` metrics sample — the tokio runtime stays
///      responsive because the sampling happens off the async executor).
///   2. Write the zip into `state.output_dir` with the auto-snapshot
///      filename scheme.
///   3. Prune the directory to `state.cap` files / `state.byte_cap` bytes.
///   4. Bump `auto_snapshots_saved`, and -- only if the prune managed
///      to list the directory -- `auto_snapshots_pruned` and
///      `auto_snapshots_on_disk` in `AppSnapshot`. A session where no
///      listing ever succeeds therefore leaves `auto_snapshots_on_disk`
///      at `None`, which the stats bar renders as `?/{cap}`.
///
/// On write failure: `warn!` always; push a `NotifySeverity::Warn`
/// notification at most once per `FAILURE_NOTIFY_COOLDOWN`.
pub async fn run_auto_snapshot_loop(state: AutoSnapshotState) {
    let mut interval = tokio::time::interval(state.interval);
    // Delay, not the default Burst: a tick that takes longer than
    // `state.interval` (a multi-hundred-MiB zip on slow storage) would
    // otherwise leave the loop running snapshots back to back with zero
    // idle, turning a cadence into a spin. Delay re-bases the schedule
    // from the moment the slow tick finished, so the operator always
    // gets at least `state.interval` of quiet between writes.
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Skip the first immediate tick so the operator gets the first
    // snapshot after a full interval (they just saw the startup
    // notification and the mode is freshly armed).
    interval.tick().await;

    seed_on_disk_count(&state.output_dir, &state.app_snapshot);

    let mut last_failure_notified_at: Option<Instant> = None;

    loop {
        // Race the interval tick against a cancel poll so retire
        // latency is bounded by the polling interval rather than
        // by `state.interval` (which can be 30 s or more).
        tokio::select! {
            _ = interval.tick() => {}
            _ = wait_for_cancel(&state.cancel) => {
                info!("auto-snapshot: cancel signalled — exiting loop");
                return;
            }
        }
        if state.cancel.load(Ordering::Relaxed) {
            info!("auto-snapshot: cancel signalled — exiting loop");
            return;
        }

        // Derive uptime from the traffic buffer's elapsed() clock
        // (same baseline used by the rest of the bug-report
        // infrastructure).
        let uptime_secs = state.traffic.elapsed().as_secs_f64();
        let description = format!("auto-snapshot T+{:.1}s", uptime_secs);
        let filename = auto_snapshot_filename(uptime_secs);

        let traffic_snap = state.traffic.clone();
        let channel_snap = state.channel_snapshots.clone();
        let app_snap_arc = state.app_snapshot.clone();
        let notifications_snap = state.notifications.clone();
        let host = state.target.clone();
        let output_dir = state.output_dir.clone();
        let cap = state.cap;
        let byte_cap = state.byte_cap;
        let filename_clone = filename.clone();

        // Assemble and write inside spawn_blocking so the 2-second
        // runtime-metrics sample doesn't stall the tokio executor.
        let result = tokio::task::spawn_blocking(move || {
            let report = BugReport::new(
                BugReportType::AutoSnapshot,
                description,
                None, // no region
                &host,
                &traffic_snap,
                &channel_snap,
                &app_snap_arc,
                &notifications_snap,
                None, // no surface pixels (screenshot out of scope for auto)
                None, // no explicit trigger timestamps
                None, // no precomputed screenshot PNG
            )?;

            std::fs::create_dir_all(&output_dir)?;
            report.write_zip_named(&output_dir, &filename_clone)
        })
        .await;

        let zip_path = match result {
            Ok(Ok(p)) => p,
            Ok(Err(e)) => {
                warn!("auto-snapshot: write failed: {}", e);
                let should_notify = last_failure_notified_at
                    .map(|t| t.elapsed() >= FAILURE_NOTIFY_COOLDOWN)
                    .unwrap_or(true);
                if should_notify {
                    if let Ok(mut guard) = state.notifications.lock() {
                        guard.push(NotificationEntry::new(
                            NotifySeverity::Warn,
                            NotificationSource::Internal,
                            format!("Auto-snapshot write failed: {}", e),
                        ));
                    }
                    last_failure_notified_at = Some(Instant::now());
                }
                continue;
            }
            Err(e) => {
                warn!("auto-snapshot: spawn_blocking panicked: {}", e);
                continue;
            }
        };
        debug!("auto-snapshot: wrote {}", zip_path.display());

        // Prune to cap, then update counters in AppSnapshot.
        //
        // This is blocking filesystem work (one read_dir, a stat per
        // zip, up to N remove_file) running directly on the async
        // executor rather than in spawn_blocking, which the module
        // discipline above otherwise calls for. Deliberate: this
        // runtime is dedicated to the auto-snapshot loop and its only
        // other resident is the 500 ms cancel poll, so a stall here
        // delays nothing but the retire latency, by well under one
        // poll interval for a directory of at most `cap` files.
        record_write_and_prune(
            &state.app_snapshot,
            prune_to_cap(&state.output_dir, cap, byte_cap),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    // ── filename generator ──────────────────────────────────

    #[test]
    fn auto_snapshot_filename_has_expected_prefix_and_suffix() {
        let name = auto_snapshot_filename(47.3);
        assert!(
            name.starts_with("ryll-auto-snapshot-"),
            "bad prefix: {}",
            name
        );
        // The uptime suffix must encode the value supplied.
        assert!(name.contains("T+47.3s"), "missing uptime in: {}", name);
        assert!(name.ends_with(".zip"), "bad suffix: {}", name);
    }

    #[test]
    fn auto_snapshot_filename_has_no_colons() {
        // Colons are illegal in Windows filenames; the format must use
        // hyphens instead.
        let name = auto_snapshot_filename(0.0);
        assert!(!name.contains(':'), "colon found in filename: {}", name);
    }

    // ── format_utc_iso_safe ─────────────────────────────────

    #[test]
    fn format_utc_iso_safe_known_timestamp() {
        // 2026-05-18 20:37:42 UTC = 1779136662 unix seconds.
        let s = format_utc_iso_safe(1779136662);
        // Should be 20 chars: "YYYY-MM-DDTHH-MM-SSZ"
        assert_eq!(s.len(), 20, "unexpected length: {}", s);
        assert!(s.ends_with('Z'), "missing Z suffix: {}", s);
        // No colons.
        assert!(!s.contains(':'), "colon in: {}", s);
        // Verify the specific value.
        assert_eq!(s, "2026-05-18T20-37-42Z", "wrong timestamp: {}", s);
    }

    // ── days_to_ymd ─────────────────────────────────────────

    #[test]
    fn days_to_ymd_epoch() {
        // Day 0 = 1970-01-01
        assert_eq!(days_to_ymd(0), (1970, 1, 1));
    }

    #[test]
    fn days_to_ymd_known_date() {
        // 2026-05-18: 1779136662 / 86400 = 20591 days (truncated).
        let (y, mo, d) = days_to_ymd(20591);
        assert_eq!((y, mo, d), (2026, 5, 18));
    }

    // ── listing failures ────────────────────────────────────

    /// A missing output directory is routine at startup; an
    /// unreadable one never is.
    ///
    /// The log level is the point. `seed_on_disk_count` runs before
    /// the first tick creates the directory, so treating `NotFound`
    /// as an error put `cannot read output dir: No such file or
    /// directory` at `warn` in the log of every healthy first run.
    /// The permission and I/O cases must stay loud, so this is not
    /// "ignore filesystem failures" -- and on the prune path the same
    /// distinction decides whether a zip counts as on disk, so a
    /// `PermissionDenied` widened into this predicate would make
    /// `remaining` undercount rather than merely go quiet.
    #[test]
    fn only_a_missing_path_counts_as_absent() {
        use std::io::ErrorKind;

        assert!(path_is_absent(ErrorKind::NotFound));

        for kind in [
            ErrorKind::PermissionDenied,
            ErrorKind::NotADirectory,
            ErrorKind::Other,
        ] {
            assert!(!path_is_absent(kind), "{:?} must still warn", kind);
        }
    }

    // ── prune_to_cap ────────────────────────────────────────

    /// Byte cap large enough never to bind, for the tests that
    /// exercise the count cap in isolation.
    const NO_BYTE_LIMIT: u64 = u64::MAX;

    /// Every test below prunes a directory it has just created, so a
    /// `None` outcome would mean the listing failed for a reason the
    /// test did not arrange. Unwrapping it is an assertion, not a
    /// convenience: `prune_to_cap_on_an_unlistable_dir_reports_nothing`
    /// is where `None` is the expected answer.
    const LISTED: &str = "a listable directory must yield a prune outcome";

    fn write_fake_zip(dir: &std::path::Path, name: &str) {
        write_fake_zip_sized(dir, name, 4);
    }

    /// Write a placeholder zip of exactly `bytes` bytes so the
    /// byte-budget arithmetic can be asserted against known sizes.
    fn write_fake_zip_sized(dir: &std::path::Path, name: &str, bytes: usize) {
        let path = dir.join(name);
        let mut f = std::fs::File::create(path).unwrap();
        f.write_all(&vec![b'x'; bytes]).unwrap();
    }

    #[test]
    fn prune_to_cap_removes_oldest_excess() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();

        // Create 25 fake zips (cap is 20, so 5 should be pruned).
        // Names are sortable: lexical order = chronological.
        for i in 0..25u32 {
            let name = format!("ryll-auto-snapshot-2026-05-18T00-00-{:02}Z-T+0.0s.zip", i);
            write_fake_zip(dir, &name);
        }

        let prune = prune_to_cap(dir, 20, NO_BYTE_LIMIT).expect(LISTED);
        assert_eq!(prune.deleted, 5, "expected 5 pruned, got {:?}", prune);
        assert_eq!(prune.remaining, 20, "expected 20 left, got {:?}", prune);

        // The 5 oldest (seconds 00..04) should be gone.
        for i in 0..5u32 {
            let name = format!("ryll-auto-snapshot-2026-05-18T00-00-{:02}Z-T+0.0s.zip", i);
            assert!(!dir.join(&name).exists(), "should have pruned {}", name);
        }
        // The 20 newest (seconds 05..24) should remain.
        for i in 5..25u32 {
            let name = format!("ryll-auto-snapshot-2026-05-18T00-00-{:02}Z-T+0.0s.zip", i);
            assert!(dir.join(&name).exists(), "should have kept {}", name);
        }
    }

    #[test]
    fn prune_to_cap_no_op_when_under_cap() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();

        for i in 0..5u32 {
            let name = format!("ryll-auto-snapshot-2026-05-18T00-00-{:02}Z-T+0.0s.zip", i);
            write_fake_zip(dir, &name);
        }

        let deleted = prune_to_cap(dir, 20, NO_BYTE_LIMIT).expect(LISTED).deleted;
        assert_eq!(deleted, 0);
    }

    #[test]
    fn prune_to_cap_ignores_non_matching_files() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();

        // Non-matching files should not count toward the cap or be pruned.
        write_fake_zip(dir, "other-file.zip");
        write_fake_zip(dir, "ryll-bugreport-something.zip");
        for i in 0..5u32 {
            let name = format!("ryll-auto-snapshot-2026-05-18T00-00-{:02}Z-T+0.0s.zip", i);
            write_fake_zip(dir, &name);
        }

        // Cap of 3: 5 matching → 2 deleted.
        let deleted = prune_to_cap(dir, 3, NO_BYTE_LIMIT).expect(LISTED).deleted;
        assert_eq!(deleted, 2);
        // Non-matching files must still exist.
        assert!(dir.join("other-file.zip").exists());
        assert!(dir.join("ryll-bugreport-something.zip").exists());
    }

    #[test]
    fn prune_to_cap_enforces_byte_budget_under_count_cap() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();

        // Ten 100-byte zips = 1000 bytes total, well under a count
        // cap of 20 but over a 450-byte budget. Keeping the newest
        // four (400 bytes) is the first state that fits, so the six
        // oldest must go.
        for i in 0..10u32 {
            let name = format!("ryll-auto-snapshot-2026-05-18T00-00-{:02}Z-T+0.0s.zip", i);
            write_fake_zip_sized(dir, &name, 100);
        }

        let deleted = prune_to_cap(dir, 20, 450).expect(LISTED).deleted;
        assert_eq!(deleted, 6, "expected 6 pruned, got {}", deleted);
        for i in 0..6u32 {
            let name = format!("ryll-auto-snapshot-2026-05-18T00-00-{:02}Z-T+0.0s.zip", i);
            assert!(!dir.join(&name).exists(), "should have pruned {}", name);
        }
        for i in 6..10u32 {
            let name = format!("ryll-auto-snapshot-2026-05-18T00-00-{:02}Z-T+0.0s.zip", i);
            assert!(dir.join(&name).exists(), "should have kept {}", name);
        }
    }

    #[test]
    fn prune_to_cap_applies_whichever_budget_binds_first() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();

        // Five 100-byte zips. The count cap of 3 alone would delete
        // two; the 250-byte budget alone would delete three. The
        // stricter of the two wins.
        for i in 0..5u32 {
            let name = format!("ryll-auto-snapshot-2026-05-18T00-00-{:02}Z-T+0.0s.zip", i);
            write_fake_zip_sized(dir, &name, 100);
        }

        let deleted = prune_to_cap(dir, 3, 250).expect(LISTED).deleted;
        assert_eq!(deleted, 3, "expected 3 pruned, got {}", deleted);
    }

    #[test]
    fn prune_to_cap_no_op_when_under_both_budgets() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();

        for i in 0..3u32 {
            let name = format!("ryll-auto-snapshot-2026-05-18T00-00-{:02}Z-T+0.0s.zip", i);
            write_fake_zip_sized(dir, &name, 100);
        }

        assert_eq!(prune_to_cap(dir, 20, 1000).expect(LISTED).deleted, 0);
    }

    #[test]
    fn prune_to_cap_byte_budget_ignores_non_matching_files() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();

        // A large unrelated file must not count against the budget
        // and must not be deleted: the directory is the operator's
        // bug-report dir, not ours exclusively.
        write_fake_zip_sized(dir, "unrelated-blob.zip", 10_000);
        for i in 0..3u32 {
            let name = format!("ryll-auto-snapshot-2026-05-18T00-00-{:02}Z-T+0.0s.zip", i);
            write_fake_zip_sized(dir, &name, 100);
        }

        assert_eq!(prune_to_cap(dir, 20, 500).expect(LISTED).deleted, 0);
        assert!(dir.join("unrelated-blob.zip").exists());
    }

    /// `remaining` counts the zips on disk, including any this
    /// session did not write.
    ///
    /// This is the case that rules out deriving the stats-bar
    /// numerator from this session's counters. An operator reusing one
    /// `--bug-report-dir` across restarts starts a session with the
    /// cap already full: the first write leaves 20 zips on disk, but
    /// this session has `saved: 1, pruned: 1`, so `saved - pruned`
    /// would render `0/20` while the directory holds 20. `remaining`
    /// is the quantity the cap actually bounds. See issue #433.
    #[test]
    fn prune_to_cap_remaining_counts_zips_from_an_earlier_run() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();

        // 20 zips from the previous run, at the cap.
        for i in 0..20u32 {
            let name = format!("ryll-auto-snapshot-2026-05-18T00-00-{:02}Z-T+0.0s.zip", i);
            write_fake_zip(dir, &name);
        }
        // This session's first write makes 21.
        write_fake_zip(dir, "ryll-auto-snapshot-2026-05-19T00-00-00Z-T+0.0s.zip");

        let prune = prune_to_cap(dir, 20, NO_BYTE_LIMIT).expect(LISTED);
        assert_eq!(prune.deleted, 1, "{:?}", prune);
        assert_eq!(prune.remaining, 20, "{:?}", prune);

        // The listing agrees with `remaining` after a prune in which
        // every deletion succeeded. The failed-deletion arithmetic has
        // its own test below, which is where the directory is made
        // undeletable on purpose.
        let listed = std::fs::read_dir(dir).unwrap().count();
        assert_eq!(listed, prune.remaining);
    }

    /// A zip the prune could not delete is still counted as on disk.
    ///
    /// `remaining` subtracts what came off disk rather than what the
    /// prune set out to delete, so a `remove_file` that fails leaves
    /// the file in the numerator -- which is honest, because the file
    /// is still there and still counts against the cap. Without this
    /// test the arithmetic is only ever exercised on the happy path
    /// and nothing would notice it changing to the wrong subtrahend.
    ///
    /// This is the `PermissionDenied` half of the pair.
    /// `prune_listed_counts_a_zip_someone_else_removed_as_gone` is the
    /// other, where the file is absent rather than defended, and the
    /// two must not be answered the same way.
    #[cfg(unix)]
    #[test]
    fn prune_to_cap_counts_an_undeletable_zip_as_on_disk() {
        use std::os::unix::fs::PermissionsExt as _;

        // Root (and anything holding CAP_DAC_OVERRIDE) bypasses the
        // directory write bit, so the deletions would succeed and the
        // test would assert the opposite of what it is for. Probe for
        // the capability rather than comparing euid to 0: the probe
        // tests the property the test depends on, and needs no libc.
        let probe = tempfile::tempdir().unwrap();
        std::fs::set_permissions(probe.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
        let mode_bits_bite = std::fs::write(probe.path().join("probe"), b"x").is_err();
        std::fs::set_permissions(probe.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        if !mode_bits_bite {
            eprintln!("skipping: directory mode bits are bypassed for this user");
            return;
        }

        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();

        for i in 0..21u32 {
            let name = format!("ryll-auto-snapshot-2026-05-18T00-00-{:02}Z-T+0.0s.zip", i);
            write_fake_zip(dir, &name);
        }

        // r-xr-xr-x: the zips are still listable and statable, but no
        // entry can be removed from the directory.
        let original = std::fs::metadata(dir).unwrap().permissions();
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o555)).unwrap();

        let prune = prune_to_cap(dir, 20, NO_BYTE_LIMIT).expect(LISTED);

        // Restore before asserting, so a failure does not leave a
        // read-only directory for `TempDir::drop` to choke on.
        std::fs::set_permissions(dir, original).unwrap();

        assert_eq!(prune.deleted, 0, "{:?}", prune);
        assert_eq!(prune.remaining, 21, "{:?}", prune);
        assert_eq!(std::fs::read_dir(dir).unwrap().count(), 21);
    }

    /// A zip another process removed between the listing and the prune
    /// is counted as gone, not as remaining -- and not as pruned.
    ///
    /// `list_auto_snapshots`'s own doc comment contemplates a second
    /// ryll on the same directory and an operator tidying up, and in
    /// exactly that case `remove_file` returns `NotFound`. Counting it
    /// against `remaining` reports a zip that is not on disk, which is
    /// the fabricated number this module exists to stop rendering,
    /// arrived at from a third direction. Counting it as `deleted`
    /// would instead credit this prune with a removal it did not make,
    /// so the two counts move independently here.
    ///
    /// The race is delivered as an argument rather than orchestrated:
    /// to `prune_listed`, a listed path that does not exist is
    /// indistinguishable from one that vanished a microsecond ago.
    #[test]
    fn prune_listed_counts_a_zip_someone_else_removed_as_gone() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();

        for i in 0..3u32 {
            let name = format!("ryll-auto-snapshot-2026-05-18T00-00-{:02}Z-T+0.0s.zip", i);
            write_fake_zip(dir, &name);
        }
        let mut files = list_auto_snapshots(dir, "test").expect(LISTED);
        assert_eq!(files.len(), 3);

        // The oldest two are the prune set at cap 1. Unlink the very
        // oldest after the listing, as a second process would.
        std::fs::remove_file(&files[0].0).unwrap();

        let prune = prune_listed(&files, 1, NO_BYTE_LIMIT);
        assert_eq!(
            prune.deleted, 1,
            "only the one this prune removed itself: {:?}",
            prune
        );
        assert_eq!(
            prune.remaining, 1,
            "both of the oldest two are off disk: {:?}",
            prune
        );
        assert_eq!(
            std::fs::read_dir(dir).unwrap().count(),
            prune.remaining,
            "the directory must agree with `remaining`"
        );

        // A listed path that never existed is the same answer, which
        // is what makes the arithmetic independent of how the file
        // came to be absent.
        files[0].0 = dir.join("ryll-auto-snapshot-2026-05-18T00-00-99Z-T+0.0s.zip");
        let prune = prune_listed(&files, 0, NO_BYTE_LIMIT);
        assert_eq!(prune.remaining, 0, "{:?}", prune);
    }

    /// A directory that cannot be listed yields `None`, not a zero
    /// outcome.
    ///
    /// The distinction is the whole point of the `Option`: a
    /// `PruneOutcome { deleted: 0, remaining: 0 }` is a listing that
    /// found an empty directory, which is a fact about the directory.
    /// A failed listing is the absence of any fact, and the two must
    /// not render as the same number.
    #[test]
    fn prune_to_cap_on_an_unlistable_dir_reports_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("never-created");
        assert_eq!(prune_to_cap(&missing, 20, NO_BYTE_LIMIT), None);

        // An empty directory, by contrast, is a known zero.
        assert_eq!(
            prune_to_cap(tmp.path(), 20, NO_BYTE_LIMIT),
            Some(PruneOutcome {
                deleted: 0,
                remaining: 0
            })
        );
    }

    // ── recording a write and its prune ─────────────────────

    /// A prune that could not list the directory must not overwrite a
    /// known on-disk count with a fabricated zero.
    ///
    /// Driven through the two real functions rather than a hand-made
    /// `None`, so the test fails if either half stops agreeing: a
    /// `prune_to_cap` that returns `Some(default())` for a missing
    /// directory, or a `record_write_and_prune` that stores
    /// `remaining` unconditionally.
    #[test]
    fn a_failed_listing_leaves_the_on_disk_count_standing() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("never-created");

        let snap = Arc::new(Mutex::new(AppSnapshot::default()));
        {
            let mut s = snap.lock().unwrap();
            // What an earlier successful prune (or the startup seed)
            // left behind: 20 zips really are on disk.
            s.auto_snapshots_on_disk = Some(20);
            s.auto_snapshots_saved = 5;
            s.auto_snapshots_pruned = 3;
        }

        record_write_and_prune(&snap, prune_to_cap(&missing, 20, NO_BYTE_LIMIT));

        let s = snap.lock().unwrap();
        // The write happened, so this one advances.
        assert_eq!(s.auto_snapshots_saved, 6);
        // The prune never ran, so these two do not.
        assert_eq!(s.auto_snapshots_pruned, 3);
        assert_eq!(
            s.auto_snapshots_on_disk,
            Some(20),
            "a failed listing must not render as an empty directory"
        );
    }

    /// A prune that did list the directory is authoritative: the
    /// on-disk count is replaced by what it counted, not added to it.
    #[test]
    fn a_successful_prune_replaces_the_on_disk_count() {
        let snap = Arc::new(Mutex::new(AppSnapshot::default()));
        {
            let mut s = snap.lock().unwrap();
            s.auto_snapshots_on_disk = Some(7);
            s.auto_snapshots_saved = 5;
            s.auto_snapshots_pruned = 3;
        }

        record_write_and_prune(
            &snap,
            Some(PruneOutcome {
                deleted: 2,
                remaining: 20,
            }),
        );

        let s = snap.lock().unwrap();
        assert_eq!(s.auto_snapshots_saved, 6);
        // Deletions accumulate across the session.
        assert_eq!(s.auto_snapshots_pruned, 5);
        // The on-disk reading does not: it is absolute.
        assert_eq!(s.auto_snapshots_on_disk, Some(20));
    }

    // ── on-disk count seeded before the first tick ───

    /// The stats bar is right about an inherited directory from
    /// session start, not from the first write.
    ///
    /// This is the half of issue #433 that survived the first fix:
    /// `auto_snapshots_on_disk` was written only after a write and a
    /// prune, so the operator reusing one `--bug-report-dir` -- the
    /// case the issue is about -- read `0/20` for a full interval with
    /// 20 zips on disk.
    #[test]
    fn seed_on_disk_count_reports_an_inherited_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();

        // 20 zips from the previous run, at the cap.
        for i in 0..20u32 {
            let name = format!("ryll-auto-snapshot-2026-05-18T00-00-{:02}Z-T+0.0s.zip", i);
            write_fake_zip(dir, &name);
        }

        let snap = Arc::new(Mutex::new(AppSnapshot::default()));
        seed_on_disk_count(dir, &snap);

        let on_disk = snap.lock().unwrap().auto_snapshots_on_disk;
        assert_eq!(
            on_disk,
            Some(20),
            "inherited zips must be counted at startup"
        );
    }

    /// Only auto-snapshot zips count, and an empty directory seeds 0.
    #[test]
    fn seed_on_disk_count_ignores_unrelated_files() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();

        let snap = Arc::new(Mutex::new(AppSnapshot::default()));
        seed_on_disk_count(dir, &snap);
        assert_eq!(snap.lock().unwrap().auto_snapshots_on_disk, Some(0));

        write_fake_zip(dir, "unrelated-blob.zip");
        write_fake_zip(dir, "ryll-auto-snapshot-2026-05-18T00-00-00Z-T+0.0s.zip");
        seed_on_disk_count(dir, &snap);
        assert_eq!(snap.lock().unwrap().auto_snapshots_on_disk, Some(1));
    }

    /// The loop itself seeds the count, before its first tick.
    ///
    /// `seed_on_disk_count` being right is not enough: the reviewer of
    /// #831 noted that nothing exercised the path from the loop into
    /// `AppSnapshot`, so a dropped call at the one call site would go
    /// unnoticed. Arming `cancel` up front makes that cheap to test --
    /// the loop seeds, then exits at the first cancel poll without
    /// assembling a bug report (which blocks ~2 s on a metrics
    /// sample), so this test costs one poll interval and no I/O
    /// beyond the listing.
    #[tokio::test(flavor = "current_thread")]
    async fn run_auto_snapshot_loop_seeds_the_on_disk_count_before_its_first_tick() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        for i in 0..3u32 {
            let name = format!("ryll-auto-snapshot-2026-05-18T00-00-{:02}Z-T+0.0s.zip", i);
            write_fake_zip(&dir, &name);
        }

        let app_snapshot = Arc::new(Mutex::new(AppSnapshot::default()));
        let state = AutoSnapshotState {
            traffic: Arc::new(TrafficBuffers::new()),
            channel_snapshots: ChannelSnapshots::new(),
            app_snapshot: app_snapshot.clone(),
            notifications: Arc::new(Mutex::new(crate::notifications::NotificationStore::new())),
            target: "test".to_string(),
            output_dir: dir,
            // Long enough that the loop cannot reach a tick: the only
            // write to `auto_snapshots_on_disk` this test can observe
            // is the seed.
            interval: Duration::from_secs(3600),
            cap: 20,
            byte_cap: NO_BYTE_LIMIT,
            // Already set, so the loop exits at its first cancel poll.
            cancel: Arc::new(AtomicBool::new(true)),
        };

        run_auto_snapshot_loop(state).await;

        let on_disk = app_snapshot.lock().unwrap().auto_snapshots_on_disk;
        assert_eq!(
            on_disk,
            Some(3),
            "the loop must seed the count before ticking"
        );
        // The seed is a listing, not a prune: the inherited zips are
        // still there.
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 3);
    }

    /// The loop's write path records the write and the prune that
    /// followed it.
    ///
    /// The test above stops before the first tick, so it cannot see
    /// the other call into `AppSnapshot`: a change that dropped
    /// `record_write_and_prune` from the loop body, or reordered it
    /// before the write, would have left the suite green with the
    /// status line rendering the startup seed for the life of the
    /// session. `record_write_and_prune` and `prune_to_cap` are each
    /// pinned on their own; this is the wire between them and a
    /// completed write.
    ///
    /// It costs a real tick, which assembles a whole `BugReport`,
    /// which is why it is the only test here that takes one.
    ///
    /// What it asserts is that the recorded on-disk reading matches
    /// the directory -- deliberately not that it matches this
    /// session's write count, which is not an invariant of the loop.
    /// `metrics::sample` only sleeps its window on Linux and macOS,
    /// so there a tick costs about two seconds and one write fits the
    /// cancel window below; on every other platform the sample
    /// returns immediately, a tick costs milliseconds, and a couple
    /// of dozen ticks fit. `auto_snapshot_filename` resolves the
    /// uptime it embeds to 0.1 s, so ticks closer together than that
    /// write the same name twice and leave one file: writes exceed
    /// files, and an `== auto_snapshots_saved` assertion here failed
    /// on Windows while passing on Linux (PR #831). A real session
    /// cannot collide -- `--auto-snapshot-interval` is whole seconds,
    /// so consecutive writes always fall in different wall-clock
    /// seconds -- it takes this test's sub-tenth-of-a-second interval.
    ///
    /// `cancel` is set from a spawned task a second in, so the loop's
    /// post-select cancel check stops it at a later iteration rather
    /// than before the first tick.
    #[tokio::test(flavor = "multi_thread")]
    async fn run_auto_snapshot_loop_records_the_write_and_its_prune() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();

        let app_snapshot = Arc::new(Mutex::new(AppSnapshot::default()));
        let cancel = Arc::new(AtomicBool::new(false));
        let state = AutoSnapshotState {
            traffic: Arc::new(TrafficBuffers::new()),
            channel_snapshots: ChannelSnapshots::new(),
            app_snapshot: app_snapshot.clone(),
            notifications: Arc::new(Mutex::new(crate::notifications::NotificationStore::new())),
            target: "test".to_string(),
            output_dir: dir.clone(),
            // Short enough to tick promptly; the loop skips the first
            // immediate tick, so this is the wait before the one write
            // this test is about.
            interval: Duration::from_millis(50),
            cap: 20,
            byte_cap: NO_BYTE_LIMIT,
            cancel: cancel.clone(),
        };

        let stopper = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            cancel.store(true, Ordering::Relaxed);
        });

        // Bounded so a loop that never notices the cancel fails the
        // test instead of hanging the suite.
        tokio::time::timeout(Duration::from_secs(120), run_auto_snapshot_loop(state))
            .await
            .expect("the loop must exit once cancel is set");
        stopper.await.unwrap();

        let snap = app_snapshot.lock().unwrap();
        assert!(
            snap.auto_snapshots_saved >= 1,
            "the loop must reach one tick: {:?}",
            snap.auto_snapshots_saved
        );
        let on_disk = std::fs::read_dir(&dir).unwrap().count() as u64;
        assert_eq!(
            snap.auto_snapshots_on_disk,
            Some(on_disk),
            "the write path must record the prune's listing, not leave \
             the seed standing"
        );
        assert!(
            snap.auto_snapshots_saved >= on_disk,
            "every zip on disk came from a write: {:?} saved, {} on disk",
            snap.auto_snapshots_saved,
            on_disk
        );
    }

    /// An unreadable directory leaves the field alone rather than
    /// overwriting a known count with a fabricated zero.
    #[test]
    fn seed_on_disk_count_leaves_the_field_alone_when_the_dir_is_unreadable() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("no-such-directory");

        let snap = Arc::new(Mutex::new(AppSnapshot::default()));
        snap.lock().unwrap().auto_snapshots_on_disk = Some(7);
        seed_on_disk_count(&missing, &snap);
        assert_eq!(snap.lock().unwrap().auto_snapshots_on_disk, Some(7));
    }

    /// A session where no listing ever succeeds reports nothing, not
    /// zero.
    ///
    /// "Leaves the field alone" only helps if the field started as
    /// something true, and on a fresh session it starts as `None`.
    /// The reachable case is a directory that can be written but not
    /// listed -- mode `0o300`, or an operator who dropped the read
    /// bit mid-session -- where every write lands and every prune
    /// returns `None`, for the whole session. Both halves are driven
    /// here: the seed first, then a write recorded with a failed
    /// prune, which is the sequence the loop performs.
    #[cfg(unix)]
    #[test]
    fn a_session_with_no_successful_listing_reports_no_on_disk_count() {
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("write-only");
        std::fs::create_dir(&dir).unwrap();
        for i in 0..20u32 {
            let name = format!("ryll-auto-snapshot-2026-05-18T00-00-{:02}Z-T+0.0s.zip", i);
            write_fake_zip(&dir, &name);
        }

        // -wx------: writable and traversable but not readable, so
        // `read_dir` fails while a `File::create` of a known name
        // still succeeds. Root and CAP_DAC_OVERRIDE bypass this, so
        // probe the property rather than comparing euid to 0, as
        // `prune_to_cap_counts_an_undeletable_zip_as_on_disk` does.
        let original = std::fs::metadata(&dir).unwrap().permissions();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o300)).unwrap();
        if std::fs::read_dir(&dir).is_ok() {
            std::fs::set_permissions(&dir, original).unwrap();
            eprintln!("skipping: directory mode bits are bypassed for this user");
            return;
        }

        let snap = Arc::new(Mutex::new(AppSnapshot::default()));
        // The sequence the loop performs: seed once, then record each
        // write with whatever its prune managed to learn.
        seed_on_disk_count(&dir, &snap);
        record_write_and_prune(&snap, prune_to_cap(&dir, 20, NO_BYTE_LIMIT));

        // Restore before asserting, so a failure does not leave an
        // unreadable directory for `TempDir::drop` to choke on.
        std::fs::set_permissions(&dir, original).unwrap();

        let s = snap.lock().unwrap();
        // The writes are this session's own count, so they are known.
        assert_eq!(s.auto_snapshots_saved, 1);
        assert_eq!(
            s.auto_snapshots_on_disk, None,
            "20 zips are on disk and nothing has managed to count them; \
             a 0 here is the fabricated `Auto-snapshot: 0/20`"
        );
    }

    // ── retire-and-respawn helper ───────────────────────────

    /// Bookkeeping check: `wait_for_cancel` is the polling primitive
    /// the auto-snapshot loop uses to bound retire latency below
    /// `state.interval` (which can be 30 s+). Verify it returns
    /// promptly when the flag is already set, and that it waits
    /// when the flag is unset (with a short timeout so the test
    /// doesn't hang on regression).
    #[tokio::test(flavor = "current_thread")]
    async fn wait_for_cancel_returns_when_already_set() {
        let cancel = Arc::new(AtomicBool::new(true));
        tokio::time::timeout(Duration::from_millis(100), wait_for_cancel(&cancel))
            .await
            .expect("wait_for_cancel must return promptly when flag already set");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn wait_for_cancel_returns_within_one_poll_after_set() {
        let cancel = Arc::new(AtomicBool::new(false));
        let c = cancel.clone();
        let waiter = tokio::spawn(async move { wait_for_cancel(&c).await });
        // Let one poll cycle start, set the flag, then assert the
        // waiter completes within the next poll interval + slack.
        // The 500 ms poll interval is hard-coded in wait_for_cancel;
        // 750 ms total gives one full poll + buffer for scheduling.
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel.store(true, Ordering::Relaxed);
        tokio::time::timeout(Duration::from_millis(750), waiter)
            .await
            .expect("waiter task must complete within one poll after cancel set")
            .expect("waiter task must not panic");
    }
}
