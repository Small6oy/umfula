//! Client outputs that run inside umfula: WebRTC (browser live view), HLS
//! (live view over plain HTTP) and ONVIF (the stream as an ONVIF camera),
//! plus snapshots of any stream. Child-process outputs (HomeKit, Matter)
//! live in their own modules.
//!
//! Same rule as every output: nothing runs until a client of that kind is
//! added. A WebRTC or HLS client is only a page until someone opens it;
//! ONVIF discovery listens only while an ONVIF client exists; a snapshot
//! runs its decoder once per request.

pub mod fmp4;
pub mod hls;
pub mod onvif_device;
pub mod snapshot;
pub(crate) mod video;
pub mod webrtc;

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{delete, get, post};
use serde::Deserialize;
use serde_json::Value;

use crate::clients::ClientConfig;
use crate::hub::Hub;

pub struct Outputs {
    pub webrtc: Arc<webrtc::WebRtc>,
    pub hls: Arc<hls::Hls>,
    pub onvif: Arc<onvif_device::Onvif>,
    pub snapshots: Arc<snapshot::Snapshots>,
}

impl Outputs {
    /// `http_port` is where umfula's page is served (for snapshot URLs).
    pub fn new(hub: Arc<Hub>, rtsp_port: u16, http_port: Option<u16>, data_dir: Option<PathBuf>) -> Arc<Self> {
        let snapshots = snapshot::Snapshots::new(hub.clone());
        let snapshot_port = http_port.filter(|_| snapshots.available());
        Arc::new(Self {
            webrtc: webrtc::WebRtc::new(hub.clone()),
            hls: hls::Hls::new(hub.clone()),
            onvif: onvif_device::Onvif::new(hub, rtsp_port, snapshot_port, data_dir),
            snapshots,
        })
    }

    /// Starts what the client needs; false when the output is not one of these.
    pub fn start(&self, c: &ClientConfig) -> bool {
        match c.output.as_str() {
            "webrtc" => self.webrtc.start(c),
            "hls" => self.hls.start(c),
            "onvif" => self.onvif.start(c),
            _ => return false,
        }
        true
    }

    pub fn stop(&self, c: &ClientConfig, forget: bool) {
        match c.output.as_str() {
            "webrtc" => self.webrtc.stop(&c.id),
            "hls" => self.hls.stop(&c.id),
            "onvif" => self.onvif.stop(&c.id, forget),
            _ => {}
        }
    }

    /// What the page shows about the client, under the output's id.
    pub fn status(&self, c: &ClientConfig) -> Option<Value> {
        match c.output.as_str() {
            "webrtc" => Some(self.webrtc.status(&c.id)),
            "hls" => Some(self.hls.status(&c.id)),
            "onvif" => Some(self.onvif.status(&c.id)),
            _ => None,
        }
    }
}

pub fn router(outputs: Arc<Outputs>) -> Router {
    Router::new()
        .route("/play/{id}", get(play))
        .route("/whep/{id}", post(whep_offer))
        .route("/whep/{id}/{session}", delete(whep_hang_up))
        .route("/hls/{id}", get(hls_page))
        .route("/hls/{id}/{file}", get(hls_file))
        .route("/hls.light.min.js", get(hls_js))
        .route("/snapshot/{name}", get(snapshot))
        .with_state(outputs)
}

/// The viewer's address: the first X-Forwarded-For entry behind a proxy
/// (Traefik for umfula.lan), else the connection's.
fn viewer(headers: &HeaderMap, conn: SocketAddr) -> IpAddr {
    headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(conn.ip())
}

async fn play(State(o): State<Arc<Outputs>>, Path(id): Path<String>) -> Response {
    match o.webrtc.name(&id) {
        Some(name) => Html(webrtc::play_page(&id, &name)).into_response(),
        None => (StatusCode::NOT_FOUND, "no stream or WebRTC client with this name").into_response(),
    }
}

async fn whep_offer(
    State(o): State<Arc<Outputs>>,
    Path(id): Path<String>,
    ConnectInfo(conn): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Ok(sdp) = std::str::from_utf8(&body) else {
        return (StatusCode::BAD_REQUEST, "the offer is not text").into_response();
    };
    match o.webrtc.offer(&id, viewer(&headers, conn), sdp).await {
        Ok((session, answer)) => (
            StatusCode::CREATED,
            [
                (header::CONTENT_TYPE, "application/sdp".to_string()),
                (header::LOCATION, format!("/whep/{id}/{session}")),
            ],
            answer,
        )
            .into_response(),
        Err(webrtc::Refused(code, why)) => {
            (StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), why).into_response()
        }
    }
}

async fn whep_hang_up(State(o): State<Arc<Outputs>>, Path((id, session)): Path<(String, String)>) -> StatusCode {
    if o.webrtc.hang_up(&id, &session) { StatusCode::OK } else { StatusCode::NOT_FOUND }
}

async fn hls_page(State(o): State<Arc<Outputs>>, Path(id): Path<String>) -> Response {
    match o.hls.name(&id) {
        Some((name, stream)) => {
            let poster = o.snapshots.available().then(|| format!("/snapshot/{}.jpg?width=1280", onvif_device::url_path(&stream)));
            Html(hls::page(&id, &name, poster.as_deref())).into_response()
        }
        None => (StatusCode::NOT_FOUND, "no stream or HLS client with this name").into_response(),
    }
}

#[derive(Deserialize)]
struct HlsQuery {
    #[serde(rename = "_HLS_msn")]
    msn: Option<u64>,
    #[serde(rename = "_HLS_part")]
    part: Option<usize>,
}

async fn hls_file(
    State(o): State<Arc<Outputs>>,
    Path((id, file)): Path<(String, String)>,
    Query(q): Query<HlsQuery>,
    ConnectInfo(conn): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    let from = viewer(&headers, conn);
    let (kind, cache, body) = match file.as_str() {
        "index.m3u8" => ("application/vnd.apple.mpegurl", "no-cache", o.hls.playlist(&id, from, q.msn, q.part).await.map(Bytes::from)),
        "init.mp4" => ("video/mp4", "no-cache", o.hls.init(&id, from).await),
        f => ("video/iso.segment", "max-age=60", o.hls.media(&id, from, f).await),
    };
    match body {
        Ok(b) => (
            [(header::CONTENT_TYPE, kind), (header::CACHE_CONTROL, cache), (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")],
            b,
        )
            .into_response(),
        Err(hls::Refused(code, why)) => (StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), why).into_response(),
    }
}

async fn hls_js() -> Response {
    ([(header::CONTENT_TYPE, "text/javascript"), (header::CACHE_CONTROL, "max-age=86400")], hls::HLS_JS).into_response()
}

#[derive(Deserialize)]
struct SnapQuery {
    width: Option<u32>,
    quality: Option<u8>,
}

/// `/snapshot/<stream>.jpg?width=640&quality=70`: a JPEG of the stream now (quality 70 unless asked).
async fn snapshot(State(o): State<Arc<Outputs>>, Path(name): Path<String>, Query(q): Query<SnapQuery>) -> Response {
    let stream = name.strip_suffix(".jpg").unwrap_or(&name);
    let width = q.width.unwrap_or(0).min(8192);
    let quality = q.quality.unwrap_or(70).clamp(1, 100);
    match o.snapshots.get(stream, width, quality).await {
        Ok(jpeg) => (
            [(header::CONTENT_TYPE, "image/jpeg"), (header::CACHE_CONTROL, "no-store"), (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")],
            jpeg,
        )
            .into_response(),
        Err(snapshot::NoPicture(code, why)) => (StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), why).into_response(),
    }
}
