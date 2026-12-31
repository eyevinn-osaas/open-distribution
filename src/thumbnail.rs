//! Small stills for the monitor page. A frame is scaled and encoded as a single H.264 IDR picture by
//! the video backend, so on the GPU only compressed data ever reaches system memory. The browser
//! decodes it. Each thumbnailer has its own pipeline: a failure here never touches the program.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

use crate::backend::VideoBackend;
use crate::config::Size;
use crate::gst_util::{self, SharedContext};

const SIZE: Size = Size {
    width: 320,
    height: 180,
};
/// How often a still is made.
const INTERVAL: Duration = Duration::from_millis(1900);
/// Nothing is encoded unless somebody asked for a still this recently.
const WATCHED: Duration = Duration::from_secs(10);
/// The rate control sees the source frame rate, so this is high to leave each still enough bits.
const BITRATE_KBPS: u32 = 4000;

#[derive(Default)]
struct Times {
    encoded: Option<Instant>,
    requested: Option<Instant>,
}

#[derive(Default)]
struct Latest {
    data: Option<(Vec<u8>, Instant)>,
}

pub struct Thumbnailer {
    name: &'static str,
    pipeline: gst::Pipeline,
    source: gst_app::AppSrc,
    latest: Arc<Mutex<Latest>>,
    times: Mutex<Times>,
    failed: AtomicBool,
}

impl Thumbnailer {
    /// Stills are optional: without them the service runs as usual.
    pub fn optional(
        name: &'static str,
        backend: VideoBackend,
        context: &SharedContext,
    ) -> Option<Arc<Self>> {
        Self::new(name, backend, context)
            .map(Arc::new)
            .map_err(
                |e| tracing::warn!(thumbnail = name, error = %e, "thumbnails are not available"),
            )
            .ok()
    }

    fn new(name: &'static str, backend: VideoBackend, context: &SharedContext) -> Result<Self> {
        let pipeline = gst_util::launch(&format!(
            "appsrc name=in format=time is-live=true do-timestamp=true max-buffers=1 leaky-type=downstream \
             ! {scale} add-borders=true ! {caps},pixel-aspect-ratio=1/1 ! {encoder} \
             ! h264parse config-interval=-1 ! video/x-h264,stream-format=byte-stream,alignment=au \
             ! appsink name=out sync=false async=false max-buffers=1 drop=true",
            scale = backend.scale(),
            caps = backend.caps(backend.format(), SIZE, None),
            encoder = backend.encoder("enc"),
        ))?;
        context.attach(&pipeline);
        // A group of one picture: every still can be decoded on its own.
        backend.configure_encoder(&gst_util::by_name(&pipeline, "enc")?, BITRATE_KBPS, 1);

        let latest = Arc::new(Mutex::new(Latest::default()));
        let store = latest.clone();
        gst_util::by_name(&pipeline, "out")?
            .downcast::<gst_app::AppSink>()
            .map_err(|_| anyhow::anyhow!("not an appsink"))?
            .set_callbacks(
                gst_app::AppSinkCallbacks::builder()
                    .new_sample(move |sink| {
                        let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                        if let Some(map) = sample.buffer().and_then(|b| b.map_readable().ok()) {
                            store.lock().unwrap().data = Some((map.to_vec(), Instant::now()));
                        }
                        Ok(gst::FlowSuccess::Ok)
                    })
                    .build(),
            );
        let source = gst_util::by_name(&pipeline, "in")?
            .downcast::<gst_app::AppSrc>()
            .map_err(|_| anyhow::anyhow!("not an appsrc"))?;
        let failed = AtomicBool::new(pipeline.set_state(gst::State::Playing).is_err());
        if failed.load(Ordering::Relaxed) {
            tracing::warn!(thumbnail = name, "thumbnails are not available");
        }
        Ok(Self {
            name,
            pipeline,
            source,
            latest,
            times: Mutex::default(),
            failed,
        })
    }

    /// Called for every video frame. Cheap unless a still is due.
    pub fn offer(&self, buffer: &gst::Buffer, caps: Option<&gst::CapsRef>) {
        {
            let mut times = self.times.lock().unwrap();
            let now = Instant::now();
            let watched = times.requested.is_some_and(|t| now - t < WATCHED);
            if !watched || times.encoded.is_some_and(|t| now - t < INTERVAL) {
                return;
            }
            times.encoded = Some(now);
        }
        if self.failed.load(Ordering::Relaxed) {
            return;
        }
        if let Some(msg) = self
            .pipeline
            .bus()
            .and_then(|bus| bus.pop_filtered(&[gst::MessageType::Error]))
        {
            if let gst::MessageView::Error(e) = msg.view() {
                tracing::warn!(thumbnail = self.name, error = %e.error(), "thumbnails stopped");
            }
            self.failed.store(true, Ordering::Relaxed);
            let _ = self.pipeline.set_state(gst::State::Null);
            return;
        }
        let Some(caps) = caps else { return };
        if self.source.caps().as_ref().map(|c| c.as_ref()) != Some(caps) {
            self.source.set_caps(Some(&caps.to_owned()));
        }
        let mut copy = buffer.clone();
        {
            // Copies the buffer's metadata only; the picture stays where it is.
            let copy = copy.make_mut();
            copy.set_pts(gst::ClockTime::NONE);
            copy.set_dts(gst::ClockTime::NONE);
        }
        let _ = self.source.push_buffer(copy);
    }

    /// The latest still and its age. Asking keeps stills coming.
    pub fn latest(&self) -> Option<(Vec<u8>, Duration)> {
        self.times.lock().unwrap().requested = Some(Instant::now());
        let latest = self.latest.lock().unwrap();
        latest
            .data
            .as_ref()
            .map(|(d, at)| (d.clone(), at.elapsed()))
    }
}
