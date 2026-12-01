//! Status page and JSON API.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use anyhow::Context;
use axum::extract::State;
use axum::http::header;
use axum::response::{Html, IntoResponse};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{Value, json};
use tracing::info;

use crate::hub::Hub;

const INDEX: &str = include_str!("../assets/index.html");
const LOGO: &str = include_str!("../assets/logo.svg");

pub async fn serve(listen: String, hub: Arc<Hub>) -> anyhow::Result<()> {
    let app = Router::new()
        .route("/", get(|| async { Html(INDEX) }))
        .route(
            "/logo.svg",
            get(|| async { ([(header::CONTENT_TYPE, "image/svg+xml")], LOGO) }),
        )
        .route("/healthz", get(|| async { "ok" }))
        .route("/api/streams", get(streams))
        .with_state(hub);
    let listener = tokio::net::TcpListener::bind(&listen)
        .await
        .with_context(|| format!("HTTP: cannot listen on {listen}"))?;
    info!("HTTP listening on {listen}");
    axum::serve(listener, app).await?;
    Ok(())
}

async fn streams(State(hub): State<Arc<Hub>>) -> impl IntoResponse {
    let list: Vec<Value> = hub
        .streams()
        .map(|s| {
            let snap = s.snapshot();
            json!({
                "name": s.name,
                "source": s.source_display,
                "on_demand": s.cfg.on_demand,
                "state": snap.state.as_str(),
                "live_secs": snap.live_secs,
                "last_error": snap.last_error,
                "clients": snap.clients,
                "tracks": snap.tracks,
                "frames": s.frames.load(Ordering::Relaxed),
                "bytes": s.bytes.load(Ordering::Relaxed),
                "connects": s.connects.load(Ordering::Relaxed),
                "dropped": s.dropped.load(Ordering::Relaxed),
            })
        })
        .collect();
    Json(json!({ "version": env!("CARGO_PKG_VERSION"), "streams": list }))
}
