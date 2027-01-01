//! HomeKit Secure Video 3 (iOS/tvOS 27): the camera form a HomeKit client takes with its `hksv3` option.
//!
//! Sources: Apple's "HomeKit Secure Video Open Source Compatibility Guide" (developer preview v1.0,
//! 2026-06-03) for the services and fields, and HAP-NodeJS beta-2.4.0 (`guides/HKSV3Protocol.md`, tested
//! against tvOS 27 hubs) for how hubs behave.
//!
//! What changes against the classic camera:
//! - Live view in tiers over SRTP (Camera Multi-Tier RTP Stream Management), H.265 with Opus. The camera
//!   picks its own SRTP keys. A tier is one of the client's streams, converted to H.265 on this machine
//!   unless the stream is H.265 already (then it goes as it is).
//! - Recordings: the hub still pulls fMP4 fragments over the data stream (each with a `prft` box) and judges
//!   them, but the camera uploads the clips itself: HLS over CMAF, sealed with AES-256-GCM, over HTTP/2 with
//!   a client certificate the hub issues (`ingest.rs`). Provisioning is here: a P-256 key and its
//!   certificate request, the certificate, the Camera Key and the publishing point.
//! - Snapshots only over the data stream (`hds.rs`).
//! - Not built yet: live view from away (Camera WebRTC Stream Management with SFrame), motion zones.

use std::time::{SystemTime, UNIX_EPOCH};

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::aes::Aes256;
use aes_gcm::{AesGcm, Nonce};
use base64::Engine;
use hkdf::Hkdf;
use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};
use sha2::{Digest, Sha256};

use super::kv::{self, Store};
use super::tlv;

// Instance IDs of the HKSV3 services (offsets as the classic camera uses them where the service is shared).
pub const CAPS: u64 = 32;
pub const CAPS_VERSION: u64 = 33;
pub const CAPS_VALUE: u64 = 34;
pub const GOM: u64 = 40;
pub const GOM_ACTIVE: u64 = 41;
pub const GOM_STREAMING: u64 = 42;
pub const GOM_INDICATOR: u64 = 43;
pub const GOM_NIGHT: u64 = 44;
// Not the classic camera's 48..55: an instance ID keeps its meaning for as long as a camera is paired, and a
// camera may be paired in one form and switched to the other.
pub const MT: u64 = 20;
pub const MT_STREAMING: u64 = 21;
pub const MT_STATUS: u64 = 22;
pub const MT_VIDEO_TIERS: u64 = 23;
pub const MT_AUDIO_TIERS: u64 = 24;
pub const MT_RTP_CONFIG: u64 = 25;
pub const MT_SETUP: u64 = 26;
pub const MT_CONTROL: u64 = 27;
pub const MT_SENSOR: u64 = 28;
/// On the motion sensor (iids 80..84 are the classic ones).
pub const MOTION_ENABLED: u64 = 85;
pub const BUF: u64 = 136;
pub const BUF_UPLOAD: u64 = 137;
pub const BUF_ACTIVITY: u64 = 138;
pub const BUF_EVENT: u64 = 139;
pub const BUF_SEQ: u64 = 140;
pub const BUF_POINT: u64 = 141;
pub const KEYS: u64 = 144;
pub const KEY: u64 = 145;
pub const KEY_ID: u64 = 146;
pub const CERTS: u64 = 152;
pub const CSR: u64 = 153;
pub const CERT: u64 = 154;
pub const CERT_STATUS: u64 = 155;

/// The Version characteristic of the new services: what hubs look for.
pub const SPEC_VERSION: &str = "17.99";
pub const VIDEO_PT: u8 = 99;
pub const AUDIO_PT: u8 = 110;
pub const AUDIO_TIER: u32 = 1;
/// Opus at 48 kHz (what the characteristic must report), 20 ms packets, one channel.
pub const AUDIO_BPS: u32 = 24_000;

// Where provisioning is kept, in the client's store (kv::APP).
const KEY_PRIVATE: u8 = 0x10;
const KEY_CERT: u8 = 0x11;
const KEY_CAMERA_KEY: u8 = 0x12;
const KEY_POINT: u8 = 0x13;
const KEY_FOLDER: u8 = 0x14;
const KEY_PROVISIONED: u8 = 0x15;
const KEY_SWITCHES: u8 = 0x16;
const KEY_PENDING: u8 = 0x17;

/// Certificates last 60 days: ask for new credentials a week before.
const RENEW_AFTER_SECS: u64 = 53 * 24 * 3600;

/// One live-view tier: a stream of the client at one size.
#[derive(Clone, Debug, PartialEq)]
pub struct Tier {
    pub id: u32,
    /// 1 Highest, 2 High, 3 Medium, 4 Low.
    pub quality: u8,
    pub width: u16,
    pub height: u16,
    pub fps: u8,
    pub avg_kbps: u32,
    pub peak_kbps: u32,
    /// The umfula stream it comes from.
    pub stream: String,
    /// The stream is H.265 already: it goes as it is, no bitrate cap.
    pub passthrough: bool,
}

/// The guide's bitrates by picture height (average, peak in kbit/s).
pub fn bitrates(height: u16) -> (u32, u32) {
    match height {
        h if h >= 2160 => (4500, 5000),
        h if h >= 1440 => (2800, 3000),
        h if h >= 1080 => (1700, 1800),
        h if h >= 720 => (768, 800),
        _ => (180, 190),
    }
}

/// A stream as the tier table sees it: name, size, frames per second, H.265 already, measured kbit/s.
pub struct StreamFacts {
    pub name: String,
    pub size: Option<(u16, u16)>,
    pub fps: u8,
    pub h265: bool,
    pub kbps: Option<u32>,
}

/// The tiers: the main stream (High) and the smaller one (Low) when the client has it.
pub fn tiers(main: &StreamFacts, sub: Option<&StreamFacts>) -> Vec<Tier> {
    let tier = |id: u32, quality: u8, s: &StreamFacts| {
        let (w, h) = s.size.unwrap_or((1920, 1080));
        let (mut avg, mut peak) = bitrates(h);
        // Passed through: say what it really sends, so a viewer budgets for it.
        if s.h265
            && let Some(k) = s.kbps
            && k > avg
        {
            avg = k;
            peak = k + k / 10;
        }
        Tier { id, quality, width: w, height: h, fps: s.fps.clamp(1, 30), avg_kbps: avg, peak_kbps: peak, stream: s.name.clone(), passthrough: s.h265 }
    };
    let mut out = vec![tier(1, 2, main)];
    if let Some(s) = sub
        && s.size.is_none_or(|(_, h)| h < main.size.map_or(1080, |m| m.1))
    {
        out.push(tier(2, 4, s));
    }
    out
}

/// Supported Video Stream Tiers (and the WebRTC one): H.265, its payload type, a TLV per tier.
pub fn video_tiers_tlv(tiers: &[Tier]) -> Vec<u8> {
    let mut w = tlv::Writer::new();
    w.u8(1, 2).u8(2, VIDEO_PT);
    for t in tiers {
        let mut e = tlv::Writer::new();
        e.u32(1, t.id).u8(2, t.quality).u32(3, t.avg_kbps).u16(4, t.width).u16(5, t.height).u8(6, t.fps);
        w.put(3, &e.0);
    }
    w.done()
}

/// Supported Audio Stream Tiers: Opus, one tier (48 kHz as reported, 16-bit, 20 ms, mono).
pub fn audio_tiers_tlv() -> Vec<u8> {
    let mut e = tlv::Writer::new();
    e.u32(1, AUDIO_TIER).u32(2, AUDIO_BPS).u8(3, 4).u8(4, 2).u8(5, 20).u8(6, 1);
    let mut w = tlv::Writer::new();
    w.u8(1, 3).u8(2, AUDIO_PT).put(3, &e.0);
    w.done()
}

/// A stable 16-byte identifier from the client id and a label.
pub fn uuid(client: &str, label: &str) -> [u8; 16] {
    let h = Sha256::digest(format!("umfula hksv3 {client} {label}").as_bytes());
    let mut u: [u8; 16] = h[..16].try_into().unwrap();
    // Version 4 / variant bits, so it reads as a UUID.
    u[6] = u[6] & 0x0f | 0x40;
    u[8] = u[8] & 0x3f | 0x80;
    u
}

/// Camera Capabilities: version 1, one sensor (Primary, Main) with its size and one entry per tier.
pub fn capabilities_tlv(client: &str, sensor: (u16, u16), tiers: &[Tier]) -> Vec<u8> {
    let mut dims = tlv::Writer::new();
    dims.u16(1, sensor.0).u16(2, sensor.1);
    let mut cfg = tlv::Writer::new();
    cfg.put(1, &dims.0).put(2, &uuid(client, "sensor")).u8(3, 1).u8(4, 1);
    for t in tiers {
        let mut c = tlv::Writer::new();
        c.put(1, &uuid(client, &format!("tier {}", t.id)))
            .u8(2, t.quality)
            .u16(3, t.width)
            .u16(4, t.height)
            .u8(5, t.fps)
            .u32(6, t.avg_kbps)
            .u32(7, t.peak_kbps);
        cfg.put(5, &c.0);
    }
    let mut sensors = tlv::Writer::new();
    sensors.put(1, &cfg.0);
    let mut w = tlv::Writer::new();
    w.u8(1, 1).put(2, &sensors.0);
    w.done()
}

/// A little-endian 8-byte number item.
fn put_u64(w: &mut tlv::Writer, ty: u8, v: u64) {
    w.put(ty, &v.to_le_bytes());
}

/// Switches the hub writes and expects to read back.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Switches {
    pub streaming: bool,
    pub rtp_streaming: bool,
    pub motion_enabled: bool,
}

/// What the hub handed the camera to upload clips.
#[derive(Clone)]
pub struct Credentials {
    /// PKCS#8 of the key the certificate is for.
    pub key: Vec<u8>,
    pub cert: Vec<u8>,
    pub ca: Vec<u8>,
    pub camera_key: [u8; 32],
    pub key_number: u64,
    /// Ends in a slash.
    pub url: String,
    pub server_cas: Vec<Vec<u8>>,
}

/// Provisioning, kept in the client's store.
pub struct Provisioning<'a> {
    store: &'a Store,
}

impl<'a> Provisioning<'a> {
    pub fn new(store: &'a Store) -> Self {
        Self { store }
    }

    pub fn switches(&self) -> Switches {
        match self.store.get(kv::APP, KEY_SWITCHES).as_deref() {
            Some([a, b, c]) => Switches { streaming: *a != 0, rtp_streaming: *b != 0, motion_enabled: *c != 0 },
            _ => Switches { streaming: true, rtp_streaming: true, motion_enabled: true },
        }
    }

    pub fn set_switches(&self, s: Switches) -> anyhow::Result<()> {
        self.store.set(kv::APP, KEY_SWITCHES, &[s.streaming as u8, s.rtp_streaming as u8, s.motion_enabled as u8])
    }

    /// Camera Client CSR: a fresh P-256 key, its certificate request (subject `subject`) and the nonce's
    /// signature (raw r and s, 64 bytes: hubs refuse the DER form). The key waits for its certificate.
    pub fn csr(&self, nonce: &[u8], subject: &str) -> anyhow::Result<Vec<u8>> {
        anyhow::ensure!(nonce.len() == 32, "the nonce has {} bytes, not 32", nonce.len());
        let (pkcs8, csr, signature) = signing_request(nonce, subject)?;
        self.store.set(kv::APP, KEY_PENDING, &pkcs8)?;
        let mut w = tlv::Writer::new();
        w.put(1, &csr).put(2, &signature);
        Ok(w.done())
    }

    /// Camera Client Certificate: the certificate for the waiting key. Empty: the hub clears it (and the
    /// Camera Key).
    pub fn set_certificate(&self, value: &[u8]) -> anyhow::Result<()> {
        if value.is_empty() {
            self.store.remove(kv::APP, KEY_CERT);
            self.store.remove(kv::APP, KEY_CAMERA_KEY);
            return Ok(());
        }
        let items = tlv::parse(value).ok_or_else(|| anyhow::anyhow!("not TLV8"))?;
        anyhow::ensure!(tlv::get(&items, 1).is_some_and(|c| !c.is_empty()), "no certificate");
        let key = self
            .store
            .get(kv::APP, KEY_PENDING)
            .or_else(|| self.store.get(kv::APP, KEY_PRIVATE))
            .ok_or_else(|| anyhow::anyhow!("no key waits for a certificate (no CSR was asked for)"))?;
        self.store.set(kv::APP, KEY_PRIVATE, &key)?;
        self.store.remove(kv::APP, KEY_PENDING);
        self.store.set(kv::APP, KEY_CERT, value)?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        self.store.set(kv::APP, KEY_PROVISIONED, &now.to_le_bytes())
    }

    /// The certificate as the hub wrote it (empty when there is none).
    pub fn certificate(&self) -> Vec<u8> {
        self.store.get(kv::APP, KEY_CERT).unwrap_or_default()
    }

    /// Camera Key: 32 bytes and its number.
    pub fn set_camera_key(&self, value: &[u8]) -> anyhow::Result<u64> {
        let items = tlv::parse(value).ok_or_else(|| anyhow::anyhow!("not TLV8"))?;
        let key = tlv::get(&items, 1).filter(|k| k.len() == 32).ok_or_else(|| anyhow::anyhow!("no 32-byte key"))?;
        let number = tlv::get_uint(&items, 2).ok_or_else(|| anyhow::anyhow!("no key number"))?;
        let mut v = key.to_vec();
        v.extend(number.to_le_bytes());
        self.store.set(kv::APP, KEY_CAMERA_KEY, &v)?;
        Ok(number)
    }

    pub fn camera_key(&self) -> Option<([u8; 32], u64)> {
        let v = self.store.get(kv::APP, KEY_CAMERA_KEY)?;
        (v.len() == 40).then(|| (v[..32].try_into().unwrap(), u64::from_le_bytes(v[32..].try_into().unwrap())))
    }

    /// Camera Key ID: the key's number, or empty.
    pub fn key_id_tlv(&self) -> Vec<u8> {
        match self.camera_key() {
            Some((_, n)) => {
                let mut w = tlv::Writer::new();
                put_u64(&mut w, 1, n);
                w.done()
            }
            None => Vec::new(),
        }
    }

    /// Camera Recording Publishing Point. Empty clears it.
    pub fn set_publishing_point(&self, value: &[u8]) -> anyhow::Result<()> {
        if value.is_empty() {
            self.store.remove(kv::APP, KEY_POINT);
            return Ok(());
        }
        let (url, _) = parse_point(value)?;
        anyhow::ensure!(url.starts_with("https://") && url.ends_with('/'), "the publishing point {url:?} is not an https URL ending in /");
        self.store.set(kv::APP, KEY_POINT, value)
    }

    pub fn publishing_point(&self) -> Vec<u8> {
        self.store.get(kv::APP, KEY_POINT).unwrap_or_default()
    }

    /// Camera Client Certificate Status: Needs Update when something is missing or the certificate is
    /// in its last week.
    pub fn needs_update(&self) -> bool {
        if self.credentials().is_none() {
            return true;
        }
        let at = self.store.get(kv::APP, KEY_PROVISIONED).and_then(|v| v.try_into().ok()).map(u64::from_le_bytes).unwrap_or(0);
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        now.saturating_sub(at) > RENEW_AFTER_SECS
    }

    pub fn status_tlv(&self) -> Vec<u8> {
        let mut w = tlv::Writer::new();
        w.u8(1, self.needs_update() as u8);
        w.done()
    }

    /// Everything an upload needs, when it is all there.
    pub fn credentials(&self) -> Option<Credentials> {
        let key = self.store.get(kv::APP, KEY_PRIVATE)?;
        let cert = tlv::parse(&self.store.get(kv::APP, KEY_CERT)?)?;
        let (camera_key, key_number) = self.camera_key()?;
        let (url, server_cas) = parse_point(&self.store.get(kv::APP, KEY_POINT)?).ok()?;
        Some(Credentials {
            key,
            cert: tlv::get(&cert, 1)?.to_vec(),
            ca: tlv::get(&cert, 2).unwrap_or_default().to_vec(),
            camera_key,
            key_number,
            url,
            server_cas,
        })
    }

    /// The next clip folder number. It only ever climbs (the service refuses a folder number again).
    pub fn next_folder(&self) -> u64 {
        let n = self.store.get(kv::APP, KEY_FOLDER).and_then(|v| v.try_into().ok()).map(u64::from_le_bytes).unwrap_or(0) + 1;
        let _ = self.store.set(kv::APP, KEY_FOLDER, &n.to_le_bytes());
        n
    }

    /// Unpaired: the hub's credentials go.
    pub fn clear(&self) {
        for k in [KEY_PRIVATE, KEY_PENDING, KEY_CERT, KEY_CAMERA_KEY, KEY_POINT, KEY_PROVISIONED] {
            self.store.remove(kv::APP, k);
        }
    }
}

/// The publishing point's URL and its server CA certificates (DER).
fn parse_point(value: &[u8]) -> anyhow::Result<(String, Vec<Vec<u8>>)> {
    let items = tlv::parse(value).ok_or_else(|| anyhow::anyhow!("not TLV8"))?;
    let url = tlv::get(&items, 1).and_then(|u| std::str::from_utf8(u).ok()).ok_or_else(|| anyhow::anyhow!("no URL"))?.to_string();
    let cas = items
        .iter()
        .filter(|(t, _)| *t == 2)
        .filter_map(|(_, v)| tlv::parse(v).and_then(|c| tlv::get(&c, 1).map(<[u8]>::to_vec)))
        .collect();
    Ok((url, cas))
}

// --- DER, for the certificate request ---

fn der(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut o = vec![tag];
    let n = content.len();
    if n < 0x80 {
        o.push(n as u8);
    } else {
        let bytes: Vec<u8> = n.to_be_bytes().into_iter().skip_while(|b| *b == 0).collect();
        o.push(0x80 | bytes.len() as u8);
        o.extend(bytes);
    }
    o.extend(content);
    o
}

fn seq(parts: &[&[u8]]) -> Vec<u8> {
    der(0x30, &parts.concat())
}

/// A P-256 key (PKCS#8), the RFC 2986 request for it (subject = one common name, signed ECDSA SHA-256)
/// and the nonce's signature in the fixed 64-byte form.
pub fn signing_request(nonce: &[u8], subject: &str) -> anyhow::Result<(Vec<u8>, Vec<u8>, Vec<u8>)> {
    let rng = SystemRandom::new();
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).map_err(|_| anyhow::anyhow!("key generation failed"))?;
    let asn1 = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref(), &rng).map_err(|_| anyhow::anyhow!("key"))?;
    let fixed = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng).map_err(|_| anyhow::anyhow!("key"))?;
    // SubjectPublicKeyInfo: id-ecPublicKey, prime256v1, the uncompressed point.
    let algorithm = seq(&[&[0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01], &[0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07]]);
    let mut point = vec![0];
    point.extend(asn1.public_key().as_ref());
    let spki = seq(&[&algorithm, &der(0x03, &point)]);
    let cn = seq(&[&[0x06, 0x03, 0x55, 0x04, 0x03], &der(0x0c, subject.as_bytes())]);
    let name = seq(&[&der(0x31, &cn)]);
    let info = seq(&[&[0x02, 0x01, 0x00], &name, &spki, &[0xa0, 0x00]]);
    let sig = asn1.sign(&rng, &info).map_err(|_| anyhow::anyhow!("signing failed"))?;
    let mut bits = vec![0];
    bits.extend(sig.as_ref());
    let csr = seq(&[&info, &seq(&[&[0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02]]), &der(0x03, &bits)]);
    let nonce_sig = fixed.sign(&rng, nonce).map_err(|_| anyhow::anyhow!("signing failed"))?;
    Ok((pkcs8.as_ref().to_vec(), csr, nonce_sig.as_ref().to_vec()))
}

// --- Clip encryption ---

type Aes256Gcm16 = AesGcm<Aes256, aes_gcm::aead::consts::U16>;

/// A clip's content key: HKDF-SHA-256 of the Camera Key (empty salt, info "HomeKit 1.0 CMAF Content"), and
/// its identifier (the key number shifted 16 bits up, 0x4000 in the low bits), as playlists name it.
pub struct ContentKey {
    pub key: [u8; 32],
    pub identifier: String,
}

pub fn content_key(camera_key: &[u8; 32], key_number: u64) -> ContentKey {
    let mut key = [0u8; 32];
    Hkdf::<Sha256>::new(None, camera_key).expand(b"HomeKit 1.0 CMAF Content", &mut key).expect("32 bytes fit");
    ContentKey { key, identifier: format!("{:x}", (key_number << 16) | 0x4000) }
}

impl ContentKey {
    /// `METHOD=AES-256-GCM,URI="hksv3:<identifier>.key"`
    pub fn attributes(&self) -> String {
        format!("METHOD=AES-256-GCM,URI=\"hksv3:{}.key\"", self.identifier)
    }

    /// (IV, ciphertext, tag) with a fresh 16-byte IV and no additional data.
    fn seal_parts(&self, plain: &[u8], iv: [u8; 16]) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let cipher = Aes256Gcm16::new_from_slice(&self.key).expect("32-byte key");
        let mut out = cipher.encrypt(Nonce::from_slice(&iv), plain).expect("sealing");
        let tag = out.split_off(out.len() - 16);
        (iv.to_vec(), out, tag)
    }

    /// A sealed segment: IV, ciphertext, tag.
    pub fn seal(&self, plain: &[u8]) -> Vec<u8> {
        let (iv, ct, tag) = self.seal_parts(plain, rand::random());
        [iv, ct, tag].concat()
    }

    /// The multivariant playlist's date line value: base64 of a JSON object with the sealed ISO 8601 start.
    pub fn sealed_start(&self, start: SystemTime) -> String {
        let iso = iso8601(start);
        let (iv, ct, tag) = self.seal_parts(iso.as_bytes(), rand::random());
        let b = |x: &[u8]| base64::engine::general_purpose::STANDARD.encode(x);
        let json = format!(r#"{{"method":"AES-256-GCM","iv":"{}","ciphertext":"{}","tag":"{}","kid":"{}"}}"#, b(&iv), b(&ct), b(&tag), self.identifier);
        b(json.as_bytes())
    }
}

/// `2026-01-15T18:30:05.321Z`
pub fn iso8601(t: SystemTime) -> String {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = d.as_secs() as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Civil from days (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z", rem / 3600, rem % 3600 / 60, rem % 60, d.subsec_millis())
}

/// 64-bit NTP time (seconds since 1900 above, fraction below).
pub fn ntp(t: SystemTime) -> u64 {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    ((d.as_secs() + 2_208_988_800) << 32) | (((d.subsec_nanos() as u64) << 32) / 1_000_000_000)
}

pub fn from_ntp(n: u64) -> SystemTime {
    let secs = (n >> 32).saturating_sub(2_208_988_800);
    let nanos = (((n & 0xFFFF_FFFF) * 1_000_000_000 + (1 << 31)) >> 32).min(999_999_999);
    UNIX_EPOCH + std::time::Duration::new(secs, nanos as u32)
}

/// Buffer Upload Command.
#[derive(Debug, PartialEq)]
pub struct UploadCommand {
    pub session: u64,
    /// 1 Start, 2 StartAndStop, 3 Stop.
    pub command: u8,
    pub start: Option<u64>,
    pub stop: Option<u64>,
    /// 1 Pause, 2 Finalize.
    pub stop_action: Option<u8>,
}

pub fn parse_upload(value: &[u8]) -> Option<UploadCommand> {
    let items = tlv::parse(value)?;
    Some(UploadCommand {
        session: tlv::get_uint(&items, 1)?,
        command: tlv::get_u8(&items, 2)?,
        start: tlv::get_uint(&items, 3),
        stop: tlv::get_uint(&items, 4),
        stop_action: tlv::get_u8(&items, 5),
    })
}

/// Buffer Activity Command: (start NTP, duration ms, should record).
pub fn parse_activity(value: &[u8]) -> Option<(u64, u64, bool)> {
    let items = tlv::parse(value)?;
    Some((tlv::get_uint(&items, 1)?, tlv::get_uint(&items, 2)?, tlv::get_u8(&items, 3)? == 1))
}

/// Clip ID response.
pub fn clip_id_tlv(id: u64) -> Vec<u8> {
    let mut w = tlv::Writer::new();
    put_u64(&mut w, 1, id);
    w.done()
}

/// RTP Streaming Control: session id, command (1 End, 2 Start), video tier, controller video SSRC,
/// audio tier, controller audio SSRC.
#[derive(Debug, PartialEq)]
pub struct Control {
    pub session: Vec<u8>,
    pub command: u8,
    pub video_tier: Option<u32>,
    pub video_ssrc: Option<u32>,
    pub audio_tier: Option<u32>,
    pub audio_ssrc: Option<u32>,
}

pub fn parse_control(value: &[u8]) -> Option<Control> {
    let items = tlv::parse(value)?;
    Some(Control {
        session: tlv::get(&items, 1)?.to_vec(),
        command: tlv::get_u8(&items, 2)?,
        video_tier: tlv::get_uint(&items, 3).map(|v| v as u32),
        video_ssrc: tlv::get_uint(&items, 4).map(|v| v as u32),
        audio_tier: tlv::get_uint(&items, 5).map(|v| v as u32),
        audio_ssrc: tlv::get_uint(&items, 6).map(|v| v as u32),
    })
}

/// RTP Streaming Control's answer: 0 Success, 1 Unknown Session Identifier, 2 No Such Stream, 3 Busy, 4 Error.
pub fn control_answer(session: &[u8], status: u8) -> Vec<u8> {
    let mut w = tlv::Writer::new();
    w.put(1, session).u8(2, status);
    w.done()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_key_and_sealing_round_trip() {
        let ck = content_key(&[7u8; 32], 0x3a94_c1f0_7be2);
        assert_eq!(ck.identifier, "3a94c1f07be24000");
        assert_eq!(ck.attributes(), "METHOD=AES-256-GCM,URI=\"hksv3:3a94c1f07be24000.key\"");
        // HKDF-SHA-256 with an empty salt and the content info (checked against Python's cryptography).
        let mut expect = [0u8; 32];
        Hkdf::<Sha256>::new(Some(&[]), &[7u8; 32]).expand(b"HomeKit 1.0 CMAF Content", &mut expect).unwrap();
        assert_eq!(ck.key, expect, "no salt = an empty salt");
        let sealed = ck.seal(b"segment bytes");
        assert_eq!(sealed.len(), 16 + 13 + 16);
        let cipher = Aes256Gcm16::new_from_slice(&ck.key).unwrap();
        let plain = cipher.decrypt(Nonce::from_slice(&sealed[..16]), &sealed[16..]).unwrap();
        assert_eq!(plain, b"segment bytes");
    }

    /// AES-256-GCM with a 16-byte IV against Python's `cryptography` (AESGCM takes any IV length):
    /// key 0x11 x 32, IV 0x22 x 16, plaintext "HKSV3", no additional data.
    #[test]
    fn gcm_with_a_16_byte_iv_matches_a_reference() {
        let ck = ContentKey { key: [0x11; 32], identifier: String::new() };
        let (_, ct, tag) = ck.seal_parts(b"HKSV3", [0x22; 16]);
        assert_eq!(hex(&ct), "54f84279ad");
        assert_eq!(hex(&tag), "e07d833af62fa2ba4331634dbc39fe56");
    }

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    #[test]
    fn iso_and_ntp_times() {
        let t = UNIX_EPOCH + std::time::Duration::from_millis(1_768_501_805_321);
        assert_eq!(iso8601(t), "2026-01-15T18:30:05.321Z");
        let n = ntp(t);
        assert_eq!(n >> 32, 1_768_501_805 + 2_208_988_800);
        let back = from_ntp(n).duration_since(UNIX_EPOCH).unwrap().as_millis();
        assert_eq!(back, 1_768_501_805_321);
        assert_eq!(iso8601(UNIX_EPOCH + std::time::Duration::from_secs(951_782_400)), "2000-02-29T00:00:00.000Z");
    }

    #[test]
    fn the_signing_request_verifies() {
        let nonce = [5u8; 32];
        let (pkcs8, csr, sig) = signing_request(&nonce, "AA:BB:CC:DD:EE:FF").unwrap();
        assert_eq!(sig.len(), 64, "raw r and s");
        let rng = SystemRandom::new();
        let kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &pkcs8, &rng).unwrap();
        let public = ring::signature::UnparsedPublicKey::new(&ring::signature::ECDSA_P256_SHA256_FIXED, kp.public_key().as_ref());
        public.verify(&nonce, &sig).expect("the nonce signature verifies");
        // The request: SEQUENCE { info, algorithm, BIT STRING }, and its signature verifies over the info.
        assert_eq!(csr[0], 0x30);
        let (info, rest) = der_take(&csr[der_header(&csr).0..]).unwrap();
        let (alg, rest) = der_take(rest).unwrap();
        let (bits, _) = der_take(rest).unwrap();
        assert!(alg.ends_with(&[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02]));
        let sig_der = &bits[der_header(bits).0 + 1..];
        let public_asn1 = ring::signature::UnparsedPublicKey::new(&ring::signature::ECDSA_P256_SHA256_ASN1, kp.public_key().as_ref());
        public_asn1.verify(info, sig_der).expect("the request's signature verifies");
        assert!(info.windows(17).any(|w| w == b"AA:BB:CC:DD:EE:FF"));
    }

    /// (header length, content length) of a DER item.
    fn der_header(b: &[u8]) -> (usize, usize) {
        if b[1] < 0x80 {
            (2, b[1] as usize)
        } else {
            let n = (b[1] & 0x7f) as usize;
            (2 + n, b[2..2 + n].iter().fold(0, |a, x| a << 8 | *x as usize))
        }
    }

    /// One whole DER item and what follows it.
    fn der_take(b: &[u8]) -> Option<(&[u8], &[u8])> {
        let (h, n) = der_header(b);
        Some((b.get(..h + n)?, b.get(h + n..)?))
    }

    #[test]
    fn tiers_follow_the_guide() {
        let main = StreamFacts { name: "cam".into(), size: Some((2560, 1440)), fps: 25, h265: false, kbps: Some(2500) };
        let sub = StreamFacts { name: "cam_sub".into(), size: Some((640, 360)), fps: 25, h265: false, kbps: Some(400) };
        let t = tiers(&main, Some(&sub));
        assert_eq!(t.len(), 2);
        assert_eq!((t[0].quality, t[0].avg_kbps, t[0].peak_kbps), (2, 2800, 3000));
        assert_eq!((t[1].id, t[1].quality, t[1].avg_kbps), (2, 4, 180));
        // An H.265 camera passes through: its own rate is stated when higher.
        let h265 = StreamFacts { h265: true, kbps: Some(4000), ..main };
        let t = tiers(&h265, None);
        assert_eq!((t[0].avg_kbps, t[0].peak_kbps, t[0].passthrough), (4000, 4400, true));
        let v = video_tiers_tlv(&t);
        let items = tlv::parse(&v).unwrap();
        assert_eq!(tlv::get_u8(&items, 1), Some(2), "H.265");
        assert_eq!(tlv::get_u8(&items, 2), Some(VIDEO_PT));
        let tier = tlv::parse(tlv::get(&items, 3).unwrap()).unwrap();
        assert_eq!(tlv::get_uint(&tier, 4), Some(2560));
        let a = tlv::parse(&audio_tiers_tlv()).unwrap();
        assert_eq!(tlv::get_u8(&a, 1), Some(3), "Opus");
    }

    #[test]
    fn commands_parse() {
        let mut w = tlv::Writer::new();
        w.put(1, &77u64.to_le_bytes()).u8(2, 1).put(3, &0x1234_5678_9abc_def0u64.to_le_bytes());
        assert_eq!(parse_upload(&w.0), Some(UploadCommand { session: 77, command: 1, start: Some(0x1234_5678_9abc_def0), stop: None, stop_action: None }));
        let mut c = tlv::Writer::new();
        c.put(1, &[9; 16]).u8(2, 2).u32(3, 1).u32(4, 0xAABBCCDD).u32(5, 1).u32(6, 5);
        let ctl = parse_control(&c.0).unwrap();
        assert_eq!((ctl.command, ctl.video_tier, ctl.video_ssrc, ctl.audio_ssrc), (2, Some(1), Some(0xAABBCCDD), Some(5)));
        let mut a = tlv::Writer::new();
        a.put(1, &10u64.to_le_bytes()).put(2, &4000u64.to_le_bytes()).u8(3, 1);
        assert_eq!(parse_activity(&a.0), Some((10, 4000, true)));
    }
}
