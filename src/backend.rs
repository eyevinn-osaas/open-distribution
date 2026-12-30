//! GStreamer fragments for the two video backends.
//!
//! `nvidia` keeps video in CUDA memory from decoder to encoder. `cpu` is the same pipeline in system
//! memory, for development and tests without a GPU.

use gstreamer as gst;
use gstreamer::prelude::*;

use crate::config::{Backend, Size};
use crate::gst_util;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum VideoBackend {
    Nvidia { encoder: &'static str },
    Cpu,
}

impl VideoBackend {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Nvidia { .. } => "nvidia",
            Self::Cpu => "cpu",
        }
    }

    /// Caps of a raw frame in this backend's memory.
    pub fn caps(&self, format: &str, size: Size, fps: Option<u32>) -> String {
        let memory = match self {
            Self::Nvidia { .. } => "(memory:CUDAMemory)",
            Self::Cpu => "",
        };
        let rate = fps.map(|f| format!(",framerate={f}/1")).unwrap_or_default();
        format!(
            "video/x-raw{memory},format={format},width={},height={}{rate}",
            size.width, size.height
        )
    }

    /// Internal program pixel format.
    pub fn format(&self) -> &'static str {
        match self {
            Self::Nvidia { .. } => "NV12",
            Self::Cpu => "I420",
        }
    }

    /// Format the compositor blends in. The CPU compositor converts every layer to its output
    /// format, so that format needs an alpha channel. The CUDA blend uses the layer's own alpha.
    pub fn compose_format(&self) -> &'static str {
        match self {
            Self::Nvidia { .. } => "NV12",
            Self::Cpu => "A420",
        }
    }

    /// Converts the composed frame to the program format.
    pub fn after_compose(&self) -> &'static str {
        match self {
            Self::Nvidia { .. } => "",
            Self::Cpu => "videoconvert ! video/x-raw,format=I420 ! ",
        }
    }

    pub fn compositor(&self) -> &'static str {
        match self {
            Self::Nvidia { .. } => "cudacompositor",
            Self::Cpu => "compositor",
        }
    }

    /// Moves a system memory frame into the backend's memory.
    pub fn upload(&self) -> &'static str {
        match self {
            Self::Nvidia { .. } => "cudaupload ! ",
            Self::Cpu => "",
        }
    }

    /// Converts a decoded frame to the program format, keeping its size.
    pub fn input_convert(&self) -> String {
        match self {
            Self::Nvidia { .. } => {
                "cudaupload ! cudaconvert ! video/x-raw(memory:CUDAMemory),format=NV12".into()
            }
            Self::Cpu => "videoconvert ! video/x-raw,format=I420".into(),
        }
    }

    pub fn scale(&self) -> &'static str {
        match self {
            Self::Nvidia { .. } => "cudaconvertscale",
            Self::Cpu => "videoscale",
        }
    }

    /// The H.264 profile is fixed here: left open, NVENC ends up in constrained baseline.
    pub fn encoder(&self, name: &str) -> String {
        let element = match self {
            Self::Nvidia { encoder } => encoder,
            Self::Cpu => "x264enc",
        };
        format!("{element} name={name} ! video/x-h264,profile=high")
    }

    /// Low latency CBR with a fixed closed GOP, so that IDR frames line up across renditions.
    pub fn configure_encoder(&self, element: &gst::Element, bitrate_kbps: u32, gop: u32) {
        let (bitrate, gop) = (bitrate_kbps.to_string(), gop.to_string());
        let props: &[(&str, &str)] = match self {
            Self::Nvidia { .. } => &[
                ("bitrate", &bitrate),
                ("max-bitrate", &bitrate),
                ("rc-mode", "cbr"),
                ("rate-control", "cbr"),
                ("gop-size", &gop),
                ("strict-gop", "true"),
                ("bframes", "0"),
                ("b-frames", "0"),
                ("rc-lookahead", "0"),
                ("zerolatency", "true"),
                ("preset", "p4"),
                ("tune", "low-latency"),
                ("repeat-sequence-header", "true"),
            ],
            Self::Cpu => &[
                ("bitrate", &bitrate),
                ("key-int-max", &gop),
                ("bframes", "0"),
                ("tune", "zerolatency"),
                ("speed-preset", "veryfast"),
                ("option-string", "scenecut=0"),
            ],
        };
        for (name, value) in props {
            gst_util::set_if_supported(element, name, value);
        }
    }
}

fn exists(factory: &str) -> bool {
    gst::ElementFactory::find(factory).is_some()
}

/// Runs a short pipeline through every GPU element the program needs.
fn probe_nvidia(encoder: &str) -> Result<(), String> {
    for factory in [
        "cudaupload",
        "cudaconvert",
        "cudaconvertscale",
        "cudacompositor",
        "nvh264dec",
    ] {
        if !exists(factory) {
            return Err(format!("element {factory} is not available"));
        }
    }
    let description = format!(
        "cudacompositor name=c ! video/x-raw(memory:CUDAMemory),format=NV12,width=640,height=360 \
         ! cudaconvertscale ! video/x-raw(memory:CUDAMemory),format=NV12,width=320,height=180 ! {encoder} ! video/x-h264,profile=high ! fakesink \
         videotestsrc num-buffers=10 ! video/x-raw,format=NV12,width=640,height=360 ! cudaupload ! c. \
         videotestsrc num-buffers=10 ! video/x-raw,format=BGRA,width=640,height=360 ! cudaupload ! c."
    );
    let pipeline = gst_util::launch(&description).map_err(|e| e.to_string())?;
    let bus = pipeline.bus().ok_or("no bus")?;
    let result = if pipeline.set_state(gst::State::Playing).is_err() {
        Err(first_error(&bus))
    } else {
        match bus.timed_pop_filtered(
            gst::ClockTime::from_seconds(15),
            &[gst::MessageType::Eos, gst::MessageType::Error],
        ) {
            Some(msg) => match msg.view() {
                gst::MessageView::Error(e) => Err(format!("{} ({:?})", e.error(), e.debug())),
                _ => Ok(()),
            },
            None => Err("timeout".into()),
        }
    };
    let _ = pipeline.set_state(gst::State::Null);
    result
}

fn first_error(bus: &gst::Bus) -> String {
    match bus
        .pop_filtered(&[gst::MessageType::Error])
        .as_ref()
        .map(|m| m.view())
    {
        Some(gst::MessageView::Error(e)) => format!("{} ({:?})", e.error(), e.debug()),
        _ => "pipeline failed to start".into(),
    }
}

/// Picks the backend. `auto` falls back to CPU and says why; `nvidia` fails instead.
pub fn select(wanted: Backend) -> anyhow::Result<(VideoBackend, Option<String>)> {
    if wanted == Backend::Cpu {
        return Ok((VideoBackend::Cpu, None));
    }
    let encoder = ["nvcudah264enc", "nvh264enc"]
        .into_iter()
        .find(|f| exists(f));
    let problem = match encoder {
        None => "no NVENC H.264 encoder element".to_string(),
        Some(encoder) => match probe_nvidia(encoder) {
            Ok(()) => return Ok((VideoBackend::Nvidia { encoder }, None)),
            Err(e) => e,
        },
    };
    if wanted == Backend::Nvidia {
        anyhow::bail!("VIDEO_BACKEND=nvidia but the GPU pipeline does not work: {problem}");
    }
    tracing::warn!(reason = %problem, "no usable GPU pipeline, falling back to CPU");
    Ok((VideoBackend::Cpu, Some(problem)))
}
