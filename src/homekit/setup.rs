//! What a person needs to pair: the setup code, the QR payload, and the
//! data pair setup checks the code against.

use std::path::Path;

use anyhow::Context;
use sha2::{Digest, Sha512};

use super::kv::{self, Store};

/// HomeKit accessory category: IP camera.
pub const CATEGORY: u8 = 17;

/// `XXX-XX-XXX`, not one of the codes HomeKit refuses (all equal,
/// 123-45-678, 876-54-321).
fn valid_code(code: &str) -> bool {
    let b = code.as_bytes();
    if b.len() != 10 || b[3] != b'-' || b[6] != b'-' {
        return false;
    }
    let digits: Vec<u8> = b.iter().copied().filter(|c| *c != b'-').collect();
    if digits.len() != 8 || !digits.iter().all(u8::is_ascii_digit) {
        return false;
    }
    let equal = digits.windows(2).all(|w| w[0] == w[1]);
    let up = digits[0] == b'1' && digits.windows(2).all(|w| w[1] == w[0] + 1);
    let down = digits[0] == b'8' && digits.windows(2).all(|w| w[1] + 1 == w[0]);
    !(equal || up || down)
}

fn random_code() -> String {
    loop {
        let n = rand::random::<u32>() % 100_000_000;
        let d = format!("{n:08}");
        let code = format!("{}-{}-{}", &d[..3], &d[3..5], &d[5..]);
        if valid_code(&code) {
            return code;
        }
    }
}

fn random_setup_id() -> String {
    const CHARS: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";
    (0..4).map(|_| CHARS[rand::random::<u32>() as usize % CHARS.len()] as char).collect()
}

/// `X-HM://` + 9 base-36 digits (category, "works over IP", the code) + setup ID.
pub fn payload(code: &str, setup_id: &str, category: u8) -> String {
    let digits: u64 = code.bytes().filter(u8::is_ascii_digit).fold(0, |a, d| a * 10 + (d - b'0') as u64);
    let mut v = (category as u64) << 31 | 1 << 28 | digits;
    let mut out = [b'0'; 9];
    for slot in out.iter_mut().rev() {
        let r = (v % 36) as u8;
        *slot = if r < 10 { b'0' + r } else { b'A' + r - 10 };
        v /= 36;
    }
    format!("X-HM://{}{setup_id}", String::from_utf8_lossy(&out))
}

/// The `sh` value in the mDNS record: lets a controller that scanned the QR
/// code recognise this accessory.
pub fn setup_hash(setup_id: &str, device_id: &str) -> [u8; 4] {
    let h = Sha512::digest(format!("{setup_id}{device_id}").as_bytes());
    [h[0], h[1], h[2], h[3]]
}

/// What the page shows.
pub struct Info {
    pub code: String,
    pub payload: String,
}

/// `setup.txt` in the client folder keeps the code for the page (the store
/// itself only holds the verifier). The six lines are the ones the earlier
/// connector's `hap-setupgen` printed: version, code, salt, verifier, setup
/// ID, payload.
pub fn read(dir: &Path) -> Option<Info> {
    let text = std::fs::read_to_string(dir.join("setup.txt")).ok()?;
    let lines: Vec<&str> = text.lines().collect();
    let (code, payload) = (lines.get(1)?, lines.get(5)?);
    (valid_code(code) && payload.starts_with("X-HM://")).then(|| Info { code: code.to_string(), payload: payload.to_string() })
}

/// Makes the setup code and its verifier, unless the client has them.
pub fn provision(dir: &Path, store: &Store) -> anyhow::Result<()> {
    if store.setup().is_some() && store.setup_id().is_some() && read(dir).is_some() {
        return Ok(());
    }
    let code = random_code();
    let setup_id = random_setup_id();
    let salt: [u8; 16] = rand::random();
    let verifier = super::srp::verifier(&salt, code.as_bytes());
    let mut srp = salt.to_vec();
    srp.extend(&verifier);
    store.set(kv::SETUP, 0x10, &srp).context("saving the setup data")?;
    store.set(kv::SETUP, 0x11, format!("{setup_id}\0").as_bytes())?;
    let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02X}")).collect::<String>();
    let text = format!("1\n{code}\n{}\n{}\n{setup_id}\n{}\n", hex(&salt), hex(&verifier), payload(&code, &setup_id, CATEGORY));
    crate::store::write_private(dir, "setup.txt", text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_matches_the_adk() {
        // hap-setupgen's output for this code, setup ID and category 17.
        assert_eq!(payload("783-44-329", "V8XH", 17), "X-HM://00GXHX5S9V8XH");
    }

    #[test]
    fn trivial_codes_are_refused() {
        for bad in ["111-11-111", "123-45-678", "876-54-321", "12345678", "12a-45-678", "123-45-67"] {
            assert!(!valid_code(bad), "{bad}");
        }
        assert!(valid_code("783-44-329"));
        assert!(valid_code("234-56-789"));
        for _ in 0..50 {
            assert!(valid_code(&random_code()));
        }
    }

    #[test]
    fn provisioning_is_kept_and_checks_out() {
        let dir = std::env::temp_dir().join(format!("umfula-setup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::new(&dir.join("store"));
        provision(&dir, &store).unwrap();
        let first = read(&dir).unwrap();
        provision(&dir, &store).unwrap();
        assert_eq!(read(&dir).unwrap().code, first.code);
        let (salt, verifier) = store.setup().unwrap();
        assert_eq!(super::super::srp::verifier(&salt, first.code.as_bytes()), verifier);
        assert!(first.payload.ends_with(&store.setup_id().unwrap()));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
