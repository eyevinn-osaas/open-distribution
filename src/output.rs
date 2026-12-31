//! One SRT output. It has its own small pipeline fed with MPEG-TS, so an unreachable or failing
//! destination only affects itself.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

use crate::config::OutputConfig;
use crate::gst_util;

const RETRY_MIN: Duration = Duration::from_secs(1);
/// A destination that keeps failing is tried (and logged) this seldom at most.
const RETRY_MAX: Duration = Duration::from_secs(10);
/// An attempt that lasted this long was waiting for the peer, not failing outright.
const WAITED: Duration = Duration::from_secs(2);
/// Retry delay after such an attempt: a peer behind a relay is only met while we are connecting.
const RETRY_WAITING: Duration = Duration::from_millis(200);
/// Attempts that never connect are logged this seldom.
const LOG_EVERY: Duration = Duration::from_secs(60);

pub struct Output {
    pub name: String,
    source: Arc<Mutex<Option<gst_app::AppSrc>>>,
    sink: Arc<Mutex<Option<gst::Element>>>,
    running: Arc<AtomicBool>,
    connected: Arc<AtomicBool>,
    bytes: Arc<AtomicU64>,
    restarts: Arc<AtomicU64>,
}

/// One datagram of MPEG-TS null packets: no programme data and no timestamps.
fn filler() -> gst::Buffer {
    let mut packet = [0xffu8; 188];
    packet[..4].copy_from_slice(&[0x47, 0x1f, 0xff, 0x10]);
    gst::Buffer::from_slice(packet.repeat(7))
}

/// SRT reports socket statistics (or, as listener, its callers) only once there is a peer.
fn has_peer(sink: &gst::Element) -> bool {
    let stats = sink.property::<gst::Structure>("stats");
    stats.has_field("rtt-ms") || stats.has_field("callers")
}

/// `wait-for-connection` must stay on: with it off, `srtsink` busy loops for as long as the socket
/// is connecting, which behind an SRT Splice relay is until a subscriber arrives.
fn build(cfg: &OutputConfig) -> Result<(gst::Pipeline, gst_app::AppSrc, gst::Element)> {
    let pipeline = gst_util::launch(
        "appsrc name=in format=time is-live=true do-timestamp=true max-buffers=2000 leaky-type=downstream \
         caps=video/mpegts,systemstream=true,packetsize=188 ! srtsink name=out sync=false async=false wait-for-connection=true",
    )?;
    let sink = gst_util::by_name(&pipeline, "out")?;
    sink.set_property("uri", &cfg.url);
    // srtsink's own reconnect keeps the buffer it was writing and sends it to the next receiver,
    // with timestamps from before the gap. Fail instead: the pipeline is rebuilt with nothing in it.
    sink.set_property("auto-reconnect", false);
    let source = gst_util::by_name(&pipeline, "in")?
        .downcast::<gst_app::AppSrc>()
        .map_err(|_| anyhow::anyhow!("not an appsrc"))?;
    Ok((pipeline, source, sink))
}

impl Output {
    pub fn start(cfg: OutputConfig) -> Result<Self> {
        let output = Self {
            name: cfg.name.clone(),
            source: Arc::default(),
            sink: Arc::default(),
            running: Arc::default(),
            connected: Arc::default(),
            bytes: Arc::default(),
            restarts: Arc::default(),
        };
        let (source, sink, running, connected, restarts) = (
            output.source.clone(),
            output.sink.clone(),
            output.running.clone(),
            output.connected.clone(),
            output.restarts.clone(),
        );
        std::thread::Builder::new().name(cfg.name.clone()).spawn(move || {
            let mut retry = RETRY_MIN;
            let mut logged: Option<Instant> = None;
            loop {
            let started = Instant::now();
            match build(&cfg) {
                Ok((pipeline, appsrc, srtsink)) => {
                    if pipeline.set_state(gst::State::Playing).is_ok() {
                        *source.lock().unwrap() = Some(appsrc);
                        *sink.lock().unwrap() = Some(srtsink);
                        running.store(true, Ordering::Relaxed);
                        if let Some(bus) = pipeline.bus() {
                            if let Some(msg) = bus.timed_pop_filtered(gst::ClockTime::NONE, &[gst::MessageType::Error, gst::MessageType::Eos]) {
                                if let gst::MessageView::Error(e) = msg.view() {
                                    let lost = connected.load(Ordering::Relaxed);
                                    if lost || logged.is_none_or(|at| at.elapsed() >= LOG_EVERY) {
                                        logged = Some(Instant::now());
                                        tracing::warn!(output = %cfg.name, error = %gst_util::redact(&e.error().to_string()), "output failed, retrying");
                                    }
                                }
                            }
                        }
                    } else {
                        tracing::warn!(output = %cfg.name, "output cannot start, retrying");
                    }
                    running.store(false, Ordering::Relaxed);
                    *source.lock().unwrap() = None;
                    *sink.lock().unwrap() = None;
                    connected.store(false, Ordering::Relaxed);
                    let _ = pipeline.set_state(gst::State::Null);
                }
                Err(e) => tracing::error!(output = %cfg.name, error = %gst_util::redact(&e.to_string()), "cannot build output"),
            }
            restarts.fetch_add(1, Ordering::Relaxed);
            if started.elapsed() >= WAITED {
                std::thread::sleep(RETRY_WAITING);
                retry = RETRY_MIN;
            } else {
                std::thread::sleep(retry);
                retry = (retry * 2).min(RETRY_MAX);
            }
        }})?;
        Ok(output)
    }

    /// Never blocks. While there is no peer the data is replaced by null packets: srtsink only
    /// connects when it has something to write, and it holds on to that buffer until a peer is
    /// there. A held programme buffer would reach the receiver with old timestamps.
    pub fn send(&self, mut buffer: gst::Buffer) {
        let source = self.source.lock().unwrap().clone();
        if !self.connected.load(Ordering::Relaxed) {
            let sink = self.sink.lock().unwrap().clone();
            if sink.is_some_and(|s| has_peer(&s)) {
                self.connected.store(true, Ordering::Relaxed);
            } else {
                if let Some(source) = source {
                    let _ = source.push_buffer(filler());
                }
                return;
            }
        }
        if let Some(source) = source {
            self.bytes
                .fetch_add(buffer.size() as u64, Ordering::Relaxed);
            {
                let buffer = buffer.make_mut();
                buffer.set_pts(gst::ClockTime::NONE);
                buffer.set_dts(gst::ClockTime::NONE);
            }
            let _ = source.push_buffer(buffer);
        }
    }

    pub fn status(&self) -> serde_json::Value {
        let sink = self.sink.lock().unwrap().clone();
        // SRT's own counter: stays at zero while nobody receives.
        let sent = sink
            .map(|s| s.property::<gst::Structure>("stats"))
            .and_then(|s| s.get::<u64>("bytes-sent-total").ok())
            .unwrap_or(0);
        serde_json::json!({
            "name": self.name,
            "running": self.running.load(Ordering::Relaxed),
            "connected": self.connected.load(Ordering::Relaxed),
            "bytesQueued": self.bytes.load(Ordering::Relaxed),
            "srtBytesSent": sent,
            "restarts": self.restarts.load(Ordering::Relaxed),
        })
    }
}
