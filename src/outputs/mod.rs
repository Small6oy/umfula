//! Client outputs that run inside umfula: WebRTC (browser live view) and
//! ONVIF (the stream as an ONVIF camera). Child-process outputs (HomeKit,
//! Matter) live in their own modules.
//!
//! Same rule as every output: nothing runs until a client of that kind is
//! added. A WebRTC client is only a page until someone opens it; ONVIF
//! discovery listens only while an ONVIF client exists.

pub mod onvif_device;
pub mod webrtc;

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{delete, get, post};
use serde_json::Value;

use crate::clients::ClientConfig;
use crate::hub::Hub;

pub struct Outputs {
    pub webrtc: Arc<webrtc::WebRtc>,
    pub onvif: Arc<onvif_device::Onvif>,
}

impl Outputs {
    pub fn new(hub: Arc<Hub>, rtsp_port: u16, data_dir: Option<PathBuf>) -> Arc<Self> {
        Arc::new(Self {
            webrtc: webrtc::WebRtc::new(hub.clone()),
            onvif: onvif_device::Onvif::new(hub, rtsp_port, data_dir),
        })
    }

    /// Starts what the client needs; false when the output is not one of these.
    pub fn start(&self, c: &ClientConfig) -> bool {
        match c.output.as_str() {
            "webrtc" => self.webrtc.start(c),
            "onvif" => self.onvif.start(c),
            _ => return false,
        }
        true
    }

    pub fn stop(&self, c: &ClientConfig, forget: bool) {
        match c.output.as_str() {
            "webrtc" => self.webrtc.stop(&c.id),
            "onvif" => self.onvif.stop(&c.id, forget),
            _ => {}
        }
    }

    /// What the page shows about the client, under the output's id.
    pub fn status(&self, c: &ClientConfig) -> Option<Value> {
        match c.output.as_str() {
            "webrtc" => Some(self.webrtc.status(&c.id)),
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
        None => (StatusCode::NOT_FOUND, "no WebRTC client with this id").into_response(),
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
