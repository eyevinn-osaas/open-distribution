mod api;
mod backend;
mod config;
mod graphics;
mod gst_util;
mod input;
mod monitor;
mod output;
mod program;
mod stats;
mod thumbnail;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use gstreamer as gst;
use gstreamer::prelude::*;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// The process exits if the program pipeline produces nothing for this long, so the platform
/// restarts it.
const WATCHDOG: Duration = Duration::from_secs(20);

fn main() -> Result<()> {
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
        .with(monitor::LogBuffer)
        .init();
    gst::init()?;

    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version") => {
            println!("{}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some("graphics-host") => {
            let arg = |i: usize| args.get(i).context("missing argument");
            graphics::run_host(
                arg(1)?,
                arg(2)?,
                arg(3)?,
                arg(4)?.parse()?,
                arg(5)?.parse()?,
                arg(6)?.parse()?,
            )
        }
        Some("gpu-check") => {
            backend::select(config::Backend::Nvidia)?;
            println!("GPU pipeline works");
            Ok(())
        }
        None => tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?
            .block_on(run()),
        Some(other) => anyhow::bail!("unknown argument {other}"),
    }
}

/// The renderer runs untrusted templates as the same user. Keep it out of this process's memory and
/// environment (/proc/<pid>/environ holds the secrets).
fn deny_inspection() {
    #[cfg(target_os = "linux")]
    // SAFETY: PR_SET_DUMPABLE only takes integer arguments.
    if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0) } != 0 {
        tracing::warn!("cannot make the process non-dumpable");
    }
}

async fn run() -> Result<()> {
    deny_inspection();
    let cfg = Arc::new(config::Config::from_env()?);
    let (backend, backend_problem) = backend::select(cfg.backend)?;
    tracing::info!(
        backend = backend.name(),
        outputs = cfg.outputs.len(),
        "starting"
    );

    let context = gst_util::SharedContext::default();
    let program = Arc::new(program::Program::new(&cfg, backend, &context)?);
    program.start()?;
    let input = input::spawn(cfg.clone(), backend, context, program.clone())?;

    let control = graphics::Control::new();
    if let Some(template) = &cfg.initial_template {
        match graphics::resolve_manifest(&cfg, template) {
            Ok(manifest) => control.load(manifest, cfg.initial_data.clone()),
            Err(e) => tracing::warn!(error = %e, "GRAPHICS_TEMPLATE ignored"),
        }
    }
    let renderer = tokio::net::TcpListener::bind(("127.0.0.1", cfg.renderer_port))
        .await
        .context("renderer port")?;
    let renderer_app =
        api::renderer_router(&cfg.web_dir, control.clone(), &cfg.allowed_template_origins);
    tokio::spawn(async move {
        if let Err(e) = axum::serve(renderer, renderer_app).await {
            tracing::error!(error = %e, "renderer server stopped");
        }
    });
    let graphics_stats = graphics::spawn(cfg.clone(), program.clone());

    let app = Arc::new(api::App {
        cfg: cfg.clone(),
        program: program.clone(),
        input,
        graphics: control,
        graphics_stats,
        backend: backend.name(),
        backend_problem,
        ready: AtomicBool::new(false),
        sampler: Default::default(),
        started: Instant::now(),
    });
    tokio::spawn(watchdog(app.clone()));
    if cfg.stats_interval_seconds > 0 {
        let interval = Duration::from_secs(cfg.stats_interval_seconds.into());
        tokio::spawn(stats::run(app.clone(), interval));
    }

    let listener = tokio::net::TcpListener::bind(("0.0.0.0", cfg.http_port))
        .await
        .context("HTTP port")?;
    axum::serve(listener, api::control_router(app))
        .with_graceful_shutdown(shutdown())
        .await?;
    let _ = program.pipeline.set_state(gst::State::Null);
    // Input and output threads still own running pipelines; leave without unwinding them.
    std::process::exit(0)
}

async fn watchdog(app: Arc<api::App>) {
    let bus = app.program.pipeline.bus();
    let mut last = (0, Instant::now());
    loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        if let Some(bus) = &bus {
            while let Some(msg) =
                bus.pop_filtered(&[gst::MessageType::Error, gst::MessageType::Warning])
            {
                match msg.view() {
                    gst::MessageView::Error(e) => {
                        tracing::error!(error = %e.error(), debug = ?e.debug(), "program pipeline failed, exiting");
                        std::process::exit(1);
                    }
                    gst::MessageView::Warning(w) => {
                        tracing::warn!(warning = %w.error(), "program pipeline")
                    }
                    _ => {}
                }
            }
        }
        let count = app.program.muxed_buffers.load(Ordering::Relaxed);
        if count != last.0 {
            last = (count, Instant::now());
            app.ready.store(true, Ordering::Relaxed);
        } else if last.1.elapsed() > Duration::from_secs(2) {
            app.ready.store(false, Ordering::Relaxed);
            if last.1.elapsed() > WATCHDOG {
                tracing::error!("no output for {} s, exiting", WATCHDOG.as_secs());
                std::process::exit(1);
            }
        }
    }
}

async fn shutdown() {
    use tokio::signal::unix::{signal, SignalKind};
    match signal(SignalKind::terminate()) {
        Ok(mut term) => {
            tokio::select! {
                _ = term.recv() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
        }
        Err(_) => {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
    tracing::info!("shutting down");
    // Long polls from the renderer must not delay the exit.
    tokio::spawn(async {
        tokio::time::sleep(Duration::from_secs(3)).await;
        std::process::exit(0);
    });
}
