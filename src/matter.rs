//! Matter output: one Matter camera process per Matter client.
//!
//! The process is the Matter SDK's camera example (connectedhomeip `examples/camera-app/linux`) with umfula's
//! changes (`connectors/matter/`): instead of capturing and encoding, it reads the camera's own H.264 from
//! umfula's media socket (`media.rs`) and serves it to Matter controllers over WebRTC.
//! The SDK advertises itself on the network (its own minimal mDNS), so umfula only starts and watches it.
//!
//! Resource rule: nothing here runs until a Matter client is added. Each added client gets its own process,
//! media socket, Matter port and state folder (`data_dir/clients/<id>/`); removing the client stops the process
//! and deletes the folder, which also removes it from every Matter fabric. Video flows only while a controller
//! watches.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::watch;
use tracing::{debug, info, warn};

use crate::backoff::Backoff;
use crate::clients::ClientConfig;
use crate::hub::Hub;

/// The Matter connector: Rust (rs-matter and str0m), built from connectors/matter-rs.
const BINARY: &str = "umfula-matter";
/// Matter's default port (5540) and the next few are often taken by other Matter programs on the same host
/// (matterbridge, the Matter Server); clients use free ports from 5560 up.
const FIRST_PORT: u16 = 5560;

/// What a client keeps between restarts. The passcode and discriminator are its commissioning secret.
#[derive(Serialize, Deserialize, Clone)]
struct Setup {
    discriminator: u16,
    passcode: u32,
    port: u16,
    #[serde(default)]
    qr: Option<String>,
    #[serde(default)]
    manual: Option<String>,
}

#[derive(Default, Clone)]
struct Status {
    running: bool,
    pid: Option<u32>,
    restarts: u32,
    last_error: Option<String>,
}

struct Running {
    stop: watch::Sender<bool>,
    status: Arc<Mutex<Status>>,
    dir: PathBuf,
}

pub struct Matter {
    hub: Arc<Hub>,
    /// Answers the camera program's snapshot requests (SNAP on the media socket).
    snapshots: Option<Arc<crate::outputs::snapshot::Snapshots>>,
    data_dir: Option<PathBuf>,
    bin_dir: PathBuf,
    running: Mutex<HashMap<String, Running>>,
}

impl Matter {
    pub fn new(hub: Arc<Hub>, data_dir: Option<PathBuf>, snapshots: Option<Arc<crate::outputs::snapshot::Snapshots>>) -> Arc<Self> {
        let bin_dir = std::env::var_os("UMFULA_CONNECTORS")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/usr/local/libexec/umfula/bin"));
        Arc::new(Self { hub, snapshots, data_dir, bin_dir, running: Mutex::new(HashMap::new()) })
    }

    /// True when the Matter camera program is installed.
    pub fn available(&self) -> bool {
        self.bin_dir.join(BINARY).is_file()
    }

    fn client_dir(&self, id: &str) -> Option<PathBuf> {
        Some(self.data_dir.as_ref()?.join("clients").join(id))
    }

    /// Creates the client's commissioning secret and port if it has none yet.
    pub fn provision(&self, id: &str) -> anyhow::Result<()> {
        let dir = self.client_dir(id).context("no data_dir")?;
        if dir.join("setup.json").is_file() {
            return Ok(());
        }
        let used: Vec<u16> = self.used_ports(id);
        let port = free_port(&used).context("no free Matter port")?;
        let setup = Setup {
            discriminator: rand::random::<u16>() & 0x0fff,
            passcode: new_passcode(),
            port,
            qr: None,
            manual: None,
        };
        save_setup(&dir, &setup)
    }

    /// Ports of the other Matter clients in the data folder.
    fn used_ports(&self, except: &str) -> Vec<u16> {
        let Some(root) = self.data_dir.as_ref().map(|d| d.join("clients")) else { return vec![] };
        std::fs::read_dir(root)
            .map(|d| {
                d.flatten()
                    .filter(|e| e.file_name().to_string_lossy() != except)
                    .filter_map(|e| load_setup(&e.path()).map(|s| s.port))
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn start(self: &Arc<Self>, c: &ClientConfig) {
        let Some(dir) = self.client_dir(&c.id) else {
            warn!(client = %c.name, "Matter needs data_dir");
            return;
        };
        let status = Arc::new(Mutex::new(Status::default()));
        let (stop, stopped) = watch::channel(false);
        if let Some(old) = self
            .running
            .lock()
            .unwrap()
            .insert(c.id.clone(), Running { stop, status: status.clone(), dir: dir.clone() })
        {
            let _ = old.stop.send(true);
        }
        let this = self.clone();
        let c = c.clone();
        tokio::spawn(async move { this.supervise(c, dir, status, stopped).await });
    }

    /// Stops the client's process. With `forget`, also deletes its folder (its fabrics and secret).
    pub fn stop(&self, id: &str, forget: bool) {
        let Some(r) = self.running.lock().unwrap().remove(id) else { return };
        let _ = r.stop.send(true);
        if forget {
            let dir = r.dir;
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(2)).await;
                if let Err(e) = tokio::fs::remove_dir_all(&dir).await {
                    warn!("could not delete {}: {e}", dir.display());
                }
            });
        }
    }

    /// What the page shows for a Matter client.
    pub fn status(&self, id: &str) -> Value {
        let running = self.running.lock().unwrap();
        let Some(r) = running.get(id) else { return json!({ "running": false }) };
        let st = r.status.lock().unwrap().clone();
        let setup = load_setup(&r.dir);
        json!({
            "running": st.running,
            "pid": st.pid,
            "restarts": st.restarts,
            "last_error": st.last_error,
            "commissioned": commissioned(&r.dir),
            "port": setup.as_ref().map(|s| s.port),
            "qr_payload": setup.as_ref().and_then(|s| s.qr.clone()),
            "manual_code": setup.as_ref().and_then(|s| s.manual.as_deref().map(format_manual)),
        })
    }

    /// The commissioning QR code (`MT:...`) as SVG.
    pub fn qr_svg(&self, id: &str) -> Option<String> {
        let dir = self.running.lock().unwrap().get(id)?.dir.clone();
        let payload = load_setup(&dir)?.qr?;
        crate::homekit::qr_svg_for(&payload)
    }

    async fn supervise(
        self: Arc<Self>,
        c: ClientConfig,
        dir: PathBuf,
        status: Arc<Mutex<Status>>,
        mut stopped: watch::Receiver<bool>,
    ) {
        let label = format!("Matter: {}", c.name);
        let mut backoff = Backoff::new(Duration::from_secs(2), Duration::from_secs(60));
        loop {
            if *stopped.borrow() {
                break;
            }
            let started = Instant::now();
            let outcome = self.run_once(&c, &dir, &label, &status, &mut stopped).await;
            let error = match outcome {
                Ok(true) => break,
                Ok(false) => "the Matter camera program exited".to_string(),
                Err(e) => {
                    warn!(client = %c.name, "Matter: {e:#}");
                    format!("{e:#}")
                }
            };
            {
                let mut st = status.lock().unwrap();
                st.running = false;
                st.pid = None;
                st.last_error = Some(error);
                st.restarts += 1;
            }
            let wait = backoff.after_run(started.elapsed());
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = stopped.changed() => break,
            }
        }
        let mut st = status.lock().unwrap();
        st.running = false;
        st.pid = None;
        info!(client = %c.name, "Matter connector stopped");
    }

    /// Runs the camera program once. `Ok(true)` when it was stopped on purpose.
    async fn run_once(
        &self,
        c: &ClientConfig,
        dir: &Path,
        label: &str,
        status: &Arc<Mutex<Status>>,
        stopped: &mut watch::Receiver<bool>,
    ) -> anyhow::Result<bool> {
        if !self.available() {
            bail!("{BINARY} is not installed in {}", self.bin_dir.display());
        }
        self.provision(&c.id)?;
        let mut setup = load_setup(dir).context("reading setup.json")?;
        if !port_free(setup.port) {
            // Taken by something else since the last start. Controllers find the camera by mDNS, so moving is fine.
            let used = self.used_ports(&c.id);
            let port = free_port(&used).context("no free Matter port")?;
            info!(client = %c.name, old = setup.port, new = port, "Matter port taken, moving");
            setup.port = port;
            save_setup(dir, &setup)?;
        }
        let sock = dir.join("media.sock");
        let _ = std::fs::remove_file(&sock);
        let listener = tokio::net::UnixListener::bind(&sock).with_context(|| format!("binding {}", sock.display()))?;
        let mut allowed = vec![c.stream.clone()];
        let mut rings = format!("main={}", c.stream);
        if let Some(sub) = c.sub.as_ref().filter(|s| *s != &c.stream) {
            allowed.push(sub.clone());
            rings.push_str(&format!(",sub={sub}"));
        }
        let media = tokio::spawn(crate::media::serve(listener, self.hub.clone(), allowed, label.to_string(), self.snapshots.clone(), c.want()));
        let _media = AbortOnDrop(media);

        let mut child = Command::new(self.bin_dir.join(BINARY))
            .env_clear()
            .env("UMFULA_SOCK", &sock)
            .env("UMFULA_RINGS", rings)
            .env("HOME", dir)
            .args(["--KVS", &dir.join("kvs").to_string_lossy()])
            .args(["--discriminator", &setup.discriminator.to_string()])
            .args(["--passcode", &setup.passcode.to_string()])
            .args(["--secured-device-port", &setup.port.to_string()])
            .args(["--unsecured-commissioner-port", &(setup.port + 1000).to_string()])
            .args(["--vendor-name", "umfula"])
            .args(["--product-name", &format!("umfula {}", c.name)])
            .args(["--serial-number", &c.id])
            .current_dir(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("starting {BINARY}"))?;
        {
            let mut st = status.lock().unwrap();
            st.running = true;
            st.pid = child.id();
            st.last_error = None;
        }
        info!(client = %c.name, pid = child.id(), port = setup.port, "Matter connector started");
        let mut out = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut err = BufReader::new(child.stderr.take().unwrap()).lines();
        let mut out_open = true;
        let mut err_open = true;
        loop {
            tokio::select! {
                line = out.next_line(), if out_open => match line {
                    Ok(Some(l)) => self.log_line(c, dir, &l, &mut setup, status),
                    _ => out_open = false,
                },
                line = err.next_line(), if err_open => match line {
                    Ok(Some(l)) => self.log_line(c, dir, &l, &mut setup, status),
                    _ => err_open = false,
                },
                _ = child.wait(), if !out_open && !err_open => return Ok(false),
                _ = stopped.changed() => {
                    let _ = child.start_kill();
                    let _ = child.wait().await;
                    return Ok(true);
                }
            }
        }
    }

    /// Picks the setup codes and errors out of the SDK's log.
    fn log_line(&self, c: &ClientConfig, dir: &Path, raw: &str, setup: &mut Setup, status: &Arc<Mutex<Status>>) {
        let line = strip_ansi(raw);
        let line = line.as_str();
        debug!(client = %c.name, "matter: {line}");
        let mut changed = false;
        if let Some(qr) = bracketed_after(line, "SetupQRCode:")
            && qr.starts_with("MT:")
            && setup.qr.as_deref() != Some(qr)
        {
            setup.qr = Some(qr.to_string());
            changed = true;
        }
        // "Manual pairing code: [34970112332]" (Matter SDK) or "PairingCode: [3497-011-2332]" (rs-matter).
        let manual = bracketed_after(line, "Manual pairing code:").or_else(|| bracketed_after(line, "PairingCode:")).map(|c| c.replace('-', ""));
        if let Some(code) = manual.as_deref()
            && code.chars().all(|ch| ch.is_ascii_digit())
            && setup.manual.as_deref() != Some(code)
        {
            setup.manual = Some(code.to_string());
            changed = true;
        }
        if changed && let Err(e) = save_setup(dir, setup) {
            warn!(client = %c.name, "saving setup.json: {e:#}");
        }
        if is_error_line(line) {
            status.lock().unwrap().last_error = Some(line.trim().chars().take(300).collect());
        }
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// True when both the IPv6 and IPv4 UDP port are free now.
fn port_free(port: u16) -> bool {
    std::net::UdpSocket::bind(("::", port)).is_ok() && std::net::UdpSocket::bind(("0.0.0.0", port)).is_ok()
}

/// A free UDP port from FIRST_PORT up that no other Matter client has.
fn free_port(used: &[u16]) -> Option<u16> {
    (FIRST_PORT..FIRST_PORT + 400).find(|p| !used.contains(p) && port_free(*p))
}

/// The SDK colours its log lines; the page and our log want plain text.
/// Whether a line of the camera program's output is worth showing as the
/// client's last error. The SDK prints no log level, so this goes by words;
/// lines that only report normal work are left out even though they quote a
/// CHIP error: a report chunk that is full ("does not fit in packet ...
/// No memory": the attribute goes into the next packet), and Bluetooth
/// commissioning switching itself off at start (there is no Bluetooth in the
/// container; umfula commissions over the network only). The start-up
/// banner's labels ("Setup Discriminator (0xFFFF for UNKNOWN/ERROR)") are
/// not errors either.
fn is_error_line(line: &str) -> bool {
    const ROUTINE: &[&str] = &["does not fit in packet", "Disabling CHIPoBLE service", "for UNKNOWN/ERROR)"];
    (line.contains("ERROR") || line.contains("Error") || line.contains("chipDie")) && !ROUTINE.iter().any(|r| line.contains(r))
}

fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            for d in chars.by_ref() {
                if d.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn load_setup(dir: &Path) -> Option<Setup> {
    serde_json::from_slice(&std::fs::read(dir.join("setup.json")).ok()?).ok()
}

fn save_setup(dir: &Path, s: &Setup) -> anyhow::Result<()> {
    crate::store::write_private(dir, "setup.json", &serde_json::to_vec_pretty(s)?)
}

/// `X` in "...<marker> [X]".
fn bracketed_after<'a>(line: &'a str, marker: &str) -> Option<&'a str> {
    let rest = &line[line.find(marker)? + marker.len()..];
    let start = rest.find('[')? + 1;
    let end = rest[start..].find(']')? + start;
    Some(rest[start..end].trim())
}

/// Formats an 11-digit manual pairing code as 4-3-4 (21-digit codes as 4-3-4-5-5), as controllers show it.
fn format_manual(code: &str) -> String {
    let cuts: &[usize] = if code.len() == 21 { &[4, 7, 11, 16] } else { &[4, 7] };
    let mut out = String::new();
    for (i, ch) in code.chars().enumerate() {
        if cuts.contains(&i) {
            out.push('-');
        }
        out.push(ch);
    }
    out
}

/// A setup passcode the Matter spec allows: 1 to 99999998, not one of the trivial ones.
fn new_passcode() -> u32 {
    const INVALID: [u32; 12] = [
        0, 11111111, 22222222, 33333333, 44444444, 55555555, 66666666, 77777777, 88888888, 99999999, 12345678,
        87654321,
    ];
    loop {
        let p = rand::random::<u32>() % 99_999_998 + 1;
        if !INVALID.contains(&p) {
            return p;
        }
    }
}

/// True once a controller has commissioned the camera: the SDK keeps fabric entries ("f/<index>/...") in its
/// key-value store.
/// The Rust connector (rs-matter) keeps its fabrics in "kvs.d/k_0001", written at commissioning.
fn commissioned(dir: &Path) -> bool {
    let rs_matter = std::fs::metadata(dir.join("kvs.d").join("k_0001")).is_ok_and(|m| m.len() > 0);
    rs_matter
        || std::fs::read_to_string(dir.join("kvs"))
            .map(|s| s.lines().any(|l| l.starts_with("f/") || l.starts_with("f%2F")))
            .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    #[test]
    fn routine_lines_are_not_errors() {
        use super::is_error_line;
        assert!(!is_error_line(
            "[1796168010.854] [14:14] [DMG] Next attribute value does not fit in packet, roll back on clusterId: 0x0000_0557, \
             attributeId: 0x0000_FFF9, err = src/system/TLVPacketBufferBackingStore.cpp:91: CHIP Error 0x0000000B: No memory"
        ));
        assert!(!is_error_line(
            "[1796168426.455] [14:14] [DL] Disabling CHIPoBLE service due to error: \
             src/platform/Linux/bluez/BluezObjectManager.cpp:178: CHIP Error 0x000000AC: Internal error"
        ));
        assert!(!is_error_line("[1796168788.196] [14:14] [DL]   Setup Discriminator (0xFFFF for UNKNOWN/ERROR): 3996 (0xF9C)"));
        assert!(is_error_line(
            "[1796168427.583] [13:13] [DMG] <RE> Error sending out report data with \
             src/transport/SessionManager.cpp:209: CHIP Error 0x00000004: Message too long!"
        ));
        assert!(is_error_line("[1.0] [1:1] [IN] Error: CHIP Error 0x00000003: Incorrect state"));
        assert!(is_error_line("chipDie"));
        assert!(!is_error_line("[1.0] [1:1] [DL] Device ready"));
    }

    use super::*;

    #[test]
    fn reads_setup_codes_from_the_log() {
        let l = "[1764577923.123][123:123] CHIP:SVR: SetupQRCode: [MT:-24J0AFN00KA0648G00]";
        assert_eq!(bracketed_after(l, "SetupQRCode:"), Some("MT:-24J0AFN00KA0648G00"));
        let m = "CHIP:SVR: Manual pairing code: [34970112332]";
        assert_eq!(bracketed_after(m, "Manual pairing code:"), Some("34970112332"));
        assert_eq!(bracketed_after("nothing", "SetupQRCode:"), None);
    }

    #[test]
    fn strips_colours() {
        assert_eq!(strip_ansi("\u{1b}[0;32m[1.0] [SVR] ok\u{1b}[0m"), "[1.0] [SVR] ok");
    }

    #[test]
    fn manual_code_format() {
        assert_eq!(format_manual("34970112332"), "3497-011-2332");
    }

    #[test]
    fn passcodes_are_valid() {
        for _ in 0..1000 {
            let p = new_passcode();
            assert!((1..=99_999_998).contains(&p) && p != 12345678);
        }
    }

    #[test]
    fn commissioned_reads_the_kvs() {
        let dir = std::env::temp_dir().join(format!("umfula-mt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("kvs"), "[Default]\ng/gcc=AAA\n").unwrap();
        assert!(!commissioned(&dir));
        std::fs::write(dir.join("kvs"), "[Default]\nf/1/n=AAA\n").unwrap();
        assert!(commissioned(&dir));
        std::fs::remove_file(dir.join("kvs")).unwrap();
        std::fs::create_dir_all(dir.join("kvs.d")).unwrap();
        std::fs::write(dir.join("kvs.d").join("k_0101"), b"x").unwrap();
        assert!(!commissioned(&dir), "rs-matter before commissioning");
        std::fs::write(dir.join("kvs.d").join("k_0001"), b"fabrics").unwrap();
        assert!(commissioned(&dir), "rs-matter after");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
