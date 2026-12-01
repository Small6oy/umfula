//! Clients added from the status page: a stream plus the output a client
//! needs (RTSP today; HomeKit and Matter next).
//!
//! Resource rule: an output costs nothing until a client of that kind is
//! added. RTSP is served by the built-in server, so it starts nothing. The
//! HomeKit and Matter connectors will run as child processes, started when
//! their client is added and stopped when it is removed; with no such client
//! there is no process, no socket and no stream subscription.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::info;

const FILE: &str = "clients.json";

/// One kind of client output.
pub struct Output {
    pub id: &'static str,
    pub label: &'static str,
    pub summary: &'static str,
    /// False while the connector is still being built: shown, not selectable.
    pub available: bool,
    pub note: &'static str,
}

/// Every output the page offers. A new connector is one more entry here
/// plus its `start` arm below; the page builds its choices from this list.
pub const OUTPUTS: &[Output] = &[
    Output {
        id: "rtsp",
        label: "RTSP",
        summary: "A play URL for Frigate, Scrypted, VLC, ffmpeg or any RTSP player.",
        available: true,
        note: "Served by umfula's own RTSP server: adding it starts nothing extra.",
    },
    Output {
        id: "homekit",
        label: "Apple HomeKit",
        summary: "The stream as a camera in Apple Home, paired with a setup code.",
        available: false,
        note: "Coming next, built from rhkd (our Thingino HomeKit daemon).",
    },
    Output {
        id: "matter",
        label: "Matter",
        summary: "The stream as a Matter 1.5 camera.",
        available: false,
        note: "After HomeKit, built on the Matter SDK camera app.",
    },
];

pub fn output(id: &str) -> Option<&'static Output> {
    OUTPUTS.iter().find(|o| o.id == id)
}

pub fn outputs_json() -> Value {
    Value::Array(
        OUTPUTS
            .iter()
            .map(|o| {
                json!({
                    "id": o.id, "label": o.label, "summary": o.summary,
                    "available": o.available, "note": o.note,
                })
            })
            .collect(),
    )
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ClientConfig {
    pub id: String,
    /// What the owner calls it, e.g. "Frigate".
    pub name: String,
    pub stream: String,
    pub output: String,
    /// The client's IP address, if known. Only used to show on the page
    /// whether that client is connected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    /// Seconds since 1970.
    pub created: u64,
}

pub struct Clients {
    dir: Option<PathBuf>,
    list: Mutex<Vec<ClientConfig>>,
}

impl Clients {
    pub fn load(dir: Option<&Path>) -> anyhow::Result<Self> {
        let list = match dir {
            Some(d) => load(d)?,
            None => Vec::new(),
        };
        for c in &list {
            start(c);
        }
        Ok(Self { dir: dir.map(Path::to_path_buf), list: Mutex::new(list) })
    }

    pub fn enabled(&self) -> bool {
        self.dir.is_some()
    }

    pub fn list(&self) -> Vec<ClientConfig> {
        self.list.lock().unwrap().clone()
    }

    pub fn on_stream(&self, stream: &str) -> Vec<String> {
        self.list
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.stream == stream)
            .map(|c| c.name.clone())
            .collect()
    }

    /// Adds a client and saves the list. The caller has checked the stream.
    pub fn add(
        &self,
        name: &str,
        stream: &str,
        output_id: &str,
        address: Option<String>,
    ) -> Result<ClientConfig, String> {
        let Some(dir) = &self.dir else {
            return Err("adding clients is off: set data_dir in the config file".into());
        };
        let name = name.trim();
        if name.is_empty() || name.len() > 64 || name.chars().any(char::is_control) {
            return Err("give the client a name (up to 64 characters)".into());
        }
        let Some(out) = output(output_id) else {
            return Err(format!("unknown output {output_id:?}"));
        };
        if !out.available {
            return Err(format!("{} is not ready yet", out.label));
        }
        if let Some(a) = &address
            && a.parse::<std::net::IpAddr>().is_err()
        {
            return Err(format!("{a:?} is not an IP address"));
        }
        let mut list = self.list.lock().unwrap();
        if list.iter().any(|c| c.name.eq_ignore_ascii_case(name)) {
            return Err(format!("a client named {name} already exists"));
        }
        let c = ClientConfig {
            id: new_id(&list),
            name: name.to_string(),
            stream: stream.to_string(),
            output: out.id.to_string(),
            address,
            created: SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()),
        };
        let mut next = list.clone();
        next.push(c.clone());
        save(dir, &next).map_err(|e| format!("not saved: {e:#}"))?;
        *list = next;
        start(&c);
        info!(client = %c.name, stream = %c.stream, output = %c.output, "client added");
        Ok(c)
    }

    /// Changes an added client. Only what makes sense for every output can
    /// change: its name, the stream it gets, and its address. The output
    /// itself cannot (remove the client and add it again).
    pub fn update(
        &self,
        id: &str,
        name: Option<&str>,
        stream: Option<&str>,
        address: Option<Option<String>>,
    ) -> Result<ClientConfig, String> {
        let Some(dir) = &self.dir else {
            return Err("adding clients is off: set data_dir in the config file".into());
        };
        let mut list = self.list.lock().unwrap();
        let Some(pos) = list.iter().position(|c| c.id == id) else {
            return Err(format!("no client {id}"));
        };
        let old = list[pos].clone();
        let mut new = old.clone();
        if let Some(name) = name {
            let name = name.trim();
            if name.is_empty() || name.len() > 64 || name.chars().any(char::is_control) {
                return Err("give the client a name (up to 64 characters)".into());
            }
            if list.iter().any(|c| c.id != id && c.name.eq_ignore_ascii_case(name)) {
                return Err(format!("a client named {name} already exists"));
            }
            new.name = name.to_string();
        }
        if let Some(stream) = stream {
            new.stream = stream.to_string();
        }
        if let Some(address) = address {
            if let Some(a) = &address
                && a.parse::<std::net::IpAddr>().is_err()
            {
                return Err(format!("{a:?} is not an IP address"));
            }
            new.address = address;
        }
        if new == old {
            return Ok(new);
        }
        let mut next = list.clone();
        next[pos] = new.clone();
        save(dir, &next).map_err(|e| format!("not saved: {e:#}"))?;
        *list = next;
        if new.stream != old.stream || new.name != old.name {
            self.restart(&old, &new);
        }
        info!(client = %new.name, stream = %new.stream, "client changed");
        Ok(new)
    }

    /// Points every client of a renamed stream at its new name.
    pub fn rename_stream(&self, old_name: &str, new_name: &str) -> Result<(), String> {
        let Some(dir) = &self.dir else { return Ok(()) };
        let mut list = self.list.lock().unwrap();
        if !list.iter().any(|c| c.stream == old_name) {
            return Ok(());
        }
        let mut next = list.clone();
        let mut changed = Vec::new();
        for c in next.iter_mut().filter(|c| c.stream == old_name) {
            let before = c.clone();
            c.stream = new_name.to_string();
            changed.push((before, c.clone()));
        }
        save(dir, &next).map_err(|e| format!("not saved: {e:#}"))?;
        *list = next;
        for (before, after) in &changed {
            self.restart(before, after);
        }
        Ok(())
    }

    /// Restarts a client's connector after its stream or name changed.
    fn restart(&self, old: &ClientConfig, new: &ClientConfig) {
        stop(old);
        start(new);
    }

    pub fn remove(&self, id: &str) -> Result<ClientConfig, String> {
        let Some(dir) = &self.dir else {
            return Err("adding clients is off: set data_dir in the config file".into());
        };
        let mut list = self.list.lock().unwrap();
        let Some(pos) = list.iter().position(|c| c.id == id) else {
            return Err(format!("no client {id}"));
        };
        let mut next = list.clone();
        let gone = next.remove(pos);
        save(dir, &next).map_err(|e| format!("not saved: {e:#}"))?;
        *list = next;
        stop(&gone);
        info!(client = %gone.name, "client removed");
        Ok(gone)
    }
}

/// Starts whatever the client's output needs. RTSP needs nothing.
fn start(c: &ClientConfig) {
    match c.output.as_str() {
        "rtsp" => {}
        other => tracing::warn!(client = %c.name, output = other, "no connector for this output yet"),
    }
}

/// Stops what `start` started. RTSP clients keep any open connection until
/// they hang up, as before; nothing else runs for them.
fn stop(_c: &ClientConfig) {}

fn new_id(list: &[ClientConfig]) -> String {
    loop {
        let id = format!("{:08x}", rand::random::<u32>());
        if !list.iter().any(|c| c.id == id) {
            return id;
        }
    }
}

fn load(dir: &Path) -> anyhow::Result<Vec<ClientConfig>> {
    let path = dir.join(FILE);
    match std::fs::read(&path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).with_context(|| format!("reading {}", path.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

fn save(dir: &Path, list: &[ClientConfig]) -> anyhow::Result<()> {
    crate::store::write_private(dir, FILE, &serde_json::to_vec_pretty(list)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("umfula-clients-{tag}-{}", std::process::id()))
    }

    #[test]
    fn add_remove_round_trip() {
        let dir = temp("rt");
        let c = Clients::load(Some(&dir)).unwrap();
        let a = c.add("Frigate", "cam", "rtsp", Some("192.0.2.9".into())).unwrap();
        assert_eq!(a.output, "rtsp");
        let again = Clients::load(Some(&dir)).unwrap();
        assert_eq!(again.list(), vec![a.clone()]);
        assert_eq!(again.on_stream("cam"), vec!["Frigate".to_string()]);
        again.remove(&a.id).unwrap();
        assert!(Clients::load(Some(&dir)).unwrap().list().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn refuses_bad_input() {
        let dir = temp("bad");
        let c = Clients::load(Some(&dir)).unwrap();
        assert!(c.add("", "cam", "rtsp", None).is_err());
        assert!(c.add("x", "cam", "nope", None).is_err());
        assert!(c.add("x", "cam", "homekit", None).is_err(), "not available yet");
        assert!(c.add("x", "cam", "rtsp", Some("not-an-ip".into())).is_err());
        c.add("x", "cam", "rtsp", None).unwrap();
        assert!(c.add("X", "cam2", "rtsp", None).is_err(), "names are unique");
        assert!(Clients::load(None).unwrap().add("y", "cam", "rtsp", None).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
