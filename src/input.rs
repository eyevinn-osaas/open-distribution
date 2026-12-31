//! The input pipeline: receive, decode and hand frames to the program pipeline. It is torn down and
//! rebuilt on any failure; the program keeps running meanwhile.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

use crate::backend::VideoBackend;
use crate::config::Config;
use crate::gst_util::{self, SharedContext};
use crate::program::{Program, AUDIO_CAPS};

const RETRY: Duration = Duration::from_secs(1);
const STALL: Duration = Duration::from_secs(10);

#[derive(Default)]
pub struct InputStats {
    pub video_frames: AtomicU64,
    pub audio_buffers: AtomicU64,
    pub restarts: AtomicU64,
    pub last_video: Mutex<Option<Instant>>,
}

/// Maps input timestamps onto the program timeline. One offset for audio and video keeps them in sync.
#[derive(Default)]
struct Timeline {
    offset_ns: Option<i64>,
}

impl Timeline {
    fn map(&mut self, pts: u64, now: u64, buffer_ns: u64, is_video: bool) -> Option<u64> {
        let pts = pts as i64;
        let now = now as i64;
        let in_window = |offset: i64| {
            let at = pts + offset;
            at > now - 500_000_000 && at < now + buffer_ns as i64 + 1_500_000_000
        };
        match self.offset_ns {
            Some(offset) if !is_video || in_window(offset) => {}
            _ if is_video => self.offset_ns = Some(now + buffer_ns as i64 - pts),
            _ => return None,
        }
        self.offset_ns.map(|o| (pts + o).max(0) as u64)
    }
}

fn source_description(url: &str) -> &'static str {
    if url.starts_with("srt://") {
        "srtsrc name=src ! queue ! decodebin name=dec"
    } else {
        "rtmp2src name=src ! queue ! decodebin name=dec"
    }
}

fn build(cfg: &Config, backend: VideoBackend) -> Result<gst::Pipeline> {
    let video = format!(
        "queue name=vq ! {} ! appsink name=video sync=false max-buffers=8 drop=false",
        backend.input_convert()
    );
    let audio = format!("queue name=aq ! audioconvert ! audioresample ! {AUDIO_CAPS} ! appsink name=audio sync=false");

    if cfg.input_url.starts_with("test://") {
        let size = cfg.size;
        return gst_util::launch(&format!(
            "videotestsrc is-live=true pattern=smpte horizontal-speed=4 ! video/x-raw,format=NV12,width={},height={},framerate={}/1 ! {video} \
             audiotestsrc is-live=true wave=sine volume=0.2 ! {audio}",
            size.width, size.height, cfg.fps
        ));
    }

    let pipeline = gst_util::launch(source_description(&cfg.input_url))?;
    let src = gst_util::by_name(&pipeline, "src")?;
    let property = if cfg.input_url.starts_with("srt://") {
        "uri"
    } else {
        "location"
    };
    src.set_property(property, &cfg.input_url);

    // Attach a chain for the first video and the first audio stream that decodebin finds.
    let weak = pipeline.downgrade();
    gst_util::by_name(&pipeline, "dec")?.connect_pad_added(move |_, pad| {
        let Some(pipeline) = weak.upgrade() else {
            return;
        };
        let caps = pad.current_caps().unwrap_or_else(|| pad.query_caps(None));
        let Some(media) = caps.structure(0).map(|s| s.name().to_string()) else {
            return;
        };
        let (chain, first, sink) = if media.starts_with("video/") {
            (&video, "vq", "video")
        } else if media.starts_with("audio/") {
            (&audio, "aq", "audio")
        } else {
            return;
        };
        if pipeline.by_name(sink).is_some() {
            return;
        }
        let result = (|| -> Result<()> {
            let bin = gst::parse::bin_from_description(chain, false)?;
            pipeline.add(&bin)?;
            let entry = bin
                .by_name(first)
                .and_then(|e| e.static_pad("sink"))
                .ok_or_else(|| anyhow::anyhow!("no sink pad"))?;
            let ghost = gst::GhostPad::with_target(&entry)?;
            bin.add_pad(&ghost)?;
            bin.sync_state_with_parent()?;
            pad.link(&ghost)?;
            if sink == "video" {
                pad.connect_notify(Some("caps"), |pad, _| {
                    if let Some(caps) = pad.current_caps() {
                        tracing::info!(%caps, "decoder output caps");
                    }
                });
                if let Some(caps) = pad.current_caps() {
                    tracing::info!(%caps, "decoder output caps");
                }
            }
            Ok(())
        })();
        match result {
            Ok(()) => tracing::info!(stream = %media, "input stream linked"),
            Err(e) => tracing::warn!(stream = %media, error = %e, "cannot use input stream"),
        }
    });
    Ok(pipeline)
}

fn forward(
    sink: &gst_app::AppSink,
    program: &Program,
    timeline: &Mutex<Timeline>,
    buffer_ns: u64,
    is_video: bool,
    stats: &InputStats,
) -> Result<gst::FlowSuccess, gst::FlowError> {
    let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
    let (Some(buffer), Some(segment)) = (sample.buffer_owned(), sample.segment()) else {
        return Ok(gst::FlowSuccess::Ok);
    };
    let running = segment
        .downcast_ref::<gst::ClockTime>()
        .and_then(|s| buffer.pts().and_then(|pts| s.to_running_time(pts)));
    let (Some(running), Some(now)) = (running, program.running_time()) else {
        return Ok(gst::FlowSuccess::Ok);
    };
    let Some(at) =
        timeline
            .lock()
            .unwrap()
            .map(running.nseconds(), now.nseconds(), buffer_ns, is_video)
    else {
        return Ok(gst::FlowSuccess::Ok);
    };
    let mut buffer = buffer;
    {
        let buffer = buffer.make_mut();
        buffer.set_pts(gst::ClockTime::from_nseconds(at));
        buffer.set_dts(gst::ClockTime::NONE);
    }
    if is_video {
        if let Some(caps) = sample.caps() {
            if program.video_in.caps().as_ref().map(|c| c.as_ref()) != Some(caps) {
                tracing::info!(%caps, "input video caps");
                program.video_in.set_caps(Some(&caps.to_owned()));
            }
        }
        if let Some(stills) = &program.input_thumbnail {
            stills.offer(&buffer, sample.caps());
        }
        *stats.last_video.lock().unwrap() = Some(Instant::now());
        let _ = program.video_in.push_buffer(buffer);
        stats.video_frames.fetch_add(1, Ordering::Relaxed);
    } else {
        let _ = program.audio_in.push_buffer(buffer);
        stats.audio_buffers.fetch_add(1, Ordering::Relaxed);
    }
    Ok(gst::FlowSuccess::Ok)
}

/// Connects appsinks as they appear (they are added dynamically for network inputs).
fn connect_sink(
    element: &gst::Element,
    program: &Arc<Program>,
    timeline: &Arc<Mutex<Timeline>>,
    buffer_ns: u64,
    stats: &Arc<InputStats>,
) {
    let Some(sink) = element.downcast_ref::<gst_app::AppSink>() else {
        return;
    };
    let is_video = match sink.name().as_str() {
        "video" => true,
        "audio" => false,
        _ => return,
    };
    let (program, timeline, stats) = (program.clone(), timeline.clone(), stats.clone());
    sink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| forward(sink, &program, &timeline, buffer_ns, is_video, &stats))
            .build(),
    );
}

/// Which decoder `decodebin` picked: a software decoder here costs CPU and a copy to the GPU.
fn log_decoder(element: &gst::Element) {
    let Some(factory) = element.factory() else {
        return;
    };
    let klass = factory.metadata("klass").unwrap_or_default();
    if klass.contains("Decoder") && klass.contains("Video") {
        tracing::info!(decoder = %factory.name(), "video decoder");
    }
}

fn run_once(
    cfg: &Config,
    backend: VideoBackend,
    context: &SharedContext,
    program: &Arc<Program>,
    stats: &Arc<InputStats>,
) -> Result<()> {
    let pipeline = build(cfg, backend)?;
    context.attach(&pipeline);
    let timeline = Arc::new(Mutex::new(Timeline::default()));
    let buffer_ns = cfg.input_buffer_ms * 1_000_000;
    {
        let (program, timeline, stats) = (program.clone(), timeline.clone(), stats.clone());
        pipeline.connect_deep_element_added(move |_, _, element| {
            log_decoder(element);
            connect_sink(element, &program, &timeline, buffer_ns, &stats)
        });
    }
    for element in pipeline.iterate_recurse().into_iter().flatten() {
        connect_sink(&element, program, &timeline, buffer_ns, stats);
    }

    let bus = pipeline.bus().ok_or_else(|| anyhow::anyhow!("no bus"))?;
    let result = (|| {
        pipeline.set_state(gst::State::Playing)?;
        let mut seen = (stats.video_frames.load(Ordering::Relaxed), Instant::now());
        let mut had_frames = false;
        loop {
            if let Some(msg) = bus.timed_pop_filtered(
                gst::ClockTime::from_seconds(1),
                &[gst::MessageType::Error, gst::MessageType::Eos],
            ) {
                if let gst::MessageView::Error(e) = msg.view() {
                    anyhow::bail!("{}", gst_util::redact(&e.error().to_string()));
                }
                anyhow::bail!("end of stream");
            }
            let frames = stats.video_frames.load(Ordering::Relaxed);
            if frames != seen.0 {
                seen = (frames, Instant::now());
                had_frames = true;
            } else if had_frames && seen.1.elapsed() > STALL {
                anyhow::bail!("no video for {} s", STALL.as_secs());
            }
        }
    })();
    let _ = pipeline.set_state(gst::State::Null);
    result
}

pub fn spawn(
    cfg: Arc<Config>,
    backend: VideoBackend,
    context: SharedContext,
    program: Arc<Program>,
) -> Result<Arc<InputStats>> {
    let stats = Arc::new(InputStats::default());
    let shared = stats.clone();
    std::thread::Builder::new().name("input".into()).spawn(move || loop {
        if let Err(e) = run_once(&cfg, backend, &context, &program, &shared) {
            tracing::warn!(error = %gst_util::redact(&e.to_string()), "input lost, showing slate and retrying");
        }
        shared.restarts.fetch_add(1, Ordering::Relaxed);
        std::thread::sleep(RETRY);
    })?;
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::Timeline;

    const S: u64 = 1_000_000_000;

    #[test]
    fn keeps_offset_and_resyncs_on_jumps() {
        let mut t = Timeline::default();
        assert_eq!(t.map(5 * S, 0, S / 2, false), None, "audio waits for video");
        assert_eq!(t.map(10 * S, 100 * S, S / 2, true), Some(100 * S + S / 2));
        assert_eq!(t.map(11 * S, 101 * S, S / 2, true), Some(101 * S + S / 2));
        assert_eq!(t.map(10 * S, 101 * S, S / 2, false), Some(100 * S + S / 2));
        // Timestamp jump: a new offset is picked.
        assert_eq!(t.map(500 * S, 102 * S, S / 2, true), Some(102 * S + S / 2));
    }
}
