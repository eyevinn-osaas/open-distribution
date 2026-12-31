//! The program pipeline. It runs from start to shutdown and never depends on the input or the
//! graphics being there: a black slate and silence are always mixed underneath them.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use anyhow::{Context, Result};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

use crate::backend::VideoBackend;
use crate::config::{Config, Size};
use crate::gst_util::{self, SharedContext};
use crate::output::Output;
use crate::thumbnail::Thumbnailer;

/// Transparent frame used to start with and to clear the graphics layer.
const BLANK: Size = Size {
    width: 64,
    height: 64,
};

pub struct Program {
    pub pipeline: gst::Pipeline,
    pub video_in: gst_app::AppSrc,
    pub audio_in: gst_app::AppSrc,
    graphics_in: gst_app::AppSrc,
    pub outputs: Vec<Arc<Output>>,
    pub muxed_buffers: Arc<AtomicU64>,
    /// Composed program frames.
    pub frames: Arc<AtomicU64>,
    /// Longest time from a frame's timestamp to it leaving the compositor, since last read.
    compose_latency_ns: Arc<AtomicU64>,
    pub input_thumbnail: Option<Arc<Thumbnailer>>,
    pub program_thumbnail: Option<Arc<Thumbnailer>>,
}

pub const AUDIO_CAPS: &str = "audio/x-raw,format=S16LE,rate=48000,channels=2,layout=interleaved";

fn description(cfg: &Config, backend: VideoBackend) -> String {
    let Size { width, height } = cfg.size;
    let format = backend.format();
    let upload = backend.upload();
    let composed = backend.caps(backend.compose_format(), cfg.size, Some(cfg.fps));
    let after = backend.after_compose();
    let pad = |n: u32, extra: &str| {
        format!("sink_{n}::zorder={n} sink_{n}::width={width} sink_{n}::height={height} {extra}")
    };
    let mut d = format!(
        "{compositor} name=comp force-live=true ignore-inactive-pads=true latency=200000000 \
         {p0} {p1} {p2} ! {composed} ! {after}tee name=v \
         videotestsrc is-live=true pattern=black ! video/x-raw,format={format},width=64,height=64,framerate={fps}/1 ! {upload}queue ! comp.sink_0 \
         appsrc name=video_in format=time is-live=true max-buffers=50 leaky-type=downstream ! queue ! comp.sink_1 \
         appsrc name=graphics_in format=time is-live=true max-buffers=4 leaky-type=downstream ! {upload}queue ! comp.sink_2 \
         audiomixer name=amix force-live=true ignore-inactive-pads=true latency=200000000 ! {AUDIO_CAPS} \
         ! audioconvert ! avenc_aac name=aenc ! aacparse ! tee name=a \
         audiotestsrc is-live=true wave=silence ! {AUDIO_CAPS} ! queue ! amix. \
         appsrc name=audio_in format=time is-live=true max-buffers=200 leaky-type=downstream ! queue ! amix. \
         v. ! queue leaky=downstream max-size-buffers=1 ! appsink name=stills sync=false async=false max-buffers=1 drop=true ",
        compositor = backend.compositor(),
        fps = cfg.fps,
        p0 = pad(0, ""),
        p1 = pad(1, "sink_1::sizing-policy=keep-aspect-ratio sink_1::max-last-buffer-repeat=1000000000"),
        p2 = pad(2, ""),
    );
    for (i, out) in cfg.outputs.iter().enumerate() {
        let scale = if out.size == cfg.size {
            String::new()
        } else {
            format!(
                "{} ! {} ! ",
                backend.scale(),
                backend.caps(format, out.size, None)
            )
        };
        d.push_str(&format!(
            "v. ! queue ! {scale}{encoder} ! h264parse config-interval=-1 \
             ! video/x-h264,stream-format=byte-stream,alignment=au ! queue ! mux{i}. \
             a. ! queue ! mux{i}. \
             mpegtsmux name=mux{i} alignment=7 ! appsink name=ts{i} sync=false max-buffers=2000 drop=true ",
            encoder = backend.encoder(&format!("venc{i}")),
        ));
    }
    d
}

impl Program {
    pub fn new(cfg: &Config, backend: VideoBackend, context: &SharedContext) -> Result<Self> {
        let pipeline = gst_util::launch(&description(cfg, backend))?;
        context.attach(&pipeline);

        for (i, out) in cfg.outputs.iter().enumerate() {
            let encoder = gst_util::by_name(&pipeline, &format!("venc{i}"))?;
            backend.configure_encoder(&encoder, out.bitrate_kbps, cfg.fps * cfg.gop_seconds);
        }
        let aenc = gst_util::by_name(&pipeline, "aenc")?;
        gst_util::set_if_supported(
            &aenc,
            "bitrate",
            &(cfg.audio_bitrate_kbps * 1000).to_string(),
        );

        let appsrc = |name: &str| -> Result<gst_app::AppSrc> {
            gst_util::by_name(&pipeline, name)?
                .downcast::<gst_app::AppSrc>()
                .map_err(|_| anyhow::anyhow!("{name} is not an appsrc"))
        };
        let video_in = appsrc("video_in")?;
        let audio_in = appsrc("audio_in")?;
        let graphics_in = appsrc("graphics_in")?;
        audio_in.set_caps(Some(&AUDIO_CAPS.parse()?));

        let muxed_buffers = Arc::new(AtomicU64::new(0));
        let mut outputs = Vec::new();
        for (i, out) in cfg.outputs.iter().enumerate() {
            let output = Arc::new(Output::start(out.clone())?);
            let sink = gst_util::by_name(&pipeline, &format!("ts{i}"))?
                .downcast::<gst_app::AppSink>()
                .map_err(|_| anyhow::anyhow!("not an appsink"))?;
            let (target, counter) = (output.clone(), muxed_buffers.clone());
            sink.set_callbacks(
                gst_app::AppSinkCallbacks::builder()
                    .new_sample(move |sink| {
                        let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                        if let Some(buffer) = sample.buffer_owned() {
                            counter.fetch_add(1, Ordering::Relaxed);
                            target.send(buffer);
                        }
                        Ok(gst::FlowSuccess::Ok)
                    })
                    .build(),
            );
            outputs.push(output);
        }

        let frames = Arc::new(AtomicU64::new(0));
        let compose_latency_ns = Arc::new(AtomicU64::new(0));
        let (count, latency) = (frames.clone(), compose_latency_ns.clone());
        let program_thumbnail = Thumbnailer::optional("program", backend, context);
        let stills = program_thumbnail.clone();
        gst_util::by_name(&pipeline, "stills")?
            .downcast::<gst_app::AppSink>()
            .map_err(|_| anyhow::anyhow!("not an appsink"))?
            .set_callbacks(
                gst_app::AppSinkCallbacks::builder()
                    .new_sample(move |sink| {
                        let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                        let Some(buffer) = sample.buffer_owned() else {
                            return Ok(gst::FlowSuccess::Ok);
                        };
                        count.fetch_add(1, Ordering::Relaxed);
                        let now = sink.current_running_time();
                        if let (Some(now), Some(pts)) = (now, buffer.pts()) {
                            latency
                                .fetch_max(now.saturating_sub(pts).nseconds(), Ordering::Relaxed);
                        }
                        if let Some(stills) = &stills {
                            stills.offer(&buffer, sample.caps());
                        }
                        Ok(gst::FlowSuccess::Ok)
                    })
                    .build(),
            );

        let program = Self {
            pipeline,
            video_in,
            audio_in,
            graphics_in,
            outputs,
            muxed_buffers,
            frames,
            compose_latency_ns,
            input_thumbnail: Thumbnailer::optional("input", backend, context),
            program_thumbnail,
        };
        Ok(program)
    }

    pub fn start(&self) -> Result<()> {
        self.pipeline
            .set_state(gst::State::Playing)
            .context("cannot start the program pipeline")?;
        self.clear_graphics();
        Ok(())
    }

    pub fn take_compose_latency_ms(&self) -> f64 {
        self.compose_latency_ns.swap(0, Ordering::Relaxed) as f64 / 1e6
    }

    pub fn running_time(&self) -> Option<gst::ClockTime> {
        self.pipeline.current_running_time()
    }

    /// Put a new frame on the graphics layer. The compositor keeps it until the next one.
    pub fn push_graphics(&self, mut buffer: gst::Buffer, caps: &gst::Caps) {
        let Some(now) = self.running_time() else {
            return;
        };
        {
            let buffer = buffer.make_mut();
            buffer.set_pts(now);
            buffer.set_dts(gst::ClockTime::NONE);
            buffer.set_duration(gst::ClockTime::NONE);
        }
        if self.graphics_in.caps().as_ref() != Some(caps) {
            self.graphics_in.set_caps(Some(caps));
        }
        let _ = self.graphics_in.push_buffer(buffer);
    }

    pub fn clear_graphics(&self) {
        let caps = gst::Caps::builder("video/x-raw")
            .field("format", "BGRA")
            .field("width", BLANK.width as i32)
            .field("height", BLANK.height as i32)
            .field("framerate", gst::Fraction::new(0, 1))
            .build();
        let blank = gst::Buffer::from_slice(vec![0u8; (BLANK.width * BLANK.height * 4) as usize]);
        self.push_graphics(blank, &caps);
    }
}
