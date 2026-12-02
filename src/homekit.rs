//! HomeKit output: one rhkd process per HomeKit client.
//!
//! rhkd is our Thingino HomeKit camera daemon (github.com/Small6oy/thingino-homekit), built for a server with
//! `PLATFORM=umfula`: it reads frames from umfula's media socket (see `media.rs`) and prints its mDNS record on
//! stdout, which umfula advertises.
//!
//! Resource rule: nothing here runs until a HomeKit client is added. Each added client gets its own process,
//! media socket and pairing store (`data_dir/clients/<id>/`); removing the client stops the process and deletes
//! the store. The mDNS responder starts with the first HomeKit client. Video flows only while Home is watching.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use mdns_sd::{ServiceDaemon, ServiceInfo};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::watch;
use tracing::{debug, info, warn};

use crate::backoff::Backoff;
use crate::clients::ClientConfig;
use crate::hub::Hub;

/// HomeKit accessory category: IP camera.
const CATEGORY: &str = "17";

#[derive(Default, Clone)]
struct Status {
    running: bool,
    pid: Option<u32>,
    port: Option<u16>,
    restarts: u32,
    last_error: Option<String>,
}

struct Running {
    stop: watch::Sender<bool>,
    status: Arc<Mutex<Status>>,
    dir: PathBuf,
}

pub struct HomeKit {
    hub: Arc<Hub>,
    data_dir: Option<PathBuf>,
    bin_dir: PathBuf,
    running: Mutex<HashMap<String, Running>>,
    mdns: OnceLock<Option<ServiceDaemon>>,
    motion: Arc<crate::motion::Motion>,
}

impl HomeKit {
    pub fn new(hub: Arc<Hub>, data_dir: Option<PathBuf>, motion: Arc<crate::motion::Motion>) -> Arc<Self> {
        let bin_dir = std::env::var_os("UMFULA_CONNECTORS")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/usr/local/libexec/umfula/bin"));
        Arc::new(Self {
            hub,
            data_dir,
            bin_dir,
            running: Mutex::new(HashMap::new()),
            mdns: OnceLock::new(),
            motion,
        })
    }

    /// True when the rhkd binaries are installed.
    pub fn available(&self) -> bool {
        self.bin_dir.join("rhkd").is_file() && self.bin_dir.join("hap-setupgen").is_file()
    }

    fn mdns(&self) -> Option<&ServiceDaemon> {
        self.mdns
            .get_or_init(|| match ServiceDaemon::new() {
                Ok(d) => Some(d),
                Err(e) => {
                    warn!("HomeKit: cannot start the mDNS responder: {e}");
                    None
                }
            })
            .as_ref()
    }

    fn client_dir(&self, id: &str) -> Option<PathBuf> {
        Some(self.data_dir.as_ref()?.join("clients").join(id))
    }

    /// Creates the pairing store and setup code if the client has none yet.
    pub fn provision(&self, id: &str) -> anyhow::Result<()> {
        let dir = self.client_dir(id).context("no data_dir")?;
        let store = dir.join("store");
        if store.join("40.10").is_file() && dir.join("setup.txt").is_file() {
            return Ok(());
        }
        let out = std::process::Command::new(self.bin_dir.join("hap-setupgen"))
            .args(["--ip", "--category", CATEGORY])
            .output()
            .context("running hap-setupgen")?;
        if !out.status.success() {
            bail!("hap-setupgen failed");
        }
        let text = String::from_utf8(out.stdout).context("hap-setupgen output")?;
        let lines: Vec<&str> = text.lines().collect();
        let (salt, verifier, setup_id) = match lines.as_slice() {
            [_, _, salt, verifier, setup_id, ..] => (*salt, *verifier, *setup_id),
            _ => bail!("unexpected hap-setupgen output"),
        };
        if salt.len() != 32 || verifier.len() != 768 || setup_id.len() != 4 {
            bail!("unexpected hap-setupgen output");
        }
        let mut srp = hex(salt)?;
        srp.extend(hex(verifier)?);
        // HomeKitADK POSIX key-value store: files named <domain>.<key> in hex.
        crate::store::write_private(&store, "40.10", &srp)?;
        crate::store::write_private(&store, "40.11", format!("{setup_id}\0").as_bytes())?;
        crate::store::write_private(&dir, "setup.txt", text.as_bytes())?;
        Ok(())
    }

    /// Starts the client's rhkd and keeps it running until `stop`.
    pub fn start(self: &Arc<Self>, c: &ClientConfig) {
        let Some(dir) = self.client_dir(&c.id) else {
            warn!(client = %c.name, "HomeKit needs data_dir");
            return;
        };
        let status = Arc::new(Mutex::new(Status::default()));
        let (stop, stopped) = watch::channel(false);
        if let Some(old) = self.running.lock().unwrap().insert(
            c.id.clone(),
            Running { stop, status: status.clone(), dir: dir.clone() },
        ) {
            let _ = old.stop.send(true);
        }
        let this = self.clone();
        let c = c.clone();
        tokio::spawn(async move { this.supervise(c, dir, status, stopped).await });
    }

    /// Stops the client's rhkd. With `forget`, also deletes its pairing store.
    pub fn stop(&self, id: &str, forget: bool) {
        let Some(r) = self.running.lock().unwrap().remove(id) else { return };
        let _ = r.stop.send(true);
        if forget {
            let dir = r.dir;
            tokio::spawn(async move {
                // Let the process exit first.
                tokio::time::sleep(Duration::from_secs(2)).await;
                if let Err(e) = tokio::fs::remove_dir_all(&dir).await {
                    warn!("could not delete {}: {e}", dir.display());
                }
            });
        }
    }

    /// The pairing QR code (the setup payload, `X-HM://...`) as SVG.
    pub fn qr_svg(&self, id: &str) -> Option<String> {
        let dir = self.running.lock().unwrap().get(id)?.dir.clone();
        let setup = std::fs::read_to_string(dir.join("setup.txt")).ok()?;
        let payload = setup.lines().nth(5).filter(|p| p.starts_with("X-HM://"))?;
        qr_svg_for(payload)
    }

    /// What the page shows for a HomeKit client.
    pub fn status(&self, id: &str) -> Value {
        let running = self.running.lock().unwrap();
        let Some(r) = running.get(id) else { return json!({ "running": false }) };
        let st = r.status.lock().unwrap().clone();
        let setup = std::fs::read_to_string(r.dir.join("setup.txt")).unwrap_or_default();
        let lines: Vec<&str> = setup.lines().collect();
        json!({
            "running": st.running,
            "pid": st.pid,
            "port": st.port,
            "restarts": st.restarts,
            "last_error": st.last_error,
            "paired": paired(&r.dir.join("store")),
            "setup_code": lines.get(1),
            "setup_payload": lines.get(5),
        })
    }

    async fn supervise(self: Arc<Self>, c: ClientConfig, dir: PathBuf, status: Arc<Mutex<Status>>, mut stopped: watch::Receiver<bool>) {
        let label = format!("HomeKit: {}", c.name);
        let mut backoff = Backoff::new(Duration::from_secs(2), Duration::from_secs(60));
        loop {
            if *stopped.borrow() {
                break;
            }
            let started = Instant::now();
            let set_error = |e: String| {
                let mut st = status.lock().unwrap();
                st.running = false;
                st.pid = None;
                st.last_error = Some(e);
            };
            match self.run_once(&c, &dir, &label, &status, &mut stopped).await {
                Ok(true) => break,
                Ok(false) => set_error("rhkd exited".into()),
                Err(e) => {
                    warn!(client = %c.name, "HomeKit: {e:#}");
                    set_error(format!("{e:#}"));
                }
            }
            status.lock().unwrap().restarts += 1;
            let wait = backoff.after_run(started.elapsed());
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = stopped.changed() => break,
            }
        }
        let mut st = status.lock().unwrap();
        st.running = false;
        st.pid = None;
        info!(client = %c.name, "HomeKit connector stopped");
    }

    /// Runs rhkd once. `Ok(true)` when it was stopped on purpose.
    async fn run_once(
        &self,
        c: &ClientConfig,
        dir: &Path,
        label: &str,
        status: &Arc<Mutex<Status>>,
        stopped: &mut watch::Receiver<bool>,
    ) -> anyhow::Result<bool> {
        if !self.available() {
            bail!("rhkd is not installed in {}", self.bin_dir.display());
        }
        self.provision(&c.id)?;
        // The media socket lives in the client folder: only this rhkd uses it.
        let sock = dir.join("media.sock");
        let _ = std::fs::remove_file(&sock);
        let listener = tokio::net::UnixListener::bind(&sock).with_context(|| format!("binding {}", sock.display()))?;
        let mut allowed = vec![c.stream.clone()];
        // "audio3": the AAC ring rhkd's HKSV recorder takes as is; "audio2": Opus for live view (re-encoded by umfula
        // only while Home is watching, when the stream's sound is not Opus).
        let mut rings = format!("main={0},audio3={0},audio2={0}", c.stream);
        if let Some(sub) = c.sub.as_ref().filter(|s| *s != &c.stream) {
            allowed.push(sub.clone());
            rings.push_str(&format!(",sub={sub}"));
        }
        let media = tokio::spawn(crate::media::serve(
            listener,
            self.hub.clone(),
            allowed,
            label.to_string(),
            None,
            c.want(),
            Some(self.motion.clone()),
        ));
        // rhkd's class sensors (one per motion class); motion itself comes over the media socket.
        let conf = dir.join("raptor.conf");
        std::fs::write(&conf, crate::motion::raptor_conf()).with_context(|| format!("writing {}", conf.display()))?;
        let _media = AbortOnDrop(media);

        let mut child = Command::new(self.bin_dir.join("rhkd"))
            .env_clear()
            .env("RHKD_STORE", dir.join("store"))
            .env("RHKD_NAME", &c.name)
            .env("RHKD_SERIAL", &c.id)
            .env("RHKD_LOG_LEVEL", std::env::var("UMFULA_HOMEKIT_LOG").unwrap_or_else(|_| "2".into()))
            .env("UMFULA_SOCK", &sock)
            .env("UMFULA_RINGS", rings)
            .env("RHKD_RAPTOR_CONF", &conf)
            .current_dir(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("starting rhkd")?;
        {
            let mut st = status.lock().unwrap();
            st.running = true;
            st.pid = child.id();
            st.last_error = None;
        }
        info!(client = %c.name, pid = child.id(), "HomeKit connector started");
        let mut out = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut err = BufReader::new(child.stderr.take().unwrap()).lines();
        let mut advertised: Option<String> = None;
        let result = loop {
            tokio::select! {
                line = out.next_line() => match line {
                    Ok(Some(l)) => {
                        if let Some(j) = l.strip_prefix("UMFULA-MDNS ") {
                            self.mdns_event(c, j, &mut advertised, status);
                        }
                    }
                    _ => {
                        let _ = child.wait().await;
                        break Ok(false);
                    }
                },
                line = err.next_line() => {
                    if let Ok(Some(l)) = line {
                        debug!(client = %c.name, "rhkd: {l}");
                        if l.contains(" Error ") || l.contains("Fault") {
                            status.lock().unwrap().last_error = Some(l.trim().to_string());
                        }
                    }
                }
                _ = stopped.changed() => {
                    let _ = child.start_kill();
                    let _ = child.wait().await;
                    break Ok(true);
                }
            }
        };
        if let (Some(full), Some(d)) = (advertised, self.mdns()) {
            let _ = d.unregister(&full);
        }
        result
    }

    fn mdns_event(&self, c: &ClientConfig, json: &str, advertised: &mut Option<String>, status: &Arc<Mutex<Status>>) {
        let Ok(v) = serde_json::from_str::<Value>(json) else {
            warn!(client = %c.name, "rhkd: bad mDNS line");
            return;
        };
        let Some(daemon) = self.mdns() else { return };
        if v["op"] == "stop" {
            if let Some(full) = advertised.take() {
                let _ = daemon.unregister(&full);
            }
            return;
        }
        let (Some(name), Some(port)) = (v["name"].as_str(), v["port"].as_u64()) else { return };
        let props: HashMap<String, String> = v["txt"]
            .as_object()
            .map(|o| o.iter().map(|(k, v)| (k.clone(), v.as_str().unwrap_or("").to_string())).collect())
            .unwrap_or_default();
        let host = format!("umfula-hk-{}.local.", c.id);
        match ServiceInfo::new("_hap._tcp.local.", name, &host, "", port as u16, props) {
            Ok(info) => {
                let info = info.enable_addr_auto();
                let full = info.get_fullname().to_string();
                match daemon.register(info) {
                    Ok(()) => {
                        debug!(client = %c.name, "mDNS {} {full} port {port}", v["op"]);
                        *advertised = Some(full);
                        status.lock().unwrap().port = Some(port as u16);
                    }
                    Err(e) => warn!(client = %c.name, "mDNS register failed: {e}"),
                }
            }
            Err(e) => warn!(client = %c.name, "mDNS record: {e}"),
        }
    }
}

/// A setup payload (HomeKit `X-HM://...`, Matter `MT:...`) as a black-on-white QR code.
pub fn qr_svg_for(payload: &str) -> Option<String> {
    let code = qrcode::QrCode::with_error_correction_level(payload, qrcode::EcLevel::Q).ok()?;
    Some(
        code.render::<qrcode::render::svg::Color>()
            .min_dimensions(200, 200)
            .quiet_zone(true)
            .dark_color(qrcode::render::svg::Color("#000000"))
            .light_color(qrcode::render::svg::Color("#ffffff"))
            .build(),
    )
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// True when a controller has paired (HomeKitADK keeps pairings in domain 0xA0).
fn paired(store: &Path) -> bool {
    std::fs::read_dir(store)
        .map(|d| d.flatten().any(|e| e.file_name().to_string_lossy().to_ascii_lowercase().starts_with("a0.")))
        .unwrap_or(false)
}

fn hex(s: &str) -> anyhow::Result<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        bail!("odd hex length");
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).context("bad hex"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_decodes() {
        assert_eq!(hex("0F7a").unwrap(), vec![0x0f, 0x7a]);
        assert!(hex("0").is_err());
        assert!(hex("zz").is_err());
    }

    #[test]
    fn paired_looks_for_pairing_files() {
        let dir = std::env::temp_dir().join(format!("umfula-hk-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("40.10"), b"x").unwrap();
        assert!(!paired(&dir));
        std::fs::write(dir.join("A0.00"), b"x").unwrap();
        assert!(paired(&dir));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
