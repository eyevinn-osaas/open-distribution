//! Two HTTP servers: the control API (public, token protected) and the renderer's own server on
//! loopback, which only serves the host page, templates and the graphics state.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::config::Config;
use crate::graphics;
use crate::input::InputStats;
use crate::monitor;
use crate::program::Program;

pub struct App {
    pub cfg: Arc<Config>,
    pub program: Arc<Program>,
    pub input: Arc<InputStats>,
    pub graphics: graphics::Control,
    pub graphics_stats: Arc<graphics::Stats>,
    pub backend: &'static str,
    pub backend_problem: Option<String>,
    /// Set by the watchdog when the program pipeline produces output.
    pub ready: std::sync::atomic::AtomicBool,
    pub sampler: tokio::sync::Mutex<monitor::Sampler>,
    pub started: std::time::Instant,
}

type Shared = State<Arc<App>>;

fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn authorize(app: &App, headers: &HeaderMap) -> Result<(), Response> {
    let Some(token) = &app.cfg.control_token else {
        return Err((
            StatusCode::FORBIDDEN,
            "set CONTROL_API_TOKEN to use the control API",
        )
            .into_response());
    };
    let text = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    // A platform sign-in in front of the service may need `Authorization` for itself.
    let given = text("x-control-token")
        .or_else(|| text(header::AUTHORIZATION.as_str()).and_then(|v| v.strip_prefix("Bearer ")));
    match given {
        Some(given) if same(given.as_bytes(), token.as_bytes()) => Ok(()),
        _ => Err(StatusCode::UNAUTHORIZED.into_response()),
    }
}

#[derive(Deserialize)]
struct Load {
    /// Name of a bundled template, or a manifest URL from an allowed origin.
    template: String,
    #[serde(default)]
    data: Value,
}

async fn load(State(app): Shared, headers: HeaderMap, Json(body): Json<Load>) -> Response {
    if let Err(r) = authorize(&app, &headers) {
        return r;
    }
    match graphics::resolve_manifest(&app.cfg, &body.template) {
        Ok(manifest) => {
            let data = if body.data.is_null() {
                json!({})
            } else {
                body.data
            };
            app.graphics.load(manifest, data);
            Json(app.graphics.state()).into_response()
        }
        Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    }
}

#[derive(Deserialize)]
struct Update {
    data: Value,
}

async fn update(State(app): Shared, headers: HeaderMap, Json(body): Json<Update>) -> Response {
    if let Err(r) = authorize(&app, &headers) {
        return r;
    }
    app.graphics.update(body.data);
    Json(app.graphics.state()).into_response()
}

async fn action(State(app): Shared, headers: HeaderMap, Path(action): Path<String>) -> Response {
    if let Err(r) = authorize(&app, &headers) {
        return r;
    }
    match action.as_str() {
        "play" => app.graphics.set_playing(true),
        "stop" => app.graphics.set_playing(false),
        "clear" => app.graphics.clear(),
        _ => return StatusCode::NOT_FOUND.into_response(),
    }
    Json(app.graphics.state()).into_response()
}

async fn status(State(app): Shared, headers: HeaderMap) -> Response {
    if let Err(r) = authorize(&app, &headers) {
        return r;
    }
    Json(status_json(&app)).into_response()
}

fn status_json(app: &App) -> Value {
    json!({
        "backend": app.backend,
        "backendProblem": app.backend_problem,
        "input": {
            "videoFrames": app.input.video_frames.load(Ordering::Relaxed),
            "audioBuffers": app.input.audio_buffers.load(Ordering::Relaxed),
            "restarts": app.input.restarts.load(Ordering::Relaxed),
        },
        "graphics": {
            "rendererRunning": app.graphics_stats.running.load(Ordering::Relaxed),
            "frames": app.graphics_stats.frames.load(Ordering::Relaxed),
            "restarts": app.graphics_stats.restarts.load(Ordering::Relaxed),
            "state": app.graphics.state(),
        },
        "outputs": app.program.outputs.iter().map(|o| o.status()).collect::<Vec<_>>(),
    })
}

/// The address a sender or receiver connects to, and whether it was derived from the configured one.
fn address(url: &str) -> Value {
    match monitor::splice_peer(url) {
        Some(peer) => json!({ "url": peer, "derived": true }),
        None => json!({ "url": url, "derived": false }),
    }
}

/// Everything the monitor page shows. The addresses carry passphrases: token only.
async fn monitor_data(State(app): Shared, headers: HeaderMap) -> Response {
    if let Err(r) = authorize(&app, &headers) {
        return r;
    }
    let resources = app
        .sampler
        .lock()
        .await
        .sample(app.backend == "nvidia")
        .await;
    let age = app.input.last_video.lock().unwrap().map(|t| t.elapsed());
    let mut data = status_json(&app);
    data["version"] = json!(env!("CARGO_PKG_VERSION"));
    data["uptimeSeconds"] = json!(app.started.elapsed().as_secs());
    data["ready"] = json!(app.ready.load(Ordering::Relaxed));
    data["format"] = json!(format!(
        "{}x{}@{}",
        app.cfg.size.width, app.cfg.size.height, app.cfg.fps
    ));
    data["input"]["frameAgeMs"] = json!(age.map(|a| a.as_millis() as u64));
    data["input"]["address"] = address(&app.cfg.input_url);
    for (i, out) in app.cfg.outputs.iter().enumerate() {
        let entry = &mut data["outputs"][i];
        entry["size"] = json!(format!("{}x{}", out.size.width, out.size.height));
        entry["bitrateKbps"] = json!(out.bitrate_kbps);
        entry["address"] = address(&out.url);
    }
    data["resources"] = resources;
    data["log"] = monitor::log();
    ([(header::CACHE_CONTROL, "no-store")], Json(data)).into_response()
}

async fn thumbnail(State(app): Shared, headers: HeaderMap, Path(name): Path<String>) -> Response {
    if let Err(r) = authorize(&app, &headers) {
        return r;
    }
    let thumbnailer = match name.as_str() {
        "input" => &app.program.input_thumbnail,
        "program" => &app.program.program_thumbnail,
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    match thumbnailer.as_ref().and_then(|t| t.latest()) {
        Some((picture, age)) => (
            [
                (header::CONTENT_TYPE.as_str(), "video/h264".to_string()),
                (header::CACHE_CONTROL.as_str(), "no-store".to_string()),
                ("x-frame-age-ms", age.as_millis().to_string()),
            ],
            picture,
        )
            .into_response(),
        None => StatusCode::NO_CONTENT.into_response(),
    }
}

/// The page holds no data: it asks for the token and fetches everything with it.
fn page(kind: &'static str, body: &'static str) -> Response {
    (
        [
            (header::CONTENT_TYPE, kind),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; \
                 connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
            ),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        body,
    )
        .into_response()
}

pub fn control_router(app: Arc<App>) -> Router {
    Router::new()
        .route("/health", get(|| async { "ok" }))
        .route(
            "/ready",
            get(|State(app): Shared| async move {
                if app.ready.load(Ordering::Relaxed) {
                    (StatusCode::OK, "ready")
                } else {
                    (StatusCode::SERVICE_UNAVAILABLE, "not ready")
                }
            }),
        )
        .route(
            "/version",
            get(|| async { Json(json!({ "version": env!("CARGO_PKG_VERSION") })) }),
        )
        .route(
            "/openapi.json",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "application/json")],
                    include_str!("openapi.json"),
                )
            }),
        )
        .route("/status", get(status))
        .route(
            "/monitor",
            get(|| async { page("text/html; charset=utf-8", include_str!("monitor.html")) }),
        )
        .route(
            "/monitor/app.js",
            get(|| async { page("text/javascript; charset=utf-8", include_str!("monitor.js")) }),
        )
        .route("/monitor/data", get(monitor_data))
        .route("/monitor/thumbnail/{name}", get(thumbnail))
        .route("/graphics/load", post(load))
        .route("/graphics/update", post(update))
        .route("/graphics/{action}", post(action))
        .with_state(app)
}

#[derive(Deserialize)]
struct Since {
    since: Option<u64>,
}

/// Long poll: answers when the graphics state is newer than `since`.
async fn state(
    State(control): State<graphics::Control>,
    Query(q): Query<Since>,
) -> Json<graphics::State> {
    let mut rx = control.subscribe();
    if let Some(since) = q.since {
        let changed = rx.wait_for(|s| s.revision != since);
        let _ = tokio::time::timeout(Duration::from_secs(20), changed).await;
    }
    Json(control.state())
}

async fn file(State(web_dir): State<Arc<str>>, Path(path): Path<String>) -> Response {
    if path
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == "..")
        || path.contains('\\')
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    let kind = match path.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("json") => "application/json",
        Some("css") => "text/css",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("woff2") => "font/woff2",
        _ => "application/octet-stream",
    };
    match tokio::fs::read(std::path::Path::new(web_dir.as_ref()).join(path)).await {
        Ok(body) => ([(header::CONTENT_TYPE, kind)], body).into_response(),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

/// What the renderer page may load. Redirects are checked against this too.
fn content_security_policy(allowed_origins: &[String]) -> String {
    let origins: String = allowed_origins
        .iter()
        .filter(|o| !o.contains([';', ',', ' ']))
        .map(|o| format!(" {o}"))
        .collect();
    format!(
        "default-src 'none'; script-src 'self'{origins}; connect-src 'self'{origins}; \
         style-src 'self' 'unsafe-inline'{origins}; img-src 'self' data:{origins}; \
         media-src 'self'{origins}; font-src 'self' data:{origins}; frame-src 'none'; \
         object-src 'none'; base-uri 'none'; form-action 'none'"
    )
}

pub fn renderer_router(
    web_dir: &str,
    control: graphics::Control,
    allowed_origins: &[String],
) -> Router {
    let policy = HeaderValue::from_str(&content_security_policy(allowed_origins))
        .unwrap_or_else(|_| HeaderValue::from_static("default-src 'self'"));
    let files = Router::new()
        .route("/{*path}", get(file))
        .with_state(Arc::<str>::from(web_dir));
    Router::new()
        .route("/state", get(state))
        .with_state(control)
        .merge(files)
        .layer(axum::middleware::map_response(
            move |mut response: Response| {
                let policy = policy.clone();
                async move {
                    response
                        .headers_mut()
                        .insert(header::CONTENT_SECURITY_POLICY, policy);
                    response
                }
            },
        ))
}
