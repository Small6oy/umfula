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
use crate::onvif;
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
    /// WebRTC and ONVIF routes (need data_dir, like every added client).
    pub outputs: Option<Arc<crate::outputs::Outputs>>,
    /// Motion for HomeKit (camera detections or Frigate).
    pub motion: Arc<crate::motion::Motion>,
}

/// How long sources are watched side by side to see whether they are the same.
const COMPARE_WINDOW: Duration = Duration::from_secs(6);
/// Frames two sources must share to count as the same camera.
const COMPARE_MIN_SHARED: usize = 5;
/// At most this many existing streams are compared against a new camera.
const COMPARE_MAX_STREAMS: usize = 16;

pub async fn serve(listen: String, app: App) -> anyhow::Result<()> {
    let extra = app.outputs.clone().map(crate::outputs::router).unwrap_or_default();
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
        .route("/api/cameras/{instance}", delete(unadopt))
        .route("/api/onvif/streams", post(onvif_streams))
        .route("/api/link", post(link))
        .route("/api/streams/{name}", delete(remove).patch(edit_stream))
        .route("/api/sources", post(add_source))
        .route("/api/labels", post(set_label))
        .route("/api/client-format", post(set_client_format))
        .route("/api/client-group", post(set_client_group))
        .route("/api/client-groups/rename", post(rename_client_group))
        .route("/api/motion", post(set_motion))

        .route("/api/clients", post(add_client))
        .route("/api/clients/{id}/qr.svg", get(client_qr))
        .route("/api/clients/{id}", delete(remove_client).patch(edit_client))
        .with_state(app)
        .merge(extra);
    let listener = tokio::net::TcpListener::bind(&listen)
        .await
        .with_context(|| format!("HTTP: cannot listen on {listen}"))?;
    info!("HTTP listening on {listen}");
    axum::serve(listener, router.into_make_service_with_connect_info::<std::net::SocketAddr>()).await?;
    Ok(())
}

/// The discovered camera a stream comes straight from, if any: recorded when
/// it was adopted, or recognised by its address.
fn camera_of(
    s: &hub::StreamState,
    origins: &BTreeMap<String, String>,
    found: &[Camera],
) -> Option<String> {
    origins.get(&s.name).cloned().or_else(|| {
        found
            .iter()
            .find(|c| c.ip.to_string() == s.source_host || c.host == s.source_host)
            .map(|c| c.instance.clone())
    })
}

/// The device a stream shows: the camera it comes from (adopted or found by
/// address), the camera it is linked to, or else its source's host.
fn device_of(
    s: &hub::StreamState,
    origins: &BTreeMap<String, String>,
    links: &BTreeMap<String, String>,
    found: &[Camera],
) -> String {
    camera_of(s, origins, found)
        .or_else(|| links.get(&s.name).cloned())
        .map_or_else(|| format!("host:{}", s.source_host), |c| format!("camera:{c}"))
}

fn error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "error": message.into() }))).into_response()
}

/// Everything the status page shows. Counters are totals; the page works out
/// rates from two polls and `uptime_ms`.
async fn streams(State(app): State<App>) -> impl IntoResponse {
    let all = app.hub.streams();
    let (links, replaced, origins, labels, client_labels, client_formats, client_stream_formats, client_groups) = {
        let saved = app.saved.lock().await;
        (saved.links.clone(), saved.replaced.clone(), saved.origins.clone(), saved.labels.clone(), saved.client_labels.clone(), saved.client_formats.clone(), saved.client_stream_formats.clone(), saved.client_groups.clone())
    };
    let found = app.discovery.list();
    let can_edit = app.data_dir.is_some();
    let list: Vec<Value> = all
        .iter()
        .map(|s| {
            let snap = s.snapshot();
            let client_json = |c: &crate::hub::ClientStats, conv: Option<&Value>| {
                let mut v = json!({
                    "id": c.id,
                    "ip": c.peer.ip().to_string(),
                    "port": c.peer.port(),
                    "user_agent": c.user_agent,
                    "client": c.tag.get(),
                    "connected_secs": c.connected.elapsed().as_secs(),
                    "playing": c.playing.load(Ordering::Relaxed),
                    "bytes": c.bytes.load(Ordering::Relaxed),
                    "frames": c.frames.load(Ordering::Relaxed),
                    "dropped": c.dropped.load(Ordering::Relaxed),
                    "key_requests": c.key_requests.load(Ordering::Relaxed),
                });
                if let Some(conv) = conv {
                    v["converted"] = conv.clone();
                }
                v
            };
            // A conversion's own subscription is not a client; its clients are,
            // and they show on this stream with what they get.
            let mut clients: Vec<Value> = s
                .client_list()
                .iter()
                .filter(|c| !(c.peer.port() == 0 && c.user_agent.starts_with(crate::converter::SUBSCRIBER)))
                .map(|c| client_json(c, None))
                .collect();
            let mut conversions: Vec<Value> = Vec::new();
            for d in app.hub.derived_of(&s.name) {
                let Some(derive) = &d.derive else { continue };
                let dsnap = d.snapshot();
                let plan = d.plan.lock().unwrap().clone();
                let conv = json!({
                    "stream": d.name,
                    "spec": derive.want.spec(),
                    "wants": derive.want.describe(),
                    "converts": plan.as_ref().and_then(|p| p["converts"].as_bool()).unwrap_or(false),
                    "plan": plan,
                    "state": dsnap.state.as_str(),
                    "last_error": dsnap.last_error,
                });
                for c in d.client_list() {
                    clients.push(client_json(&c, Some(&conv)));
                }
                let mut entry = conv.clone();
                entry["clients"] = json!(dsnap.clients);
                entry["tracks"] = json!(dsnap.tracks);
                entry["video_kbps"] = json!(d.video_kbps.load(Ordering::Relaxed));
                entry["frames"] = json!(d.frames.load(Ordering::Relaxed));
                entry["bytes"] = json!(d.bytes.load(Ordering::Relaxed));
                entry["dropped"] = json!(d.dropped.load(Ordering::Relaxed));
                conversions.push(entry);
            }
            json!({
                "name": s.name,
                "source": s.source_display,
                "source_host": s.source_host,
                "adopted": s.adopted,
                "replaced_config": replaced.values().any(|page| page == &s.name),
                // What kind of source this is decides what the page lets you change.
                "kind": if camera_of(s, &origins, &found).is_some() { "camera" } else { "rtsp" },
                "camera": camera_of(s, &origins, &found),
                "username": url::Url::parse(&s.cfg.source).ok().map(|u| u.username().to_string()).filter(|u| !u.is_empty()),
                "editable": {
                    "name": can_edit,
                    "login": can_edit,
                    "on_demand": can_edit,
                    // A camera's address and path come from discovery.
                    "url": can_edit && camera_of(s, &origins, &found).is_none(),
                },
                "linked_camera": links.get(&s.name),
                "device": device_of(s, &origins, &links, &found),
                "on_demand": s.cfg.on_demand,
                "state": snap.state.as_str(),
                "live_secs": snap.live_secs,
                "last_error": snap.last_error,
                "clients": snap.clients,
                "client_list": clients,
                "tracks": snap.tracks,
                "conversions": conversions,
                "motion": app.motion.status(&s.name),
                "video_kbps": s.video_kbps.load(Ordering::Relaxed),
                "height": s.height.load(Ordering::Relaxed),
                "frames": s.frames.load(Ordering::Relaxed),
                "video_frames": s.video_frames.load(Ordering::Relaxed),
                "bytes": s.bytes.load(Ordering::Relaxed),
                "connects": s.connects.load(Ordering::Relaxed),
                "key_frames": s.key_frames.load(Ordering::Relaxed),
                "key_asks": s.key_asks.load(Ordering::Relaxed),
                "dropped": s.dropped.load(Ordering::Relaxed),
            })
        })
        .collect();
    let cameras: Vec<Value> = found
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
                "product": c.txt.get("product").cloned().or_else(|| c.onvif.as_ref().map(|o| o.hardware.clone()).filter(|h| !h.is_empty())),
                "version": c.txt.get("version"),
                "streamer": c.txt.get("streamer"),
                "mac": c.txt.get("mac"),
                "thingino": c.mdns,
                "onvif": c.onvif.as_ref().map(|o| json!({ "endpoint": o.endpoint, "xaddr": o.xaddr, "name": o.name, "hardware": o.hardware })),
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
        "discovery": {
            "enabled": app.discovery.enabled,
            "running": app.discovery.running(),
            "error": app.discovery.error(),
            "onvif": app.discovery.onvif_enabled,
            "onvif_error": app.discovery.onvif_error(),
        },
        "adopt_enabled": app.data_dir.is_some(),
        "labels": labels,
        "client_labels": client_labels,
        "client_formats": client_formats,
        "client_stream_formats": client_stream_formats,
        "client_groups": client_groups,
        "converter": crate::converter::available(),
        "motion_sources": app.motion.configured(),
        "streams": list,
        "cameras": cameras,
        "outputs": app.clients.outputs_json(),
        "clients_enabled": app.clients.enabled(),
        "clients": app.clients.list_json(),
        "snapshots": app.outputs.as_ref().is_some_and(|o| o.snapshots.available()),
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
    /// The camera's RTSP path, e.g. `/ch0`. May carry a query.
    path: String,
    /// The camera's RTSP port; 554 when not given.
    #[serde(default)]
    port: Option<u16>,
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
        let port = s.port.unwrap_or(RTSP_PORT);
        if port == 0 {
            return Err(err_box(StatusCode::BAD_REQUEST, "port 0 is not a port"));
        }
        let host = match camera.ip {
            std::net::IpAddr::V6(ip) => format!("[{ip}]"),
            ip => ip.to_string(),
        };
        let built = url::Url::parse(&format!("rtsp://{host}:{port}{}", s.path))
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

#[derive(Deserialize)]
struct OnvifRequest {
    instance: String,
    #[serde(default)]
    username: String,
    #[serde(default)]
    password: String,
}

/// Logs in to a camera's ONVIF service and lists the streams it offers, so the
/// page can offer them for adopting. Adds nothing and saves no login.
async fn onvif_streams(State(app): State<App>, Json(req): Json<OnvifRequest>) -> Response {
    let Some(camera) = app.discovery.get(&req.instance) else {
        return error(StatusCode::NOT_FOUND, "that camera is not on the network right now");
    };
    let Some(seen) = &camera.onvif else {
        return error(StatusCode::CONFLICT, "that camera did not answer ONVIF discovery");
    };
    match onvif::streams(&seen.xaddr, &req.username, &req.password).await {
        Ok((info, profiles)) => {
            let streams: Vec<Value> = profiles
                .iter()
                .map(|p| {
                    let uri = p.uri.as_deref().and_then(|u| url::Url::parse(u).ok());
                    // Only the path and port are used: adopting always connects
                    // to the address the camera was found at.
                    let path = uri.as_ref().map(|u| match u.query() {
                        Some(q) => format!("{}?{q}", u.path()),
                        None => u.path().to_string(),
                    });
                    json!({
                        "token": p.token,
                        "name": p.name,
                        "encoding": p.encoding,
                        "width": p.width,
                        "height": p.height,
                        "uri": uri.as_ref().map(|u| {
                            let mut u = u.clone();
                            let _ = u.set_username("");
                            let _ = u.set_password(None);
                            u.to_string()
                        }),
                        "rtsp": uri.as_ref().is_some_and(|u| u.scheme() == "rtsp"),
                        "path": path,
                        "port": uri.as_ref().and_then(|u| u.port()).unwrap_or(RTSP_PORT),
                    })
                })
                .collect();
            info!(camera = %camera.instance, profiles = streams.len(), "ONVIF streams listed");
            Json(json!({
                "manufacturer": info.manufacturer,
                "model": info.model,
                "firmware": info.firmware,
                "streams": streams,
            }))
            .into_response()
        }
        Err(onvif::Error::Login) => error(StatusCode::UNPROCESSABLE_ENTITY, onvif::Error::Login.to_string()),
        Err(e) => error(StatusCode::BAD_GATEWAY, e.to_string()),
    }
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
                saved.replaced.insert(name.clone(), name.clone());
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
        saved.origins.insert(name.clone(), camera.instance.clone());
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
    if let Err(e) = removable(&app, &saved, &name) {
        return error(StatusCode::CONFLICT, e);
    }
    let restored = match remove_one(&app, &mut saved, &name) {
        Ok(r) => r,
        Err(e) => return error(StatusCode::CONFLICT, e),
    };
    saved.streams = app.hub.adopted();
    if let Err(e) = store::save(&dir, &saved) {
        return error(StatusCode::INTERNAL_SERVER_ERROR, format!("removed, but not saved: {e:#}"));
    }
    Json(json!({ "removed": name, "config_stream_restored": restored })).into_response()
}

/// A page stream that stands in for a config-file stream: removing it brings
/// the config-file one back, under its own name.
fn stood_in_for(saved: &store::Saved, name: &str) -> Option<String> {
    saved.replaced.iter().find(|(_, page)| *page == name).map(|(config, _)| config.clone())
}

/// Why `name` cannot be removed now, if it cannot.
fn removable(app: &App, saved: &store::Saved, name: &str) -> Result<(), String> {
    // Added clients keep working when a config stream comes back (they are
    // moved to its name); a plain removal would leave them with nothing.
    let comes_back = stood_in_for(saved, name).is_some_and(|c| app.config_streams.contains_key(&c));
    let users = app.clients.on_stream(name);
    if !comes_back && !users.is_empty() {
        return Err(format!("remove the clients added for {name} first: {}", users.join(", ")));
    }
    Ok(())
}

/// Removes one page stream (checked with `removable` first). True when a
/// config-file stream came back in its place. The caller saves.
fn remove_one(app: &App, saved: &mut store::Saved, name: &str) -> Result<bool, String> {
    let config = stood_in_for(saved, name);
    let restored = match config.as_ref().and_then(|c| Some((c, app.config_streams.get(c)?))) {
        Some((config_name, original)) => {
            app.hub.drop_stream(name);
            app.hub.set(config_name, original, false);
            if config_name != name
                && let Err(e) = app.clients.rename_stream(name, config_name)
            {
                warn!("clients not moved to {config_name}: {e}");
            }
            saved.replaced.remove(config_name);
            true
        }
        None => {
            app.hub.remove(name)?;
            false
        }
    };
    saved.origins.remove(name);
    saved.links.remove(name);
    Ok(restored)
}

/// Un-adopts a camera: every stream adopted from it goes (config-file streams
/// it replaced come back), and links of other streams to it are forgotten.
/// All or nothing: if one of its streams still has clients, nothing changes.
async fn unadopt(State(app): State<App>, Path(instance): Path<String>) -> Response {
    let Some(dir) = app.data_dir.clone() else {
        return error(StatusCode::CONFLICT, "adopting is off: set data_dir in the config file");
    };
    let mut saved = app.saved.lock().await;
    // The camera's page streams: recorded when adopted, or (adopted before
    // origins were recorded) recognised by the camera's address, as the page does.
    let found = app.discovery.list();
    let streams: Vec<String> = app
        .hub
        .streams()
        .iter()
        .filter(|s| s.adopted && camera_of(s, &saved.origins, &found).as_deref() == Some(instance.as_str()))
        .map(|s| s.name.clone())
        .collect();
    let links: Vec<String> = saved.links.iter().filter(|(_, c)| **c == instance).map(|(s, _)| s.clone()).collect();
    if streams.is_empty() && links.is_empty() {
        return error(StatusCode::NOT_FOUND, format!("{instance} is not adopted"));
    }
    if let Some(e) = streams.iter().find_map(|s| removable(&app, &saved, s).err()) {
        return error(StatusCode::CONFLICT, e);
    }
    let mut removed = Vec::new();
    let mut restored = Vec::new();
    for s in &streams {
        match remove_one(&app, &mut saved, s) {
            Ok(back) => {
                removed.push(s.clone());
                if back {
                    restored.push(s.clone());
                }
            }
            Err(e) => warn!(stream = %s, "un-adopting {instance}: {e}"),
        }
    }
    for s in &links {
        saved.links.remove(s);
    }
    saved.streams = app.hub.adopted();
    if let Err(e) = store::save(&dir, &saved) {
        return error(StatusCode::INTERNAL_SERVER_ERROR, format!("un-adopted, but not saved: {e:#}"));
    }
    info!(camera = %instance, ?removed, ?restored, "camera un-adopted");
    Json(json!({ "camera": instance, "removed": removed, "config_streams_restored": restored, "links_forgotten": links })).into_response()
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
    /// HomeKit: a smaller stream for live view.
    #[serde(default)]
    sub: Option<String>,
}

/// Adds a client: a stream plus the output it is served through.
async fn add_client(State(app): State<App>, Json(req): Json<AddClientRequest>) -> Response {
    let saved = app.saved.lock().await;
    if !app.hub.contains(&req.stream) {
        return error(StatusCode::NOT_FOUND, format!("no stream named {}", req.stream));
    }
    let address = req.address.map(|a| a.trim().to_string()).filter(|a| !a.is_empty());
    let sub = req.sub.filter(|s| !s.is_empty());
    if let Some(s) = &sub {
        let (Some(main), Some(small)) = (app.hub.get(&req.stream), app.hub.get(s)) else {
            return error(StatusCode::NOT_FOUND, format!("no stream named {s}"));
        };
        // add_client holds app.saved already: read it through that, never lock it again.
        let (links, origins) = (saved.links.clone(), saved.origins.clone());
        let found = app.discovery.list();
        let side = |st: &hub::StreamState| clients::LiveViewSide {
            device: device_of(st, &origins, &links, &found),
            height: st.height.load(Ordering::Relaxed),
        };
        if let Err(e) = clients::check_live_view_sub(&req.stream, &side(&main), s, &side(&small)) {
            return error(StatusCode::BAD_REQUEST, e);
        }
    }
    match app.clients.add(&req.name, &req.stream, &req.output, address, sub) {
        Ok(c) => Json(json!({ "added": c })).into_response(),
        Err(e) => error(StatusCode::CONFLICT, e),
    }
}

/// The HomeKit pairing or Matter commissioning QR code: the same secret as
/// the setup code the page already shows as text.
async fn client_qr(State(app): State<App>, Path(id): Path<String>) -> Response {
    match app.clients.setup_qr(&id) {
        Some(svg) => {
            let headers = [(header::CONTENT_TYPE, "image/svg+xml"), (header::CACHE_CONTROL, "no-store")];
            (headers, svg).into_response()
        }
        None => error(StatusCode::NOT_FOUND, "no setup code for this client"),
    }
}

async fn remove_client(State(app): State<App>, Path(id): Path<String>) -> Response {
    let mut saved = app.saved.lock().await;
    match app.clients.remove(&id) {
        Ok(c) => {
            if saved.client_groups.remove(&c.id).is_some()
                && let Some(dir) = app.data_dir.as_deref()
                && let Err(e) = store::save(dir, &saved)
            {
                warn!("client group of {} not removed from the saved state: {e:#}", c.id);
            }
            Json(json!({ "removed": c.id })).into_response()
        }
        Err(e) => error(StatusCode::CONFLICT, e),
    }
}

#[derive(Deserialize)]
struct GroupRenameRequest {
    from: String,
    to: String,
}

/// Renames a group for all its members at once. A name another group already
/// has merges the two.
async fn rename_client_group(State(app): State<App>, Json(req): Json<GroupRenameRequest>) -> Response {
    let Some(dir) = app.data_dir.clone() else {
        return error(StatusCode::CONFLICT, "editing is off: set data_dir in the config file");
    };
    let to = req.to.trim();
    if to.is_empty() || to.chars().count() > 64 || to.chars().any(char::is_control) {
        return error(StatusCode::BAD_REQUEST, "a group name is 1 to 64 characters");
    }
    let mut saved = app.saved.lock().await;
    let mut n = 0;
    for g in saved.client_groups.values_mut().filter(|g| **g == req.from) {
        *g = to.to_string();
        n += 1;
    }
    if n == 0 {
        return error(StatusCode::NOT_FOUND, format!("no group named {}", req.from));
    }
    if let Err(e) = store::save(&dir, &saved) {
        return error(StatusCode::INTERNAL_SERVER_ERROR, format!("not saved: {e:#}"));
    }
    info!(from = %req.from, to, members = n, "client group renamed");
    Json(json!({ "group": to, "members": n })).into_response()
}

#[derive(Deserialize)]
struct ClientGroupRequest {
    /// The id of an added client.
    client: String,
    /// The group name; empty or missing takes the client out of its group.
    #[serde(default)]
    group: Option<String>,
}

/// Puts an added client in a group on the page, or takes it out. Groups are
/// only how the page shows clients: outputs, pairings and streams do not change.
async fn set_client_group(State(app): State<App>, Json(req): Json<ClientGroupRequest>) -> Response {
    let Some(dir) = app.data_dir.clone() else {
        return error(StatusCode::CONFLICT, "editing is off: set data_dir in the config file");
    };
    let group = req.group.as_deref().map(str::trim).filter(|g| !g.is_empty());
    if let Some(g) = group
        && (g.chars().count() > 64 || g.chars().any(char::is_control))
    {
        return error(StatusCode::BAD_REQUEST, "a group name is up to 64 characters");
    }
    let mut saved = app.saved.lock().await;
    if !app.clients.list().iter().any(|c| c.id == req.client) {
        return error(StatusCode::NOT_FOUND, format!("no client {}", req.client));
    }
    match group {
        Some(g) => saved.client_groups.insert(req.client.clone(), g.to_string()),
        None => saved.client_groups.remove(&req.client),
    };
    if let Err(e) = store::save(&dir, &saved) {
        return error(StatusCode::INTERNAL_SERVER_ERROR, format!("not saved: {e:#}"));
    }
    Json(json!({ "client": req.client, "group": group })).into_response()
}

#[derive(Deserialize)]
struct SourceRequest {
    name: String,
    url: String,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    password: Option<String>,
    #[serde(default)]
    on_demand: Option<bool>,
}

/// Parses an RTSP URL typed on the page and applies a separate login to it.
fn rtsp_url(text: &str, username: Option<&str>, password: Option<&str>) -> Result<url::Url, String> {
    let mut url = url::Url::parse(text.trim()).map_err(|_| "that is not a URL".to_string())?;
    if url.scheme() != "rtsp" || url.host_str().is_none() {
        return Err("the URL must start with rtsp:// and name a host".into());
    }
    if let Some(user) = username {
        url.set_username(user).map_err(|_| "cannot use that user name".to_string())?;
        if user.is_empty() {
            let _ = url.set_password(None);
        }
    }
    if let Some(pw) = password.filter(|p| !p.is_empty()) {
        url.set_password(Some(pw)).map_err(|_| "cannot use that password".to_string())?;
    }
    Ok(url)
}

/// Adds an RTSP source by URL, after checking that it answers.
async fn add_source(State(app): State<App>, Json(req): Json<SourceRequest>) -> Response {
    let Some(dir) = app.data_dir.clone() else {
        return error(StatusCode::CONFLICT, "adding sources is off: set data_dir in the config file");
    };
    let name = req.name.trim();
    if !valid_stream_name(name) {
        return error(StatusCode::BAD_REQUEST, "name: use letters, digits, '-', '_' and '.' only");
    }
    let url = match rtsp_url(&req.url, req.username.as_deref(), req.password.as_deref()) {
        Ok(u) => u,
        Err(e) => return error(StatusCode::BAD_REQUEST, e),
    };
    let mut saved = app.saved.lock().await;
    if app.hub.contains(name) {
        return error(StatusCode::CONFLICT, format!("a stream named {name} already exists"));
    }
    let mut cfg = StreamConfig::with_source(url.into());
    cfg.on_demand = req.on_demand.unwrap_or(true);
    if let Err(e) = hub::probe(&cfg).await {
        return error(StatusCode::UNPROCESSABLE_ENTITY, format!("the source did not answer: {e}"));
    }
    if let Err(e) = app.hub.add(name, &cfg) {
        return error(StatusCode::CONFLICT, e);
    }
    saved.streams = app.hub.adopted();
    if let Err(e) = store::save(&dir, &saved) {
        return error(StatusCode::INTERNAL_SERVER_ERROR, format!("added, but not saved: {e:#}"));
    }
    Json(json!({ "added": name })).into_response()
}

#[derive(Deserialize)]
struct EditStreamRequest {
    #[serde(default)]
    name: Option<String>,
    /// Only for RTSP sources; a camera's address comes from discovery.
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    username: Option<String>,
    /// Empty or missing keeps the current password.
    #[serde(default)]
    password: Option<String>,
    #[serde(default)]
    on_demand: Option<bool>,
}

/// Changes a stream. What may change depends on its kind: the name, login and
/// on-demand setting always; the URL only for an RTSP source. A stream from
/// the config file is not rewritten there: the changed copy is saved in the
/// data folder and the config-file one is set aside until this one is removed.
async fn edit_stream(
    State(app): State<App>,
    Path(name): Path<String>,
    Json(req): Json<EditStreamRequest>,
) -> Response {
    let Some(dir) = app.data_dir.clone() else {
        return error(StatusCode::CONFLICT, "editing is off: set data_dir in the config file");
    };
    let mut saved = app.saved.lock().await;
    let Some(stream) = app.hub.get(&name) else {
        return error(StatusCode::NOT_FOUND, format!("no stream named {name}"));
    };
    let is_camera = camera_of(&stream, &saved.origins, &app.discovery.list()).is_some();
    let Ok(current) = url::Url::parse(&stream.cfg.source) else {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "the current source is not a URL");
    };
    let base = match &req.url {
        Some(_) if is_camera => {
            return error(
                StatusCode::BAD_REQUEST,
                "this stream comes from a discovered camera: its address is not editable",
            );
        }
        Some(text) => {
            // A new URL keeps the current login unless it brings its own.
            let mut u = match rtsp_url(text, None, None) {
                Ok(u) => u,
                Err(e) => return error(StatusCode::BAD_REQUEST, e),
            };
            if u.username().is_empty() && !current.username().is_empty() {
                let _ = u.set_username(current.username());
                let _ = u.set_password(current.password());
            }
            u
        }
        None => current,
    };
    let url = match rtsp_url(base.as_str(), req.username.as_deref(), req.password.as_deref()) {
        Ok(u) => u,
        Err(e) => return error(StatusCode::BAD_REQUEST, e),
    };
    let mut cfg = stream.cfg.clone();
    cfg.source = url.into();
    if let Some(on_demand) = req.on_demand {
        cfg.on_demand = on_demand;
    }
    let new_name = req.name.as_deref().map(str::trim).unwrap_or(&name).to_string();
    if !valid_stream_name(&new_name) {
        return error(StatusCode::BAD_REQUEST, "name: use letters, digits, '-', '_' and '.' only");
    }
    let renamed = new_name != name;
    if renamed && app.hub.contains(&new_name) {
        return error(StatusCode::CONFLICT, format!("a stream named {new_name} already exists"));
    }
    let source_changed = cfg.source != stream.cfg.source;
    if !renamed && !source_changed && cfg.on_demand == stream.cfg.on_demand {
        return Json(json!({ "name": name, "changed": false })).into_response();
    }
    if source_changed && let Err(e) = hub::probe(&cfg).await {
        return error(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("the source did not answer with these settings, so nothing was changed: {e}"),
        );
    }

    // Apply: the stream becomes (or stays) page-managed under its new name.
    if !stream.adopted {
        saved.replaced.insert(name.clone(), new_name.clone());
    } else if renamed {
        for page in saved.replaced.values_mut().filter(|p| **p == name) {
            *page = new_name.clone();
        }
    }
    if renamed {
        app.hub.drop_stream(&name);
        let state = &mut *saved;
        for map in [&mut state.links, &mut state.origins] {
            if let Some(v) = map.remove(&name) {
                map.insert(new_name.clone(), v);
            }
        }
        if let Err(e) = app.clients.rename_stream(&name, &new_name) {
            warn!("clients not moved to {new_name}: {e}");
        }
    }
    app.hub.set(&new_name, &cfg, true);
    saved.streams = app.hub.adopted();
    if let Err(e) = store::save(&dir, &saved) {
        return error(StatusCode::INTERNAL_SERVER_ERROR, format!("changed, but not saved: {e:#}"));
    }
    Json(json!({ "name": new_name, "changed": true })).into_response()
}

#[derive(Deserialize)]
struct LabelRequest {
    #[serde(default)]
    host: String,
    /// Set to name a connected client instead of a source: its address and
    /// program, as `ip\nuser agent`.
    #[serde(default)]
    client: Option<String>,
    /// The name to show for this source, or null/empty to go back to its address.
    label: Option<String>,
}

/// Names an RTSP source on the map. Cameras found on the network keep the
/// name they announce.
/// Tells the hub what RTSP clients accept: added clients by id, and
/// clients that just connect by address and program.
pub fn sync_wants(app: &App, saved: &store::Saved) {
    let (by_peer, by_peer_stream) = saved.peer_wants();
    app.hub.set_wants(app.clients.tag_wants(), by_peer, by_peer_stream);
}

#[derive(Deserialize)]
struct ClientFormatRequest {
    /// `ip\nuser agent` of a client that just connects.
    client: String,
    /// One of its streams; missing = all its streams (which also clears
    /// what was set for single streams).
    #[serde(default)]
    stream: Option<String>,
    /// `h265.720p.aac`; empty or missing = as the camera sends it.
    #[serde(default)]
    format: Option<String>,
}

/// Sets what a client that just connects (no added client) accepts, for one
/// of its streams or for all of them. The connections it changes are asked
/// to reconnect, so the change applies at once.
async fn set_client_format(State(app): State<App>, Json(req): Json<ClientFormatRequest>) -> Response {
    let Some(dir) = app.data_dir.clone() else {
        return error(StatusCode::CONFLICT, "editing is off: set data_dir in the config file");
    };
    if req.client.is_empty() || req.client.len() > 200 || !req.client.contains('\n') {
        return error(StatusCode::BAD_REQUEST, "not a client");
    }
    let want = match req.format.as_deref().map(str::trim).filter(|f| !f.is_empty()) {
        None => crate::convert::Want::default(),
        Some(f) => match crate::convert::Want::parse(f) {
            Ok(w) => w,
            Err(e) => return error(StatusCode::BAD_REQUEST, e),
        },
    };
    let stream = req.stream.as_deref().filter(|s| !s.is_empty());
    if let Some(s) = stream
        && !app.hub.contains(s)
    {
        return error(StatusCode::NOT_FOUND, format!("no stream named {s}"));
    }
    let mut saved = app.saved.lock().await;
    match stream {
        Some(s) => {
            let key = format!("{}\n{s}", req.client);
            // "As it is" needs saving only where it overrides a client-wide choice.
            if want.is_any() && !saved.client_formats.contains_key(&req.client) {
                saved.client_stream_formats.remove(&key);
            } else {
                saved.client_stream_formats.insert(key, want.spec());
            }
        }
        None => {
            let own = format!("{}\n", req.client);
            saved.client_stream_formats.retain(|k, _| !k.starts_with(&own));
            if want.is_any() {
                saved.client_formats.remove(&req.client);
            } else {
                saved.client_formats.insert(req.client.clone(), want.spec());
            }
        }
    }
    saved.streams = app.hub.adopted();
    if let Err(e) = store::save(&dir, &saved) {
        return error(StatusCode::INTERNAL_SERVER_ERROR, format!("not saved: {e:#}"));
    }
    sync_wants(&app, &saved);
    let (ip, ua) = req.client.split_once('\n').unwrap_or(("", ""));
    let kicked = app.hub.kick(|on, c| {
        stream.is_none_or(|s| s == on) && c.peer.ip().to_string() == ip && c.user_agent == ua && c.tag.get().is_none()
    });
    Json(json!({ "client": req.client, "stream": stream, "format": (!want.is_any()).then(|| want.spec()), "wants": want.describe(), "reconnecting": kicked }))
        .into_response()
}

#[derive(Deserialize)]
struct MotionRequest {
    stream: String,
    /// auto, camera, frigate, off, `camera:<name>` or `frigate:<name>`.
    #[serde(default)]
    source: String,
}

async fn set_motion(State(app): State<App>, Json(req): Json<MotionRequest>) -> Response {
    let Some(dir) = app.data_dir.clone() else {
        return error(StatusCode::CONFLICT, "editing is off: set data_dir in the config file");
    };
    if !app.hub.contains(&req.stream) {
        return error(StatusCode::NOT_FOUND, "no such stream");
    }
    let choice = match crate::motion::Choice::parse(&req.source) {
        Ok(c) => c,
        Err(e) => return error(StatusCode::BAD_REQUEST, e),
    };
    let mut saved = app.saved.lock().await;
    match app.motion.set_choice(&req.stream, choice) {
        Some(spec) => saved.motion.insert(req.stream.clone(), spec),
        None => saved.motion.remove(&req.stream),
    };
    saved.streams = app.hub.adopted();
    if let Err(e) = store::save(&dir, &saved) {
        return error(StatusCode::INTERNAL_SERVER_ERROR, format!("not saved: {e:#}"));
    }
    Json(json!({ "stream": req.stream, "motion": app.motion.status(&req.stream) })).into_response()
}

async fn set_label(State(app): State<App>, Json(req): Json<LabelRequest>) -> Response {
    let Some(dir) = app.data_dir.clone() else {
        return error(StatusCode::CONFLICT, "editing is off: set data_dir in the config file");
    };
    let label = req.label.as_deref().map(str::trim).filter(|l| !l.is_empty());
    if label.is_some_and(|l| l.len() > 64 || l.chars().any(char::is_control)) {
        return error(StatusCode::BAD_REQUEST, "use a name of up to 64 characters");
    }
    if req.client.as_ref().is_some_and(|k| k.is_empty() || k.len() > 200) {
        return error(StatusCode::BAD_REQUEST, "not a client");
    }
    let mut saved = app.saved.lock().await;
    let (map, key) = match &req.client {
        Some(k) => (&mut saved.client_labels, k.clone()),
        None => (&mut saved.labels, req.host.clone()),
    };
    match label {
        Some(l) => map.insert(key, l.to_string()),
        None => map.remove(&key),
    };
    saved.streams = app.hub.adopted();
    if let Err(e) = store::save(&dir, &saved) {
        return error(StatusCode::INTERNAL_SERVER_ERROR, format!("not saved: {e:#}"));
    }
    Json(json!({ "host": req.host, "label": label })).into_response()
}

#[derive(Deserialize)]
struct EditClientRequest {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    stream: Option<String>,
    /// Present and empty clears the address.
    #[serde(default)]
    address: Option<String>,
    /// What the client accepts (`h265.720p.aac`); present and empty = as is.
    #[serde(default)]
    format: Option<String>,
    /// HomeKit: HomeKit Secure Video 3 on or off.
    #[serde(default)]
    hksv3: Option<bool>,
    /// HomeKit: the source camera's privacy base topic (MQTT); present and empty = not linked.
    #[serde(default)]
    privacy_topic: Option<String>,
}

/// Changes an added client's name, stream or address. Its output type is
/// fixed: remove it and add it again to change that.
async fn edit_client(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(req): Json<EditClientRequest>,
) -> Response {
    let _guard = app.saved.lock().await;
    if let Some(stream) = &req.stream
        && !app.hub.contains(stream)
    {
        return error(StatusCode::NOT_FOUND, format!("no stream named {stream}"));
    }
    let address = req
        .address
        .map(|a| Some(a.trim().to_string()).filter(|a| !a.is_empty()));
    let format_changed = req.format.is_some();
    match app.clients.update(&id, req.name.as_deref(), req.stream.as_deref(), address, req.format.map(Some), req.hksv3, req.privacy_topic.map(Some)) {
        Ok(c) => {
            if format_changed {
                sync_wants(&app, &_guard);
                let kicked = app.hub.kick(|_, s| s.tag.get().map(String::as_str) == Some(id.as_str()));
                if kicked > 0 {
                    info!(client = %c.name, kicked, "client format changed: connections asked to reconnect");
                }
            }
            Json(json!({ "client": c, "want": c.want().describe() })).into_response()
        }
        Err(e) => error(StatusCode::CONFLICT, e),
    }
}
