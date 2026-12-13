//! Shared scaffolding for tests that drive a channel's message handler
//! directly, without a SPICE server.
//!
//! Visible outside the crate's own unit tests under the `harness`
//! feature, for the handler-level regression guard and the fuzz target
//! that drives the same entry point from a separate crate. Nothing here
//! is a public API promise; see the feature's comment in `Cargo.toml`.

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use shakenfist_spice_protocol::link::{H264Offer, SpiceStream};
use tokio::io::AsyncReadExt;
use tokio::sync::{mpsc, oneshot};

use super::{ChannelEvent, EventSink};
use crate::traffic::TrafficSink;

/// A `TrafficSink` that records nothing.
///
/// The channel calls into the sink on every message, and the recording
/// is noise to these tests. `elapsed` still has to advance monotonically
/// because the display channel's `retire_stream` stamps lifetimes with it.
pub struct NullTraffic {
    started: Instant,
}

impl NullTraffic {
    pub fn new() -> Self {
        NullTraffic {
            started: Instant::now(),
        }
    }
}

impl Default for NullTraffic {
    fn default() -> Self {
        NullTraffic::new()
    }
}

impl TrafficSink for NullTraffic {
    fn record_sent(&self, _: &'static str, _: u16, _: &'static str, _: &[u8]) {}
    fn record_received(&self, _: &'static str, _: u16, _: &'static str, _: &[u8]) {}
    fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }
}

/// A `PlaybackSink` that discards everything.
///
/// The harness builds the playback channel with a sink rather than
/// local output so that constructing one never opens this host's audio
/// device, whatever features the build has on.
pub struct NullPlaybackSink;

impl crate::PlaybackSink for NullPlaybackSink {
    fn on_opus_packet(&self, _packet: &[u8], _samples_in_packet: u32) {}
}

/// Everything a channel under test needs kept alive alongside it.
///
/// Both are load-bearing even in a test that reads neither: dropping the
/// peer would make any write fail, and dropping the receiver would send
/// `emit` down its shutdown path.
pub struct TestChannelPeers {
    /// The server's end of the channel's socket.
    pub peer: tokio::net::TcpStream,
    /// What the channel emits.
    pub events: mpsc::Receiver<ChannelEvent>,
}

impl TestChannelPeers {
    /// Read the next `len` bytes the channel sent.
    pub async fn read_sent(&mut self, len: usize) -> Vec<u8> {
        let mut buf = vec![0; len];
        self.peer
            .read_exact(&mut buf)
            .await
            .expect("the channel sent the bytes");
        buf
    }
}

/// A loopback socket for a channel to own, the event sink it emits into,
/// and the other end of both.
pub async fn loopback() -> (SpiceStream, EventSink, TestChannelPeers) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let addr = listener.local_addr().expect("local_addr");
    let client = tokio::net::TcpStream::connect(addr)
        .await
        .expect("connect to loopback listener");
    let (server, _) = listener.accept().await.expect("accept loopback connection");

    let (tx, rx) = mpsc::channel(256);
    let events = EventSink::new(tx, Arc::new(tokio::sync::Notify::new()));
    (
        SpiceStream::Plain(client),
        events,
        TestChannelPeers {
            peer: server,
            events: rx,
        },
    )
}

/// One message through a channel's own dispatch, for the handler-level
/// guard and the fuzz target.
///
/// Every channel's dispatch method is private to its module and stays
/// that way: the trait is implemented beside it, so a caller outside
/// the crate reaches the same code without the method itself becoming
/// part of the crate's surface. One trait also means the guard is
/// written once rather than seven times.
pub trait HarnessDispatch {
    /// Handle `payload` as message type `msg_type`, exactly as the
    /// channel's read loop would.
    fn harness_handle_message(
        &mut self,
        msg_type: u16,
        payload: &[u8],
    ) -> impl std::future::Future<Output = anyhow::Result<()>> + Send;
}

/// A `MainChannel` wired to a loopback socket, with no clipboard
/// backend and one monitor.
pub async fn harness_main_channel() -> (super::MainChannel, TestChannelPeers) {
    let (stream, events, peers) = loopback().await;
    let (_monitors_tx, monitors_rx) = mpsc::channel(1);
    let (init_tx, _init_rx) = oneshot::channel();
    let (channels_tx, _channels_rx) = oneshot::channel();
    let channel = super::MainChannel::new(
        stream,
        events,
        crate::session_state::SessionState::new(),
        None,
        Arc::new(crate::ByteCounter::new()),
        Arc::new(NullTraffic::new()),
        Arc::new(Mutex::new(crate::snapshots::MainSnapshot::default())),
        monitors_rx,
        1,
        crate::LogConfig::default(),
        None,
        init_tx,
        channels_tx,
        Arc::new(crate::MmClock::new()),
    );
    (channel, peers)
}

/// A `DisplayChannel` wired to a loopback socket.
///
/// The `SessionState` the primary-surface handle came from is dropped
/// at once: the handle holds the sender itself, as it does in a session
/// once the main channel's task has ended.
pub async fn harness_display_channel() -> (super::DisplayChannel, TestChannelPeers) {
    let (stream, events, peers) = loopback().await;
    let primary = crate::session_state::SessionState::new().primary_surface_size();
    let channel = super::DisplayChannel::new(
        0,
        stream,
        events,
        primary,
        None,
        Arc::new(crate::ByteCounter::new()),
        Arc::new(NullTraffic::new()),
        Arc::new(Mutex::new(crate::snapshots::DisplaySnapshot::default())),
        super::DisplayChannel::new_shared_glz_dictionary(1024 * 1024),
        crate::LogConfig::default(),
        Arc::new(crate::MmClock::new()),
        H264Offer::default(),
        1024 * 1024,
        shakenfist_spice_protocol::constants::image_compression::AUTO_GLZ,
    );
    (channel, peers)
}

/// A `CursorChannel` wired to a loopback socket.
pub async fn harness_cursor_channel() -> (super::CursorChannel, TestChannelPeers) {
    let (stream, events, peers) = loopback().await;
    let channel = super::CursorChannel::new(
        stream,
        events,
        None,
        Arc::new(crate::ByteCounter::new()),
        Arc::new(NullTraffic::new()),
        Arc::new(Mutex::new(crate::snapshots::CursorSnapshot::default())),
        crate::LogConfig::default(),
    );
    (channel, peers)
}

/// A `PlaybackChannel` wired to a loopback socket, sending its audio to
/// a sink that discards it.
pub async fn harness_playback_channel() -> (super::PlaybackChannel, TestChannelPeers) {
    let (stream, events, peers) = loopback().await;
    let channel = super::PlaybackChannel::new(
        stream,
        events,
        Arc::new(crate::ByteCounter::new()),
        Arc::new(NullTraffic::new()),
        Arc::new(Mutex::new(crate::snapshots::PlaybackSnapshot::default())),
        super::VolumeControl::new(),
        crate::LogConfig::default(),
        Arc::new(AtomicBool::new(false)),
        crate::PlaybackOutput::Sink(Arc::new(NullPlaybackSink)),
    );
    (channel, peers)
}

/// An `InputsChannel` wired to a loopback socket, with paste-as-
/// keystrokes off and no lock state reported by a frontend.
pub async fn harness_inputs_channel() -> (super::InputsChannel, TestChannelPeers) {
    let (stream, events, peers) = loopback().await;
    let (_input_tx, input_rx) = mpsc::channel(1);
    let channel = super::InputsChannel::new(
        stream,
        events,
        input_rx,
        None,
        Arc::new(crate::ByteCounter::new()),
        Arc::new(NullTraffic::new()),
        Arc::new(Mutex::new(crate::snapshots::InputsSnapshot::default())),
        false,
        crate::LogConfig::default(),
        None,
    );
    (channel, peers)
}

/// A `UsbredirChannel` wired to a loopback socket, with no device
/// attached and nothing to auto-connect.
#[cfg(feature = "usbredir")]
pub async fn harness_usbredir_channel() -> (super::UsbredirChannel, TestChannelPeers) {
    let (stream, events, peers) = loopback().await;
    let (_usb_tx, usb_rx) = mpsc::channel(8);
    let channel = super::UsbredirChannel::new(
        stream,
        events,
        usb_rx,
        Vec::new(),
        None,
        Arc::new(crate::ByteCounter::new()),
        Arc::new(NullTraffic::new()),
        Arc::new(Mutex::new(crate::snapshots::UsbredirSnapshot::default())),
        crate::LogConfig::default(),
    );
    (channel, peers)
}

/// A `WebdavChannel` wired to a loopback socket, sharing nothing.
///
/// No directory is shared, because a harness that reaches outside the
/// process would be driving the filesystem as well as the handler.
#[cfg(feature = "webdav")]
pub async fn harness_webdav_channel() -> (super::WebdavChannel, TestChannelPeers) {
    let (stream, events, peers) = loopback().await;
    let (_webdav_tx, webdav_rx) = mpsc::channel(8);
    let channel = super::WebdavChannel::new(
        stream,
        events,
        webdav_rx,
        None,
        None,
        Arc::new(crate::ByteCounter::new()),
        Arc::new(NullTraffic::new()),
        Arc::new(Mutex::new(crate::snapshots::WebdavSnapshot::default())),
        crate::LogConfig::default(),
    );
    (channel, peers)
}
