//! umfula: a small RTSP restreamer. It pulls camera streams once and serves
//! them to any number of RTSP clients.

mod backoff;
mod clients;
mod config;
mod connectors;
mod convert;
mod converter;
mod discovery;
mod h264;
mod homekit;
mod http;
mod hub;
#[cfg(test)]
mod mangle;
mod matter;
mod mdns;
mod media;
mod motion;
mod onvif;
mod outputs;
mod rtp;
mod rtsp;
mod rtspc;
mod sdp;
mod store;
mod frigate_talk;
mod talk;

use std::path::PathBuf;

use anyhow::bail;
use tracing::{error, info};

/// `umfula --healthcheck`: exit 0 when the running server answers on its
/// HTTP port. Used by the container health check, which has no curl.
fn healthcheck(cfg: &config::Config) -> anyhow::Result<()> {
    use std::io::{Read, Write};
    let port = cfg.http.listen.rsplit(':').next().unwrap_or("8555");
    let mut s = std::net::TcpStream::connect(format!("127.0.0.1:{port}"))?;
    s.set_read_timeout(Some(std::time::Duration::from_secs(3)))?;
    s.write_all(b"GET /healthz HTTP/1.0\r\n\r\n")?;
    let mut reply = String::new();
    s.read_to_string(&mut reply)?;
    if !reply.starts_with("HTTP/1.0 200") && !reply.starts_with("HTTP/1.1 200") {
        bail!("unhealthy: {}", reply.lines().next().unwrap_or("no reply"));
    }
    Ok(())
}

fn config_path() -> anyhow::Result<PathBuf> {
    let mut args = std::env::args().skip(1).filter(|a| a != "--healthcheck");
    match args.next().as_deref() {
        None => {}
        Some("-c" | "--config") => match args.next() {
            Some(p) => return Ok(p.into()),
            None => bail!("--config needs a path"),
        },
        Some("-V" | "--version") => {
            println!("umfula {}", env!("CARGO_PKG_VERSION"));
            std::process::exit(0);
        }
        Some("-h" | "--help") => {
            println!(
                "umfula {}\n\nUsage: umfula [--config <file>] [--healthcheck]\n\n\
                 Without --config, umfula reads $UMFULA_CONFIG, then ./umfula.toml,\n\
                 then /config/umfula.toml.",
                env!("CARGO_PKG_VERSION")
            );
            std::process::exit(0);
        }
        Some(other) => bail!("unknown argument {other:?} (try --help)"),
    }
    if let Ok(p) = std::env::var("UMFULA_CONFIG") {
        return Ok(p.into());
    }
    for p in ["umfula.toml", "/config/umfula.toml"] {
        if std::path::Path::new(p).exists() {
            return Ok(p.into());
        }
    }
    bail!("no config file: pass --config, set UMFULA_CONFIG, or create ./umfula.toml")
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    if std::env::args().any(|a| a == "--healthcheck") {
        return healthcheck(&config::Config::load(&config_path()?)?);
    }
    let filter = std::env::var("UMFULA_LOG").unwrap_or_else(|_| "info".into());
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
        .init();

    // TLS (Frigate over https/wss): rustls with ring, trusting the system's certificates
    // (SSL_CERT_FILE can point at a bundle that has a home CA).
    let _ = rustls::crypto::ring::default_provider().install_default();
    let path = config_path()?;
    let cfg = config::Config::load(&path)?;
    info!(
        "umfula {} starting, {} stream(s) from {}",
        env!("CARGO_PKG_VERSION"),
        cfg.streams.len(),
        path.display()
    );

    let saved = match &cfg.data_dir {
        Some(dir) => store::load(dir)?,
        None => Default::default(),
    };
    if !saved.streams.is_empty() {
        info!("{} adopted stream(s) from the data folder", saved.streams.len());
    }
    let set_aside = saved.replaced.keys().cloned().collect();
    let hub = hub::Hub::start(&cfg, &saved.streams, &set_aside);
    frigate_talk::configure(cfg.motion.frigate.as_deref());
    let motion = motion::Motion::new(cfg.motion.clone(), &saved.motion);
    let outputs = cfg
        .data_dir
        .as_ref()
        .map(|d| {
            let http_port = cfg.http.listen.rsplit(':').next().and_then(|p| p.parse().ok());
            outputs::Outputs::new(hub.clone(), cfg.rtsp.shown_port(), http_port, Some(d.clone()))
        });
    let clients = std::sync::Arc::new(clients::Clients::load(
        cfg.data_dir.as_deref(),
        cfg.data_dir.as_ref().map(|d| homekit::HomeKit::new(hub.clone(), Some(d.clone()), motion.clone(), outputs.as_ref().map(|o| o.snapshots.clone()))),
        cfg.data_dir.as_ref().map(|d| matter::Matter::new(hub.clone(), Some(d.clone()), motion.clone(), outputs.as_ref().map(|o| o.snapshots.clone()))),
        outputs.clone(),
    )?);
    if !clients.list().is_empty() {
        info!("{} added client(s) from the data folder", clients.list().len());
    }
    let (by_peer, by_peer_stream) = saved.peer_wants();
    hub.set_wants(clients.tag_wants(), by_peer, by_peer_stream);
    let rtsp = tokio::spawn(rtsp::serve(cfg.rtsp.clone(), hub.clone()));
    let http = if cfg.http.listen.is_empty() {
        tokio::spawn(std::future::pending())
    } else {
        let app = http::App {
            hub: hub.clone(),
            clients,
            discovery: discovery::Discovery::start(cfg.discovery.enabled, cfg.discovery.onvif),
            rtsp_port: cfg.rtsp.shown_port(),
            data_dir: cfg.data_dir.clone(),
            config_streams: std::sync::Arc::new(cfg.streams.clone()),
            saved: std::sync::Arc::new(tokio::sync::Mutex::new(saved)),
            outputs,
            motion,
        };
        tokio::spawn(http::serve(cfg.http.listen.clone(), app))
    };

    tokio::select! {
        r = rtsp => { error!("RTSP server stopped"); r??; }
        r = http => { error!("HTTP server stopped"); r??; }
        _ = shutdown_signal() => info!("shutting down"),
    }
    Ok(())
}
