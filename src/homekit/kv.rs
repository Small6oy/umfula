//! The HomeKit state of one client on disk: its identity, setup data and
//! pairings.
//!
//! The layout is the key-value store of Apple's HomeKit ADK (files named
//! `<domain>.<key>` in hex), which is what umfula's earlier HomeKit
//! connector (rhkd) wrote. Keeping it means a camera paired under that
//! connector stays paired here, and the other way round.

use std::path::{Path, PathBuf};

use anyhow::Context;

/// Setup data: `10` = salt (16) + SRP verifier (384), `11` = setup ID + NUL.
pub const SETUP: u8 = 0x40;
/// Identity: `00` device ID (6), `20` configuration number (u32 LE), `21`
/// long-term Ed25519 secret key (32), `22` failed pair-setup attempts (u8).
pub const CONFIG: u8 = 0x90;
/// One file per paired controller.
pub const PAIRINGS: u8 = 0xA0;
/// This accessory's own settings (camera modes), key `01`.
pub const APP: u8 = 0x00;

#[derive(Clone)]
pub struct Store {
    dir: PathBuf,
}

/// A paired controller.
#[derive(Clone, PartialEq, Debug)]
pub struct Pairing {
    /// The controller's pairing identifier (a UUID string, 36 bytes).
    pub id: Vec<u8>,
    /// Its long-term Ed25519 public key.
    pub key: [u8; 32],
    pub admin: bool,
}

const MAX_PAIRINGS: u8 = 16;

impl Store {
    pub fn new(dir: &Path) -> Self {
        Self { dir: dir.to_path_buf() }
    }

    fn path(&self, domain: u8, key: u8) -> PathBuf {
        self.dir.join(format!("{domain:02X}.{key:02X}"))
    }

    pub fn get(&self, domain: u8, key: u8) -> Option<Vec<u8>> {
        std::fs::read(self.path(domain, key)).ok()
    }

    pub fn set(&self, domain: u8, key: u8, value: &[u8]) -> anyhow::Result<()> {
        // The ADK leaves its files read-only; replacing by rename works either way.
        crate::store::write_private(&self.dir, &format!("{domain:02X}.{key:02X}"), value)
    }

    pub fn remove(&self, domain: u8, key: u8) {
        let _ = std::fs::remove_file(self.path(domain, key));
    }

    /// The keys present in a domain, in order.
    pub fn keys(&self, domain: u8) -> Vec<u8> {
        let prefix = format!("{domain:02X}.");
        let mut keys: Vec<u8> = std::fs::read_dir(&self.dir)
            .map(|d| {
                d.flatten()
                    .filter_map(|e| {
                        let name = e.file_name().to_string_lossy().to_ascii_uppercase();
                        let key = name.strip_prefix(&prefix)?;
                        (key.len() == 2).then(|| u8::from_str_radix(key, 16).ok()).flatten()
                    })
                    .collect()
            })
            .unwrap_or_default();
        keys.sort_unstable();
        keys
    }

    /// The device ID, made on first use: `19:CD:00:99:D6:35`.
    pub fn device_id(&self) -> anyhow::Result<String> {
        let id = match self.get(CONFIG, 0x00).filter(|v| v.len() == 6) {
            Some(v) => v,
            None => {
                let v: [u8; 6] = rand::random();
                self.set(CONFIG, 0x00, &v)?;
                v.to_vec()
            }
        };
        Ok(id.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":"))
    }

    /// The long-term secret key, made on first use.
    pub fn secret_key(&self) -> anyhow::Result<[u8; 32]> {
        if let Some(v) = self.get(CONFIG, 0x21)
            && let Ok(k) = <[u8; 32]>::try_from(v.as_slice())
        {
            return Ok(k);
        }
        let k: [u8; 32] = rand::random();
        self.set(CONFIG, 0x21, &k)?;
        Ok(k)
    }

    /// The configuration number (`c#`): it goes up when the accessory's
    /// services change, so controllers read them again.
    pub fn config_number(&self) -> u32 {
        self.get(CONFIG, 0x20).and_then(|v| v.get(..4).map(|b| u32::from_le_bytes(b.try_into().unwrap()))).unwrap_or(1).max(1)
    }

    pub fn set_config_number(&self, n: u32) -> anyhow::Result<()> {
        self.set(CONFIG, 0x20, &n.to_le_bytes())
    }

    /// Salt and verifier for pair setup.
    pub fn setup(&self) -> Option<(Vec<u8>, Vec<u8>)> {
        let v = self.get(SETUP, 0x10).filter(|v| v.len() == 16 + 384)?;
        Some((v[..16].to_vec(), v[16..].to_vec()))
    }

    pub fn setup_id(&self) -> Option<String> {
        let v = self.get(SETUP, 0x11)?;
        let s = String::from_utf8_lossy(&v).trim_end_matches('\0').to_string();
        (s.len() == 4).then_some(s)
    }

    pub fn failed_attempts(&self) -> u8 {
        self.get(CONFIG, 0x22).and_then(|v| v.first().copied()).unwrap_or(0)
    }

    pub fn set_failed_attempts(&self, n: u8) {
        if n == 0 {
            self.remove(CONFIG, 0x22);
        } else {
            let _ = self.set(CONFIG, 0x22, &[n]);
        }
    }

    pub fn pairings(&self) -> Vec<(u8, Pairing)> {
        self.keys(PAIRINGS).into_iter().filter_map(|k| Some((k, decode(&self.get(PAIRINGS, k)?)?))).collect()
    }

    pub fn is_paired(&self) -> bool {
        !self.keys(PAIRINGS).is_empty()
    }

    pub fn find_pairing(&self, id: &[u8]) -> Option<Pairing> {
        self.pairings().into_iter().map(|(_, p)| p).find(|p| p.id == id)
    }

    /// Adds a controller or updates the one with the same identifier.
    pub fn save_pairing(&self, p: &Pairing) -> anyhow::Result<()> {
        let all = self.pairings();
        let slot = match all.iter().find(|(_, q)| q.id == p.id) {
            Some((k, _)) => *k,
            None => (0..MAX_PAIRINGS).find(|k| !all.iter().any(|(used, _)| used == k)).context("no room for another controller")?,
        };
        self.set(PAIRINGS, slot, &encode(p)?)
    }

    /// Removes a controller. When no admin is left, every pairing goes, as
    /// HomeKit requires. Returns true when the accessory is now unpaired.
    pub fn remove_pairing(&self, id: &[u8]) -> bool {
        for (k, p) in self.pairings() {
            if p.id == id {
                self.remove(PAIRINGS, k);
            }
        }
        if !self.pairings().iter().any(|(_, p)| p.admin) {
            for k in self.keys(PAIRINGS) {
                self.remove(PAIRINGS, k);
            }
        }
        !self.is_paired()
    }
}

fn encode(p: &Pairing) -> anyhow::Result<Vec<u8>> {
    anyhow::ensure!(!p.id.is_empty() && p.id.len() <= 36, "controller identifier of {} bytes", p.id.len());
    let mut out = vec![0u8; 36];
    out[..p.id.len()].copy_from_slice(&p.id);
    out.push(p.id.len() as u8);
    out.extend(p.key);
    out.push(p.admin as u8);
    Ok(out)
}

fn decode(v: &[u8]) -> Option<Pairing> {
    if v.len() != 70 || v[36] as usize > 36 || v[36] == 0 {
        return None;
    }
    Some(Pairing { id: v[..v[36] as usize].to_vec(), key: v[37..69].try_into().ok()?, admin: v[69] & 1 == 1 })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("umfula-kv-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn identity_is_made_once_and_kept() {
        let dir = temp("id");
        let s = Store::new(&dir);
        let id = s.device_id().unwrap();
        assert_eq!(id.len(), 17);
        assert_eq!(s.device_id().unwrap(), id);
        assert_eq!(s.secret_key().unwrap(), s.secret_key().unwrap());
        assert_eq!(s.config_number(), 1);
        s.set_config_number(7).unwrap();
        assert_eq!(s.config_number(), 7);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A pairing file as rhkd (HomeKit ADK) wrote it.
    #[test]
    fn reads_an_adk_pairing() {
        let dir = temp("adk");
        std::fs::create_dir_all(&dir).unwrap();
        let mut raw = b"b8ec9868-1731-4c24-822c-a0c172060d7d".to_vec();
        raw.push(0x24);
        raw.extend([0xb3; 32]);
        raw.push(1);
        std::fs::write(dir.join("A0.00"), &raw).unwrap();
        let s = Store::new(&dir);
        let p = s.find_pairing(b"b8ec9868-1731-4c24-822c-a0c172060d7d").unwrap();
        assert!(p.admin);
        assert_eq!(p.key, [0xb3; 32]);
        assert_eq!(encode(&p).unwrap(), raw);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn removing_the_last_admin_removes_everyone() {
        let dir = temp("rm");
        let s = Store::new(&dir);
        s.save_pairing(&Pairing { id: b"admin".to_vec(), key: [1; 32], admin: true }).unwrap();
        s.save_pairing(&Pairing { id: b"guest".to_vec(), key: [2; 32], admin: false }).unwrap();
        s.save_pairing(&Pairing { id: b"guest".to_vec(), key: [3; 32], admin: false }).unwrap();
        assert_eq!(s.pairings().len(), 2);
        assert_eq!(s.find_pairing(b"guest").unwrap().key, [3; 32]);
        assert!(!s.remove_pairing(b"nobody"));
        assert!(s.remove_pairing(b"admin"));
        assert!(s.pairings().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
