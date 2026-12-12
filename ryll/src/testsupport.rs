//! Fixtures shared by the unit tests.
//!
//! This module exists only under `cfg(test)`. `ryll` is a binary crate, so
//! it is visible to the unit tests inside the binary and to nothing else.

use std::io::Read;
use std::sync::Mutex;

use shakenfist_spice_renderer::metrics::RuntimeMetrics;
use shakenfist_spice_renderer::snapshots::ChannelSnapshots;

use crate::notifications::NotificationStore;
use crate::snapshot::AppSnapshot;
use crate::traffic::TrafficBuffers;

/// The four sources a bug report is assembled from, each in its empty
/// starting state. Tests that need one of them populated either fill it in
/// through its lock or build the struct with that field replaced.
pub struct TestSources {
    pub traffic: TrafficBuffers,
    pub snapshots: ChannelSnapshots,
    pub app_snapshot: Mutex<AppSnapshot>,
    pub notifications: Mutex<NotificationStore>,
}

impl TestSources {
    pub fn new() -> Self {
        Self {
            traffic: TrafficBuffers::new(),
            snapshots: ChannelSnapshots::new(),
            app_snapshot: Mutex::new(AppSnapshot::default()),
            notifications: Mutex::new(NotificationStore::new()),
        }
    }
}

/// A fresh, empty temporary directory, removed when the returned value is
/// dropped.
pub fn temp_dir() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

/// Stub metrics used by tests to avoid a 2-second sleep.
pub fn stub_metrics() -> RuntimeMetrics {
    RuntimeMetrics::unavailable("stub metrics for testing")
}

/// The entry list a report should carry, given the complete list a
/// default build produces.
///
/// `traffic.pcap` is dropped when the `capture` feature is off:
/// `drain_channel_pcap_within` and `drain_all_pcap_within` both return
/// `None` there, so no report has one. Every other entry is the same in
/// every configuration.
///
/// Call sites keep the complete list, so the archive a user receives
/// stays readable in the test, and the one feature-dependent
/// subtraction lives here rather than in a `#[cfg]` block at each of
/// them.
pub fn expected_entries<'a>(full: &[&'a str]) -> Vec<&'a str> {
    let mut names: Vec<&'a str> = full.to_vec();
    if !cfg!(feature = "capture") {
        names.retain(|name| *name != "traffic.pcap");
    }
    names
}

/// Names of every entry in the zip at `path`, in archive order.
pub fn entry_names(path: &std::path::Path) -> Vec<String> {
    let file = std::fs::File::open(path).unwrap();
    let mut archive = zip::ZipArchive::new(file).unwrap();
    (0..archive.len())
        .map(|i| archive.by_index(i).unwrap().name().unwrap().into_owned())
        .collect()
}

/// The raw bytes of the entry called `name` in the zip at `path`.
pub fn zip_entry_bytes(path: &std::path::Path, name: &str) -> Vec<u8> {
    let file = std::fs::File::open(path).unwrap();
    let mut archive = zip::ZipArchive::new(file).unwrap();
    let mut bytes = Vec::new();
    archive
        .by_name(name)
        .unwrap_or_else(|e| panic!("{name} missing from zip: {e}"))
        .read_to_end(&mut bytes)
        .unwrap();
    bytes
}

/// The contents of the entry called `name` in the zip at `path`, as text.
pub fn entry_text(path: &std::path::Path, name: &str) -> String {
    String::from_utf8(zip_entry_bytes(path, name)).unwrap()
}
