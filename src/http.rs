//! Status page and JSON API.

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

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
use crate::discovery::{Camera, Discovery, RTSP_PORT};
use crate::hub::{self, Hub};
use crate::store::{self, Saved};

const INDEX: &str = include_str!("../assets/index.html");
const LOGO: &str = include_str!("../assets/logo.svg");

#[derive(Clone)]
pub struct App {
    pub hub: Arc<Hub>,
    pub clients: Arc<Clients>,
    pub discovery: Arc<Discovery>,
    pub rtsp_port: u16,
    pub data_dir: Option<PathBuf>,
    /// The streams the config file defines, to bring one back when the
    /// adopted stream that replaced it is removed.
    pub config_streams: Arc<BTreeMap<String, StreamConfig>>,
    /// What is saved in the data folder. Holding the lock also makes changes
    /// happen one at a time, so the file always matches the hub.
    pub saved: Arc<tokio::sync::Mutex<Saved>>,
}

/// How long sources are watched side by side to see whether they are the same.
const COMPARE_WINDOW: Duration = Duration::from_secs(6);
/// Frames two sources must share to count as the same camera.
const COMPARE_MIN_SHARED: usize = 5;
/// At most this many existing streams are compared against a new camera.
const COMPARE_MAX_STREAMS: usize = 16;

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
        .route("/api/adopt/check", post(adopt_check))
        .route("/api/link", post(link))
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
    let (links, replaced) = {
        let saved = app.saved.lock().await;
        (saved.links.clone(), saved.replaced.clone())
    };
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
                "replaced_config": replaced.contains(&s.name),
                "linked_camera": links.get(&s.name),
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
                "linked": all
                    .iter()
                    .filter(|s| links.get(&s.name) == Some(&c.instance) && !used_by.contains(&s.name.as_str()))
                    .map(|s| s.name.as_str())
                    .collect::<Vec<_>>(),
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
    /// The name clients will play. Ignored when `replace` is set.
    #[serde(default)]
    name: String,
    /// The camera's RTSP path, e.g. `/ch0`.
    path: String,
    /// Take over this existing stream's name: it then pulls from the camera.
    #[serde(default)]
    replace: Option<String>,
    /// Keep this existing stream too, and record that it shows this camera.
    #[serde(default)]
    same_as: Option<String>,
}

/// Looks the camera up and builds the source for each requested path.
fn sources(app: &App, req: &AdoptRequest) -> Result<(Camera, Vec<StreamConfig>), Box<Response>> {
    let Some(camera) = app.discovery.get(&req.instance) else {
        return Err(err_box(StatusCode::NOT_FOUND, "that camera is not on the network right now"));
    };
    if req.streams.is_empty() {
        return Err(err_box(StatusCode::BAD_REQUEST, "choose at least one stream"));
    }
    let mut out = Vec::new();
    for s in &req.streams {
        if !s.path.starts_with('/') || s.path.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(err_box(StatusCode::BAD_REQUEST, format!("path {:?} must start with /", s.path)));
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
            return Err(err_box(StatusCode::BAD_REQUEST, format!("cannot build a URL for {}", s.path)));
        };
        out.push(StreamConfig::with_source(url.into()));
    }
    Ok((camera, out))
}

fn err_box(status: StatusCode, message: impl Into<String>) -> Box<Response> {
    Box::new(error(status, message))
}

fn refused(failures: BTreeMap<&str, &String>) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({
            "error": "the camera did not accept every stream; nothing was added",
            "streams": failures,
        })),
    )
        .into_response()
}

/// Before adopting: checks the login, and watches the camera next to every
/// stream umfula already has, to find the ones that carry the same pictures
/// (the camera coming in through a restreamer). Adds nothing.
async fn adopt_check(State(app): State<App>, Json(req): Json<AdoptRequest>) -> Response {
    let (camera, cfgs) = match sources(&app, &req) {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let ip = camera.ip.to_string();
    let existing: Vec<_> = app
        .hub
        .streams()
        .into_iter()
        .filter(|s| s.source_host != ip && s.source_host != camera.host)
        .take(COMPARE_MAX_STREAMS)
        .collect();
    let (camera_marks, existing_marks) = tokio::join!(
        futures::future::join_all(cfgs.iter().map(|c| hub::sample_source(c, COMPARE_WINDOW))),
        futures::future::join_all(
            existing.iter().map(|s| app.hub.sample_stream(&s.name, COMPARE_WINDOW))
        ),
    );
    let failures: BTreeMap<&str, &String> = req
        .streams
        .iter()
        .zip(&camera_marks)
        .filter_map(|(s, r)| r.as_ref().err().map(|e| (s.path.as_str(), e)))
        .collect();
    if !failures.is_empty() {
        return refused(failures);
    }
    let mut matches = Vec::new();
    for (wanted, marks) in req.streams.iter().zip(&camera_marks) {
        let marks: &HashSet<u64> = marks.as_ref().expect("failures returned above");
        let best = existing
            .iter()
            .zip(&existing_marks)
            .map(|(s, m)| (s, m.intersection(marks).count()))
            .filter(|(_, shared)| *shared >= COMPARE_MIN_SHARED)
            .max_by_key(|(_, shared)| *shared);
        if let Some((s, shared)) = best {
            matches.push(json!({
                "path": wanted.path,
                "same_as": s.name,
                "source": s.source_display,
                "shared_frames": shared,
                "from_config": !s.adopted,
            }));
        }
    }
    Json(json!({
        "ok": true,
        "matches": matches,
        "compared": existing.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
    }))
    .into_response()
}

/// Adopts a discovered camera: checks each requested stream with the given
/// login, and only if all of them answer, adds and saves them.
async fn adopt(State(app): State<App>, Json(req): Json<AdoptRequest>) -> Response {
    let Some(dir) = app.data_dir.clone() else {
        return error(StatusCode::CONFLICT, "adopting is off: set data_dir in the config file");
    };
    let (camera, cfgs) = match sources(&app, &req) {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let mut saved = app.saved.lock().await;

    // The name each stream will have: its own, or the one it takes over.
    let mut names: Vec<String> = Vec::new();
    for s in &req.streams {
        let name = match &s.replace {
            Some(old) => {
                if !app.hub.contains(old) {
                    return error(StatusCode::CONFLICT, format!("there is no stream named {old} to replace"));
                }
                old.clone()
            }
            None => {
                if !valid_stream_name(&s.name) {
                    return error(
                        StatusCode::BAD_REQUEST,
                        format!("stream name {:?}: use letters, digits, '-', '_' and '.' only", s.name),
                    );
                }
                if app.hub.contains(&s.name) {
                    return error(StatusCode::CONFLICT, format!("a stream named {} already exists", s.name));
                }
                s.name.clone()
            }
        };
        if names.contains(&name) {
            return error(StatusCode::CONFLICT, format!("the name {name} is used twice"));
        }
        names.push(name);
    }

    // Check every stream before adding any, so a wrong password adds nothing.
    let checks = futures::future::join_all(cfgs.iter().map(hub::probe)).await;
    let failures: BTreeMap<&str, &String> = names
        .iter()
        .zip(&checks)
        .filter_map(|(name, r)| r.as_ref().err().map(|e| (name.as_str(), e)))
        .collect();
    if !failures.is_empty() {
        return refused(failures);
    }

    let mut added = Vec::new();
    for (((wanted, name), cfg), tracks) in req.streams.iter().zip(&names).zip(&cfgs).zip(checks) {
        if wanted.replace.is_some() {
            app.hub.set(name, cfg, true);
            if app.config_streams.contains_key(name) {
                saved.replaced.insert(name.clone());
            }
            saved.links.remove(name);
        } else if let Err(e) = app.hub.add(name, cfg) {
            return error(StatusCode::CONFLICT, e);
        }
        if let Some(other) = &wanted.same_as
            && app.hub.contains(other)
        {
            saved.links.insert(other.clone(), camera.instance.clone());
        }
        added.push(json!({
            "name": name,
            "replaced": wanted.replace.is_some(),
            "tracks": tracks.unwrap_or_default(),
        }));
    }
    saved.streams = app.hub.adopted();
    if let Err(e) = store::save(&dir, &saved) {
        warn!("adopted streams are running but could not be saved: {e:#}");
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("added, but not saved (they will be gone after a restart): {e:#}"),
        );
    }
    info!(camera = %camera.instance, "camera adopted");
    Json(json!({ "added": added })).into_response()
}

/// Removes an adopted stream. If it had replaced a stream from the config
/// file, that one comes back. Other config-file streams are not touched.
async fn remove(State(app): State<App>, Path(name): Path<String>) -> Response {
    let Some(dir) = app.data_dir.clone() else {
        return error(StatusCode::CONFLICT, "adopting is off: set data_dir in the config file");
    };
    let mut saved = app.saved.lock().await;
    let users = app.clients.on_stream(&name);
    if !users.is_empty() {
        return error(
            StatusCode::CONFLICT,
            format!("remove the clients added for it first: {}", users.join(", ")),
        );
    }
    let restored = match app.config_streams.get(&name) {
        Some(original) if saved.replaced.contains(&name) => {
            app.hub.set(&name, original, false);
            saved.replaced.remove(&name);
            true
        }
        _ => {
            if let Err(e) = app.hub.remove(&name) {
                return error(StatusCode::CONFLICT, e);
            }
            false
        }
    };
    saved.links.remove(&name);
    saved.streams = app.hub.adopted();
    if let Err(e) = store::save(&dir, &saved) {
        return error(StatusCode::INTERNAL_SERVER_ERROR, format!("removed, but not saved: {e:#}"));
    }
    Json(json!({ "removed": name, "config_stream_restored": restored })).into_response()
}

#[derive(Deserialize)]
struct LinkRequest {
    stream: String,
    /// The camera this stream shows, or null to forget the link.
    instance: Option<String>,
}

/// Records by hand that a stream shows a discovered camera through another
/// route, for restreams the comparison cannot recognise (re-encoded video).
async fn link(State(app): State<App>, Json(req): Json<LinkRequest>) -> Response {
    let Some(dir) = app.data_dir.clone() else {
        return error(StatusCode::CONFLICT, "linking is off: set data_dir in the config file");
    };
    if !app.hub.contains(&req.stream) {
        return error(StatusCode::NOT_FOUND, format!("no stream named {}", req.stream));
    }
    let mut saved = app.saved.lock().await;
    match &req.instance {
        Some(instance) => {
            if app.discovery.get(instance).is_none() {
                return error(StatusCode::NOT_FOUND, "that camera is not on the network right now");
            }
            saved.links.insert(req.stream.clone(), instance.clone());
        }
        None => {
            saved.links.remove(&req.stream);
        }
    }
    saved.streams = app.hub.adopted();
    if let Err(e) = store::save(&dir, &saved) {
        return error(StatusCode::INTERNAL_SERVER_ERROR, format!("not saved: {e:#}"));
    }
    Json(json!({ "stream": req.stream, "linked_camera": req.instance })).into_response()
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
    let _guard = app.saved.lock().await;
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
    let _guard = app.saved.lock().await;
    match app.clients.remove(&id) {
        Ok(c) => Json(json!({ "removed": c.id })).into_response(),
        Err(e) => error(StatusCode::CONFLICT, e),
    }
}
