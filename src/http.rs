//! Status page and JSON API.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use anyhow::Context;
use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::{info, warn};

use crate::clients::{self, Clients};
use crate::config::{StreamConfig, valid_stream_name};
use crate::discovery::{Discovery, RTSP_PORT};
use crate::hub::{self, Hub};
use crate::store;

const INDEX: &str = include_str!("../assets/index.html");
const LOGO: &str = include_str!("../assets/logo.svg");

#[derive(Clone)]
pub struct App {
    pub hub: Arc<Hub>,
    pub clients: Arc<Clients>,
    pub discovery: Arc<Discovery>,
    pub rtsp_port: u16,
    pub data_dir: Option<PathBuf>,
    /// One adopt or remove at a time, so the saved file matches the hub.
    pub change: Arc<tokio::sync::Mutex<()>>,
}

pub async fn serve(listen: String, app: App) -> anyhow::Result<()> {
    let router = Router::new()
        .route("/", get(|| async { Html(INDEX) }))
        .route(
            "/logo.svg",
            get(|| async { ([(header::CONTENT_TYPE, "image/svg+xml")], LOGO) }),
        )
        .route("/healthz", get(|| async { "ok" }))
        .route("/api/streams", get(streams))
        .route("/api/adopt", post(adopt))
        .route("/api/streams/{name}", delete(remove))
        .route("/api/clients", post(add_client))
        .route("/api/clients/{id}", delete(remove_client))
        .with_state(app);
    let listener = tokio::net::TcpListener::bind(&listen)
        .await
        .with_context(|| format!("HTTP: cannot listen on {listen}"))?;
    info!("HTTP listening on {listen}");
    axum::serve(listener, router).await?;
    Ok(())
}

fn error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "error": message.into() }))).into_response()
}

/// Everything the status page shows. Counters are totals; the page works out
/// rates from two polls and `uptime_ms`.
async fn streams(State(app): State<App>) -> impl IntoResponse {
    let all = app.hub.streams();
    let list: Vec<Value> = all
        .iter()
        .map(|s| {
            let snap = s.snapshot();
            let clients: Vec<Value> = s
                .client_list()
                .iter()
                .map(|c| {
                    json!({
                        "id": c.id,
                        "ip": c.peer.ip().to_string(),
                        "port": c.peer.port(),
                        "user_agent": c.user_agent,
                        "connected_secs": c.connected.elapsed().as_secs(),
                        "playing": c.playing.load(Ordering::Relaxed),
                        "bytes": c.bytes.load(Ordering::Relaxed),
                        "frames": c.frames.load(Ordering::Relaxed),
                        "dropped": c.dropped.load(Ordering::Relaxed),
                    })
                })
                .collect();
            json!({
                "name": s.name,
                "source": s.source_display,
                "source_host": s.source_host,
                "adopted": s.adopted,
                "on_demand": s.cfg.on_demand,
                "state": snap.state.as_str(),
                "live_secs": snap.live_secs,
                "last_error": snap.last_error,
                "clients": snap.clients,
                "client_list": clients,
                "tracks": snap.tracks,
                "frames": s.frames.load(Ordering::Relaxed),
                "video_frames": s.video_frames.load(Ordering::Relaxed),
                "bytes": s.bytes.load(Ordering::Relaxed),
                "connects": s.connects.load(Ordering::Relaxed),
                "dropped": s.dropped.load(Ordering::Relaxed),
            })
        })
        .collect();
    let cameras: Vec<Value> = app
        .discovery
        .list()
        .iter()
        .map(|c| {
            let ip = c.ip.to_string();
            let used_by: Vec<&str> = all
                .iter()
                .filter(|s| s.source_host == ip || s.source_host == c.host)
                .map(|s| s.name.as_str())
                .collect();
            json!({
                "instance": c.instance,
                "host": c.host,
                "ip": ip,
                "web_port": c.web_port,
                "product": c.txt.get("product"),
                "version": c.txt.get("version"),
                "streamer": c.txt.get("streamer"),
                "mac": c.txt.get("mac"),
                "rtsp": match c.rtsp { Some(true) => "ok", Some(false) => "closed", None => "checking" },
                "streams": used_by,
            })
        })
        .collect();
    Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "uptime_ms": app.hub.started.elapsed().as_millis() as u64,
        "rtsp_port": app.rtsp_port,
        "discovery": { "enabled": app.discovery.enabled, "error": app.discovery.error() },
        "adopt_enabled": app.data_dir.is_some(),
        "streams": list,
        "cameras": cameras,
        "outputs": clients::outputs_json(),
        "clients_enabled": app.clients.enabled(),
        "clients": app.clients.list(),
    }))
}

#[derive(Deserialize)]
struct AdoptRequest {
    /// The discovered camera's instance name.
    instance: String,
    #[serde(default)]
    username: String,
    #[serde(default)]
    password: String,
    streams: Vec<AdoptStream>,
}

#[derive(Deserialize)]
struct AdoptStream {
    /// The name clients will play.
    name: String,
    /// The camera's RTSP path, e.g. `/ch0`.
    path: String,
}

/// Adopts a discovered camera: checks each requested stream with the given
/// login, and only if all of them answer, adds and saves them.
async fn adopt(State(app): State<App>, Json(req): Json<AdoptRequest>) -> Response {
    let Some(dir) = app.data_dir.clone() else {
        return error(StatusCode::CONFLICT, "adopting is off: set data_dir in the config file");
    };
    let Some(camera) = app.discovery.get(&req.instance) else {
        return error(StatusCode::NOT_FOUND, "that camera is not on the network right now");
    };
    if req.streams.is_empty() {
        return error(StatusCode::BAD_REQUEST, "choose at least one stream");
    }
    let _guard = app.change.lock().await;

    let mut wanted: Vec<(String, StreamConfig)> = Vec::new();
    for s in &req.streams {
        if !valid_stream_name(&s.name) {
            return error(
                StatusCode::BAD_REQUEST,
                format!("stream name {:?}: use letters, digits, '-', '_' and '.' only", s.name),
            );
        }
        if app.hub.contains(&s.name) || wanted.iter().any(|(n, _)| n == &s.name) {
            return error(StatusCode::CONFLICT, format!("a stream named {} already exists", s.name));
        }
        if !s.path.starts_with('/') || s.path.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return error(StatusCode::BAD_REQUEST, format!("path {:?} must start with /", s.path));
        }
        let built = url::Url::parse(&format!("rtsp://{}:{}{}", camera.ip, RTSP_PORT, s.path))
            .ok()
            .and_then(|mut u| {
                if !req.username.is_empty() {
                    u.set_username(&req.username).ok()?;
                    u.set_password(Some(&req.password)).ok()?;
                }
                Some(u)
            });
        let Some(url) = built else {
            return error(StatusCode::BAD_REQUEST, format!("cannot build a URL for {}", s.path));
        };
        wanted.push((s.name.clone(), StreamConfig::with_source(url.into())));
    }

    // Check every stream before adding any, so a wrong password adds nothing.
    let checks = futures::future::join_all(wanted.iter().map(|(_, cfg)| hub::probe(cfg))).await;
    let failures: BTreeMap<&str, &String> = wanted
        .iter()
        .zip(&checks)
        .filter_map(|((name, _), r)| r.as_ref().err().map(|e| (name.as_str(), e)))
        .collect();
    if !failures.is_empty() {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({
                "error": "the camera did not accept every stream; nothing was added",
                "streams": failures,
            })),
        )
            .into_response();
    }

    let mut added = Vec::new();
    for ((name, cfg), tracks) in wanted.iter().zip(checks) {
        if let Err(e) = app.hub.add(name, cfg) {
            return error(StatusCode::CONFLICT, e);
        }
        added.push(json!({ "name": name, "tracks": tracks.unwrap_or_default() }));
    }
    if let Err(e) = store::save(&dir, &app.hub.adopted()) {
        warn!("adopted streams are running but could not be saved: {e:#}");
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("added, but not saved (they will be gone after a restart): {e:#}"),
        );
    }
    info!(camera = %camera.instance, "camera adopted");
    Json(json!({ "added": added })).into_response()
}

/// Removes an adopted stream. Streams from the config file are not touched.
async fn remove(State(app): State<App>, Path(name): Path<String>) -> Response {
    let Some(dir) = app.data_dir.clone() else {
        return error(StatusCode::CONFLICT, "adopting is off: set data_dir in the config file");
    };
    let _guard = app.change.lock().await;
    let users = app.clients.on_stream(&name);
    if !users.is_empty() {
        return error(
            StatusCode::CONFLICT,
            format!("remove the clients added for it first: {}", users.join(", ")),
        );
    }
    if let Err(e) = app.hub.remove(&name) {
        return error(StatusCode::CONFLICT, e);
    }
    if let Err(e) = store::save(&dir, &app.hub.adopted()) {
        return error(StatusCode::INTERNAL_SERVER_ERROR, format!("removed, but not saved: {e:#}"));
    }
    Json(json!({ "removed": name })).into_response()
}

#[derive(Deserialize)]
struct AddClientRequest {
    name: String,
    stream: String,
    output: String,
    #[serde(default)]
    address: Option<String>,
}

/// Adds a client: a stream plus the output it is served through.
async fn add_client(State(app): State<App>, Json(req): Json<AddClientRequest>) -> Response {
    let _guard = app.change.lock().await;
    if !app.hub.contains(&req.stream) {
        return error(StatusCode::NOT_FOUND, format!("no stream named {}", req.stream));
    }
    let address = req.address.map(|a| a.trim().to_string()).filter(|a| !a.is_empty());
    match app.clients.add(&req.name, &req.stream, &req.output, address) {
        Ok(c) => Json(json!({ "added": c })).into_response(),
        Err(e) => error(StatusCode::CONFLICT, e),
    }
}

async fn remove_client(State(app): State<App>, Path(id): Path<String>) -> Response {
    let _guard = app.change.lock().await;
    match app.clients.remove(&id) {
        Ok(c) => Json(json!({ "removed": c.id })).into_response(),
        Err(e) => error(StatusCode::CONFLICT, e),
    }
}
