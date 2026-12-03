//! Async driver for the H.264 encoder: configurable FPS cap,
//! encode-on-frame-availability, keyframe-on-demand.

use std::time::{Duration, Instant};

use anyhow::Result;
use tokio::sync::mpsc;

use super::frame_source::FrameSource;
use shakenfist_spice_compression::even_dimensions;

use super::h264::H264Encoder;
use super::types::{EncodedFrame, EncoderControl};

/// How many consecutive failed frames the task tolerates before it
/// gives up and returns the error.
///
/// Nothing restarts the encoder task, so returning on the first
/// failure freezes the viewer's video until it renegotiates. At the
/// 30fps the web path runs at this is about a second of trying, which
/// is long enough to ride out a transient and short enough that a
/// genuinely broken encoder still surfaces as an error rather than as
/// a silently stalled picture.
const MAX_CONSECUTIVE_ERRORS: u32 = 30;

/// Async driver around an [`H264Encoder`]. Spawned via
/// [`EncoderTask::spawn`], which returns a [`tokio::task::JoinHandle`]
/// that resolves when the task stops (either via
/// [`EncoderControl::Stop`] or because the output channel's
/// receiver is dropped). `next_frame` returning `None` is
/// **not** a stop condition — only an explicit Stop or a
/// channel error stops the task.
///
/// A dropped receiver is noticed at the next tick, not at the next
/// send. The difference matters on a static screen, where there may
/// never be a next send: the task would poll an unchanging surface
/// forever. It runs on tokio's blocking pool, and dropping a runtime
/// waits for every blocking task to finish, so a task that cannot see
/// its consumer has gone also stops the runtime that spawned it from
/// shutting down. That is what hung ryll's `/offer` signalling test for
/// six hours at a time in CI (#330).
pub struct EncoderTask;

impl EncoderTask {
    /// Spawn the task on tokio's blocking pool.
    ///
    /// # Parameters
    ///
    /// - `encoder`: the [`H264Encoder`] to drive.
    /// - `source`: pixel source polled once per tick.
    /// - `output`: channel on which [`EncodedFrame`]s are sent;
    ///   backpressure is applied via blocking send — the task
    ///   will stall if the receiver is slow.
    /// - `control`: receives [`EncoderControl`] messages; checked
    ///   at the start of every tick (non-blocking).
    /// - `fps_cap`: maximum frames per second; must be > 0.
    pub fn spawn<S: FrameSource + Send + 'static>(
        encoder: H264Encoder,
        source: S,
        output: mpsc::Sender<EncodedFrame>,
        control: mpsc::Receiver<EncoderControl>,
        fps_cap: u32,
    ) -> tokio::task::JoinHandle<Result<()>> {
        tokio::task::spawn_blocking(move || run(encoder, source, output, control, fps_cap))
    }
}

fn run<S: FrameSource>(
    mut encoder: H264Encoder,
    mut source: S,
    output: mpsc::Sender<EncodedFrame>,
    mut control: mpsc::Receiver<EncoderControl>,
    fps_cap: u32,
) -> Result<()> {
    if fps_cap == 0 {
        anyhow::bail!("EncoderTask: fps_cap must be > 0");
    }
    let frame_period = Duration::from_micros(1_000_000 / fps_cap as u64);
    let mut keyframe_pending = false;
    let mut consecutive_errors: u32 = 0;

    loop {
        let tick_start = Instant::now();

        // Nobody is left to take a frame, so stop now rather than at
        // the next send, which a static screen may never reach. See
        // `EncoderTask` for why this is not merely tidiness.
        if output.is_closed() {
            return Ok(());
        }

        // Drain any pending control messages without blocking.
        loop {
            match control.try_recv() {
                Ok(EncoderControl::RequestKeyframe) => {
                    keyframe_pending = true;
                }
                Ok(EncoderControl::Stop) => return Ok(()),
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => return Ok(()),
            }
        }

        // Try to pull a fresh frame and encode it.
        if let Some(frame) = source.next_frame() {
            // The guest can change resolution mid-session — the
            // browser's viewport message drives vdagent, which
            // resizes the primary surface underneath us. The
            // encoder is built for one size and rejects a buffer
            // of any other, so without this the first frame after
            // a resize kills the task and the viewer's video
            // freezes until the next offer.
            //
            // Rebuilding costs an IDR, which is the same price a
            // resolution change costs anywhere else, and browsers
            // take the new SPS/PPS in stride.
            //
            // Compare rounded, because that is what the encoder was
            // built at: `H264Encoder::new` rounds down to even and
            // reports the rounded size. Comparing the raw frame size
            // against it makes every frame of an odd surface look
            // like a resize, so the encoder is rebuilt each tick and
            // then rejects the odd buffer anyway.
            let (want_w, want_h) = even_dimensions(frame.width, frame.height);
            let mut encodable = true;
            if want_w != encoder.width() || want_h != encoder.height() {
                tracing::info!(
                    "EncoderTask: surface resized {}x{} -> {}x{}; rebuilding encoder",
                    encoder.width(),
                    encoder.height(),
                    want_w,
                    want_h
                );
                match H264Encoder::new(frame.width, frame.height, fps_cap) {
                    Ok(e) => {
                        encoder = e;
                        keyframe_pending = true;
                        consecutive_errors = 0;
                    }
                    Err(e) => {
                        // Keep the old encoder and skip this frame.
                        // The next dirty frame retries; a fault that
                        // persists trips the budget below.
                        consecutive_errors += 1;
                        tracing::warn!(
                            "EncoderTask: rebuilding for {}x{} failed ({}); \
                             skipping frame {}/{}",
                            frame.width,
                            frame.height,
                            e,
                            consecutive_errors,
                            MAX_CONSECUTIVE_ERRORS
                        );
                        if consecutive_errors >= MAX_CONSECUTIVE_ERRORS {
                            return Err(e);
                        }
                        // Fall through to the frame-budget sleep
                        // rather than `continue`, so a persistent
                        // rebuild failure retries at the frame rate
                        // instead of spinning a blocking thread.
                        encodable = false;
                    }
                }
            }

            let force_kf = keyframe_pending;
            if encodable {
                match encoder.encode_cropped(frame.rgba, frame.width, frame.height, force_kf) {
                    Ok(mut encoded) => {
                        consecutive_errors = 0;
                        encoded.timestamp_us = frame.timestamp_us;
                        if force_kf {
                            keyframe_pending = false;
                        }
                        // blocking_send provides backpressure: if the receiver
                        // is slow the task stalls rather than dropping frames.
                        if output.blocking_send(encoded).is_err() {
                            // Receiver dropped; nothing left to do.
                            return Ok(());
                        }
                    }
                    Err(e) => {
                        // One bad frame should not end the session's
                        // video: nothing restarts this task, so
                        // returning here leaves the viewer with a
                        // frozen picture until it renegotiates. Skip
                        // the frame instead, and only give up once
                        // failures stop looking transient.
                        consecutive_errors += 1;
                        tracing::warn!(
                            "EncoderTask: encode failed ({}); skipping frame {}/{}",
                            e,
                            consecutive_errors,
                            MAX_CONSECUTIVE_ERRORS
                        );
                        if consecutive_errors >= MAX_CONSECUTIVE_ERRORS {
                            return Err(e);
                        }
                    }
                }
            }
        }

        // Sleep the remainder of the frame budget. If encoding took
        // longer than the budget, skip rather than catch up.
        let elapsed = tick_start.elapsed();
        if elapsed < frame_period {
            std::thread::sleep(frame_period - elapsed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoder::{FrameRef, FrameSource, H264Encoder};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;

    /// A FrameSource that yields N pre-built RGBA frames then None
    /// forever. Each frame has timestamp_us = i * 33_333.
    struct CountedFrameSource {
        rgba: Vec<u8>,
        width: u32,
        height: u32,
        remaining: u32,
        produced: u32,
    }

    impl CountedFrameSource {
        fn new(width: u32, height: u32, count: u32) -> Self {
            let n = (width as usize) * (height as usize);
            let mut rgba = vec![0u8; n * 4];
            for i in 0..n {
                rgba[i * 4 + 3] = 255;
            }
            Self {
                rgba,
                width,
                height,
                remaining: count,
                produced: 0,
            }
        }
    }

    impl FrameSource for CountedFrameSource {
        fn next_frame(&mut self) -> Option<FrameRef<'_>> {
            if self.remaining == 0 {
                return None;
            }
            self.remaining -= 1;
            let timestamp_us = (self.produced as u64) * 33_333;
            self.produced += 1;
            Some(FrameRef {
                width: self.width,
                height: self.height,
                rgba: &self.rgba,
                timestamp_us,
            })
        }
    }

    /// A FrameSource that hands out frames the encoder accepts or
    /// rejects, to a script, and counts how many it was asked for.
    ///
    /// A rejected frame claims dimensions its buffer does not match,
    /// which is what `H264Encoder::encode_cropped` refuses up front —
    /// a deterministic encode failure that needs no broken codec.
    /// The last entry of the script repeats once it runs out, so a
    /// short script can mean "and then this, forever".
    struct ScriptedFrameSource {
        script: Vec<bool>,
        calls: Arc<AtomicU32>,
        good: Vec<u8>,
        bad: Vec<u8>,
        width: u32,
        height: u32,
    }

    impl ScriptedFrameSource {
        fn new(width: u32, height: u32, script: Vec<bool>) -> (Self, Arc<AtomicU32>) {
            let pixels = (width as usize) * (height as usize);
            let mut good = vec![0u8; pixels * 4];
            for i in 0..pixels {
                good[i * 4 + 3] = 255;
            }
            // One byte short of what `width * height * 4` demands.
            let bad = vec![0u8; pixels * 4 - 1];
            let calls = Arc::new(AtomicU32::new(0));
            (
                Self {
                    script,
                    calls: calls.clone(),
                    good,
                    bad,
                    width,
                    height,
                },
                calls,
            )
        }
    }

    impl FrameSource for ScriptedFrameSource {
        fn next_frame(&mut self) -> Option<FrameRef<'_>> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst) as usize;
            let accepted = *self
                .script
                .get(n)
                .unwrap_or_else(|| self.script.last().expect("the script is not empty"));
            Some(FrameRef {
                width: self.width,
                height: self.height,
                rgba: if accepted { &self.good } else { &self.bad },
                timestamp_us: (n as u64) * 1_000,
            })
        }
    }

    /// A FrameSource whose frames are a size no encoder can be built
    /// for, which is what drives the rebuild-failure branch.
    ///
    /// 1x1 rounds down to 0x0, and `H264Encoder::new` refuses that.
    struct UnbuildableFrameSource {
        rgba: Vec<u8>,
        calls: Arc<AtomicU32>,
    }

    impl UnbuildableFrameSource {
        fn new() -> (Self, Arc<AtomicU32>) {
            let calls = Arc::new(AtomicU32::new(0));
            (
                Self {
                    rgba: vec![0, 0, 0, 255],
                    calls: calls.clone(),
                },
                calls,
            )
        }
    }

    impl FrameSource for UnbuildableFrameSource {
        fn next_frame(&mut self) -> Option<FrameRef<'_>> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            Some(FrameRef {
                width: 1,
                height: 1,
                rgba: &self.rgba,
                timestamp_us: (n as u64) * 1_000,
            })
        }
    }

    /// The task gives up on the `MAX_CONSECUTIVE_ERRORS`th failed
    /// encode, and returns the encoder's error.
    ///
    /// The budget's whole purpose is to sit between two bad
    /// behaviours: returning on the first failure freezes the
    /// viewer's video over one transient, because nothing restarts
    /// this task, and never returning hides a genuinely broken
    /// encoder behind a still picture. Neither end was tested, so
    /// this pins the exact count: the frame the task gave up on is
    /// the 30th it asked for, not the 1st and not the 31st.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn task_gives_up_on_the_last_frame_of_the_error_budget() {
        let encoder = H264Encoder::new(64, 64, 30).expect("init");
        // Every frame is rejected.
        let (source, calls) = ScriptedFrameSource::new(64, 64, vec![false]);
        let (tx, _rx) = mpsc::channel(16);
        // Held open: a dropped control sender stops the task with
        // Ok(()) at the next tick, which would hide the failure.
        let (_ctl_tx, ctl_rx) = mpsc::channel(4);

        // 1000 fps keeps the tick at 1ms, so the whole budget is
        // about 30ms of wall clock.
        let handle = EncoderTask::spawn(encoder, source, tx, ctl_rx, 1000);

        let result = tokio::time::timeout(Duration::from_secs(10), handle)
            .await
            .expect("the task should give up well inside the timeout")
            .expect("join");

        let err = result.expect_err("a permanently failing encoder must surface as an error");
        assert!(
            err.to_string().contains("encode_cropped"),
            "the error should be the encoder's own, got: {}",
            err
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            MAX_CONSECUTIVE_ERRORS,
            "the task should give up on frame {} and ask for no more",
            MAX_CONSECUTIVE_ERRORS
        );
    }

    /// One good frame resets the budget, which is what makes the
    /// errors *consecutive*.
    ///
    /// Without the reset the counter is a lifetime total, and a
    /// session that hits one bad frame every few minutes eventually
    /// dies of them. The script fails 29 times -- one short of the
    /// budget -- succeeds once, and then fails forever, so the task
    /// must survive past frame 30 and give up on frame 59.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_good_frame_resets_the_error_budget() {
        let encoder = H264Encoder::new(64, 64, 30).expect("init");
        let mut script = vec![false; (MAX_CONSECUTIVE_ERRORS - 1) as usize];
        script.push(true);
        script.push(false);
        let (source, calls) = ScriptedFrameSource::new(64, 64, script);
        let (tx, _rx) = mpsc::channel(16);
        let (_ctl_tx, ctl_rx) = mpsc::channel(4);

        let handle = EncoderTask::spawn(encoder, source, tx, ctl_rx, 1000);

        let result = tokio::time::timeout(Duration::from_secs(10), handle)
            .await
            .expect("the task should give up well inside the timeout")
            .expect("join");

        result.expect_err("the second run of failures must still end the task");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            MAX_CONSECUTIVE_ERRORS * 2,
            "29 failures, a success, then a full budget of failures is {} frames",
            MAX_CONSECUTIVE_ERRORS * 2
        );
    }

    /// The same budget covers an encoder that cannot be rebuilt.
    ///
    /// A resize is the one thing that rebuilds the encoder
    /// mid-session, and a rebuild that fails keeps the old encoder
    /// and skips the frame. That branch has its own copy of the
    /// budget check, so it gets its own test: a source stuck at a
    /// size no encoder can be built for must end the task, not spin
    /// forever.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn task_gives_up_when_the_encoder_cannot_be_rebuilt() {
        let encoder = H264Encoder::new(64, 64, 30).expect("init");
        let (source, calls) = UnbuildableFrameSource::new();
        let (tx, _rx) = mpsc::channel(16);
        let (_ctl_tx, ctl_rx) = mpsc::channel(4);

        let handle = EncoderTask::spawn(encoder, source, tx, ctl_rx, 1000);

        let result = tokio::time::timeout(Duration::from_secs(10), handle)
            .await
            .expect("the task should give up well inside the timeout")
            .expect("join");

        let err = result.expect_err("a rebuild that never succeeds must surface as an error");
        assert!(
            err.to_string().contains("dimensions too small"),
            "the error should be the one `H264Encoder::new` refused with, got: {}",
            err
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            MAX_CONSECUTIVE_ERRORS,
            "the rebuild path should share the {}-frame budget",
            MAX_CONSECUTIVE_ERRORS
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn task_emits_frames_with_propagated_timestamps() {
        let encoder = H264Encoder::new(64, 64, 30).expect("init");
        let source = CountedFrameSource::new(64, 64, 5);
        let (tx, mut rx) = mpsc::channel(16);
        let (ctl_tx, ctl_rx) = mpsc::channel(4);

        // 60 fps → 16ms tick; 5 frames takes ~80ms.
        let handle = EncoderTask::spawn(encoder, source, tx, ctl_rx, 60);

        // Drain frames until source is exhausted; we have to send Stop
        // because next_frame returning None doesn't stop the task.
        let mut frames = Vec::new();
        let drain = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while let Some(frame) = rx.recv().await {
                frames.push(frame);
                if frames.len() == 5 {
                    break;
                }
            }
        })
        .await;
        assert!(drain.is_ok(), "drain timed out");
        ctl_tx.send(EncoderControl::Stop).await.expect("send stop");

        tokio::time::timeout(std::time::Duration::from_secs(2), handle)
            .await
            .expect("task didn't stop in time")
            .expect("join")
            .expect("task returned error");

        assert_eq!(frames.len(), 5);
        assert_eq!(frames[0].timestamp_us, 0);
        assert_eq!(frames[1].timestamp_us, 33_333);
        assert!(frames[0].keyframe, "first frame should be a keyframe");
    }

    /// An opaque RGBA frame of the given size, alpha set so the
    /// buffer is not entirely zero.
    fn solid_frame(width: u32, height: u32) -> Vec<u8> {
        let mut buf = vec![0u8; (width as usize) * (height as usize) * 4];
        for px in buf.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
        buf
    }

    /// Yields `switch_after` frames at one size then switches to
    /// another, as the surface mirror does when vdagent resizes the
    /// guest.
    struct ResizingFrameSource {
        before: (u32, u32, Vec<u8>),
        after: (u32, u32, Vec<u8>),
        produced: u32,
        switch_after: u32,
    }

    impl ResizingFrameSource {
        fn new(before: (u32, u32), after: (u32, u32), switch_after: u32) -> Self {
            Self {
                before: (before.0, before.1, solid_frame(before.0, before.1)),
                after: (after.0, after.1, solid_frame(after.0, after.1)),
                produced: 0,
                switch_after,
            }
        }
    }

    impl FrameSource for ResizingFrameSource {
        fn next_frame(&mut self) -> Option<FrameRef<'_>> {
            let timestamp_us = (self.produced as u64) * 33_333;
            let first = self.produced < self.switch_after;
            self.produced += 1;
            let (width, height, rgba) = if first { &self.before } else { &self.after };
            Some(FrameRef {
                width: *width,
                height: *height,
                rgba,
                timestamp_us,
            })
        }
    }

    /// Drive a resizing source and return the frames it produced,
    /// asserting the task neither died nor stalled.
    async fn frames_across_resize(
        start: (u32, u32),
        end: (u32, u32),
        want: usize,
    ) -> Vec<EncodedFrame> {
        let encoder = H264Encoder::new(start.0, start.1, 30).expect("init");
        let source = ResizingFrameSource::new(start, end, 2);
        let (tx, mut rx) = mpsc::channel(16);
        let (ctl_tx, ctl_rx) = mpsc::channel(4);
        let handle = EncoderTask::spawn(encoder, source, tx, ctl_rx, 60);

        let mut frames = Vec::new();
        let drain = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(frame) = rx.recv().await {
                frames.push(frame);
                if frames.len() == want {
                    break;
                }
            }
        })
        .await;
        assert!(drain.is_ok(), "timed out draining frames");
        // The drain loop also ends when the sender is dropped, so
        // count the frames rather than trust that it finished: an
        // encoder that dies at the resize closes the channel, and
        // the loop then exits cleanly having collected too few.
        assert_eq!(
            frames.len(),
            want,
            "encoder stopped producing across the resize {}x{} -> {}x{}",
            start.0,
            start.1,
            end.0,
            end.1
        );
        ctl_tx.send(EncoderControl::Stop).await.expect("send stop");

        tokio::time::timeout(std::time::Duration::from_secs(2), handle)
            .await
            .expect("task didn't stop in time")
            .expect("join")
            .expect("task returned error across the resize");

        frames
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_mid_session_resize_rebuilds_the_encoder() {
        // Before this was handled, the first frame at the new size
        // failed H264Encoder::encode's length check, the task
        // returned Err, and the viewer's video froze until the
        // next offer restarted the pipeline.
        let frames = frames_across_resize((64, 64), (32, 32), 4).await;

        // The first frame at the new size must be an IDR: the
        // decoder needs the new SPS/PPS before it can use anything
        // that follows.
        assert!(
            frames[2].keyframe,
            "first frame after the resize should be a keyframe"
        );
    }

    /// The same resize, but to a size with both dimensions odd.
    ///
    /// This is the shape the browser actually produces: it asks the
    /// guest for `Math.round()` of a CSS viewport, and X grants odd
    /// modes. The resize check used to compare the raw frame size
    /// against the encoder's rounded-down size, so an odd surface
    /// never compared equal — the encoder was rebuilt on every single
    /// frame and then failed its length check, killing the task on
    /// the first frame after the resize this feature exists to
    /// support.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_resize_to_odd_dimensions_keeps_encoding() {
        let frames = frames_across_resize((64, 64), (63, 45), 4).await;
        assert!(
            frames[2].keyframe,
            "first frame after the odd resize should be a keyframe"
        );
    }

    /// An odd source that does not change its *rounded* size must not
    /// count as a resize. 65x65 and 64x64 both round to 64x64, so the
    /// encoder is already correct for it and rebuilding would throw
    /// away the reference frames for nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_odd_source_that_rounds_the_same_is_not_a_resize() {
        let frames = frames_across_resize((64, 64), (65, 65), 4).await;
        assert!(
            !frames[2].keyframe,
            "rounding to the same size should not have forced a keyframe"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn request_keyframe_marks_next_frame_idr() {
        let encoder = H264Encoder::new(64, 64, 30).expect("init");
        let source = CountedFrameSource::new(64, 64, 10);
        let (tx, mut rx) = mpsc::channel(16);
        let (ctl_tx, ctl_rx) = mpsc::channel(4);

        let handle = EncoderTask::spawn(encoder, source, tx, ctl_rx, 60);

        // Receive first frame (will be a keyframe by default).
        let first = rx.recv().await.expect("first frame");
        assert!(first.keyframe);

        // Receive a few P-frames.
        for _ in 0..3 {
            let f = rx.recv().await.expect("p frame");
            assert!(!f.keyframe);
        }

        // Request keyframe.
        ctl_tx
            .send(EncoderControl::RequestKeyframe)
            .await
            .expect("send req");

        // The next frame the task encodes should be a keyframe.
        // Because of timing, we may need to drain up to a couple of
        // already-in-flight P-frames before the keyframe arrives.
        let mut saw_keyframe = false;
        for _ in 0..3 {
            let f = tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
                .await
                .expect("recv timed out")
                .expect("recv");
            if f.keyframe {
                saw_keyframe = true;
                break;
            }
        }
        assert!(
            saw_keyframe,
            "expected a keyframe within 3 frames of RequestKeyframe"
        );

        ctl_tx.send(EncoderControl::Stop).await.expect("send stop");
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), handle).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stop_terminates_task() {
        let encoder = H264Encoder::new(64, 64, 30).expect("init");
        let source = CountedFrameSource::new(64, 64, 1000);
        let (tx, _rx) = mpsc::channel(16);
        let (ctl_tx, ctl_rx) = mpsc::channel(4);

        let handle = EncoderTask::spawn(encoder, source, tx, ctl_rx, 30);

        // Let it run briefly then stop.
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        ctl_tx.send(EncoderControl::Stop).await.expect("send stop");

        let res = tokio::time::timeout(std::time::Duration::from_secs(2), handle)
            .await
            .expect("task didn't stop in time")
            .expect("join");
        assert!(res.is_ok());
    }

    /// Dropping the receiver stops the task even when it has no frame
    /// to send.
    ///
    /// The source here yields one frame and then nothing, like a
    /// static screen, and the control channel is held open, so the
    /// only way out is noticing the receiver has gone. Before the task
    /// checked for that every tick it noticed only when a send failed,
    /// and with no further frames there was never another send: the
    /// task ran forever, and so did the drop of the runtime that
    /// spawned it (#330).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropping_the_receiver_stops_an_idle_task() {
        let encoder = H264Encoder::new(64, 64, 30).expect("init");
        let source = CountedFrameSource::new(64, 64, 1);
        let (tx, mut rx) = mpsc::channel(16);
        let (_ctl_tx, ctl_rx) = mpsc::channel(4);

        let handle = EncoderTask::spawn(encoder, source, tx, ctl_rx, 30);

        // Take the one frame, so the task is idle rather than mid-send.
        tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("the first frame should arrive")
            .expect("channel open");
        drop(rx);

        let res = tokio::time::timeout(std::time::Duration::from_secs(2), handle)
            .await
            .expect("an idle task should stop once its receiver is dropped")
            .expect("join");
        assert!(res.is_ok());
    }

    #[test]
    fn rejects_zero_fps() {
        // Run the inner `run` directly to sidestep the tokio runtime.
        let encoder = H264Encoder::new(64, 64, 30).expect("init");
        let source = CountedFrameSource::new(64, 64, 1);
        let (tx, _rx) = mpsc::channel(1);
        let (_ctl_tx, ctl_rx) = mpsc::channel(1);
        let res = run(encoder, source, tx, ctl_rx, 0);
        assert!(res.is_err());
    }
}
