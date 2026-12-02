//! Pair setup, pair verify and the pairing list: how a controller proves it
//! knows the setup code, how it later proves it is a paired controller, and
//! the encryption both sides switch to afterwards.

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use ed25519_dalek::{Signature, SigningKey, VerifyingKey};
use hkdf::Hkdf;
use sha2::Sha512;

use super::kv::{Pairing, Store};
use super::{srp, tlv};

// TLV types of the pairing messages.
const T_METHOD: u8 = 0;
const T_IDENTIFIER: u8 = 1;
const T_SALT: u8 = 2;
const T_PUBLIC_KEY: u8 = 3;
const T_PROOF: u8 = 4;
const T_ENCRYPTED: u8 = 5;
const T_STATE: u8 = 6;
const T_ERROR: u8 = 7;
const T_SIGNATURE: u8 = 10;
const T_PERMISSIONS: u8 = 11;
const T_SEPARATOR: u8 = 0xFF;

const E_UNKNOWN: u8 = 1;
const E_AUTHENTICATION: u8 = 2;
const E_MAX_PEERS: u8 = 4;
const E_MAX_TRIES: u8 = 5;
const E_UNAVAILABLE: u8 = 6;

/// Wrong setup codes accepted before pair setup is refused for good (until
/// the client is added again), as HomeKit requires.
const MAX_TRIES: u8 = 100;

pub fn hkdf(key: &[u8], salt: &str, info: &str) -> [u8; 32] {
    let mut out = [0u8; 32];
    Hkdf::<Sha512>::new(Some(salt.as_bytes()), key).expand(info.as_bytes(), &mut out).expect("32 bytes fit");
    out
}

fn nonce(label: &[u8; 8]) -> Nonce {
    let mut n = [0u8; 12];
    n[4..].copy_from_slice(label);
    Nonce::from(n)
}

fn seal(key: &[u8; 32], label: &[u8; 8], plain: &[u8]) -> Vec<u8> {
    ChaCha20Poly1305::new(Key::from_slice(key)).encrypt(&nonce(label), plain).expect("sealing")
}

fn open(key: &[u8; 32], label: &[u8; 8], sealed: &[u8]) -> Option<Vec<u8>> {
    ChaCha20Poly1305::new(Key::from_slice(key)).decrypt(&nonce(label), sealed).ok()
}

fn error(state: u8, code: u8) -> Vec<u8> {
    let mut w = tlv::Writer::new();
    w.u8(T_STATE, state).u8(T_ERROR, code);
    w.done()
}

/// Who this accessory is.
#[derive(Clone)]
pub struct Identity {
    /// `19:CD:00:99:D6:35`, also the pairing identifier.
    pub device_id: String,
    key: SigningKey,
}

impl Identity {
    pub fn load(store: &Store) -> anyhow::Result<Self> {
        Ok(Self { device_id: store.device_id()?, key: SigningKey::from_bytes(&store.secret_key()?) })
    }

    fn public(&self) -> [u8; 32] {
        self.key.verifying_key().to_bytes()
    }

    fn sign(&self, msg: &[u8]) -> [u8; 64] {
        use ed25519_dalek::Signer;
        self.key.sign(msg).to_bytes()
    }
}

fn verify(key: &[u8], msg: &[u8], sig: &[u8]) -> bool {
    let (Ok(key), Ok(sig)) = (<[u8; 32]>::try_from(key), <[u8; 64]>::try_from(sig)) else { return false };
    let Ok(key) = VerifyingKey::from_bytes(&key) else { return false };
    use ed25519_dalek::Verifier;
    key.verify(msg, &Signature::from_bytes(&sig)).is_ok()
}

/// One connection's pair setup.
#[derive(Default)]
pub enum PairSetup {
    #[default]
    Idle,
    Started(Box<srp::Server>),
    Proven([u8; 64]),
}

impl PairSetup {
    /// Answers one `/pair-setup` message. True in the result when the
    /// accessory has just been paired.
    pub fn handle(&mut self, body: &[u8], store: &Store, id: &Identity) -> (Vec<u8>, bool) {
        let Some(items) = tlv::parse(body) else { return (error(2, E_UNKNOWN), false) };
        let state = tlv::get_u8(&items, T_STATE).unwrap_or(0);
        match (state, std::mem::take(self)) {
            (1, _) => {
                if store.is_paired() {
                    return (error(2, E_UNAVAILABLE), false);
                }
                if store.failed_attempts() >= MAX_TRIES {
                    return (error(2, E_MAX_TRIES), false);
                }
                let Some((salt, verifier)) = store.setup() else { return (error(2, E_UNKNOWN), false) };
                let secret: [u8; 32] = rand::random();
                let server = srp::Server::new(&salt, &verifier, &secret);
                let mut w = tlv::Writer::new();
                w.u8(T_STATE, 2).put(T_PUBLIC_KEY, &server.public).put(T_SALT, &salt);
                *self = PairSetup::Started(Box::new(server));
                (w.done(), false)
            }
            (3, PairSetup::Started(server)) => {
                let (Some(a), Some(m1)) = (tlv::get(&items, T_PUBLIC_KEY), tlv::get(&items, T_PROOF)) else {
                    return (error(4, E_UNKNOWN), false);
                };
                let Some((key, m2)) = server.verify(a, m1) else {
                    store.set_failed_attempts(store.failed_attempts().saturating_add(1));
                    return (error(4, E_AUTHENTICATION), false);
                };
                store.set_failed_attempts(0);
                let mut w = tlv::Writer::new();
                w.u8(T_STATE, 4).put(T_PROOF, &m2);
                *self = PairSetup::Proven(key);
                (w.done(), false)
            }
            (5, PairSetup::Proven(key)) => {
                let enc = hkdf(&key, "Pair-Setup-Encrypt-Salt", "Pair-Setup-Encrypt-Info");
                let Some(plain) = tlv::get(&items, T_ENCRYPTED).and_then(|e| open(&enc, b"PS-Msg05", e)) else {
                    return (error(6, E_AUTHENTICATION), false);
                };
                let Some(sub) = tlv::parse(&plain) else { return (error(6, E_UNKNOWN), false) };
                let (Some(cid), Some(ckey), Some(sig)) =
                    (tlv::get(&sub, T_IDENTIFIER), tlv::get(&sub, T_PUBLIC_KEY), tlv::get(&sub, T_SIGNATURE))
                else {
                    return (error(6, E_UNKNOWN), false);
                };
                let mut info = hkdf(&key, "Pair-Setup-Controller-Sign-Salt", "Pair-Setup-Controller-Sign-Info").to_vec();
                info.extend(cid);
                info.extend(ckey);
                if !verify(ckey, &info, sig) {
                    return (error(6, E_AUTHENTICATION), false);
                }
                let Ok(ckey) = <[u8; 32]>::try_from(ckey) else { return (error(6, E_UNKNOWN), false) };
                if store.save_pairing(&Pairing { id: cid.to_vec(), key: ckey, admin: true }).is_err() {
                    return (error(6, E_MAX_PEERS), false);
                }
                let mut info = hkdf(&key, "Pair-Setup-Accessory-Sign-Salt", "Pair-Setup-Accessory-Sign-Info").to_vec();
                info.extend(id.device_id.as_bytes());
                info.extend(id.public());
                let mut sub = tlv::Writer::new();
                sub.put(T_IDENTIFIER, id.device_id.as_bytes()).put(T_PUBLIC_KEY, &id.public()).put(T_SIGNATURE, &id.sign(&info));
                let mut w = tlv::Writer::new();
                w.u8(T_STATE, 6).put(T_ENCRYPTED, &seal(&enc, b"PS-Msg06", &sub.0));
                (w.done(), true)
            }
            (s, _) => (error(s.saturating_add(1), E_UNKNOWN), false),
        }
    }
}

/// A controller that has proven itself on this connection.
pub struct Verified {
    pub controller: Pairing,
    /// The shared secret the session keys come from.
    pub shared: [u8; 32],
}

/// One connection's pair verify.
#[derive(Default)]
pub enum PairVerify {
    #[default]
    Idle,
    Started { shared: [u8; 32], ours: [u8; 32], theirs: [u8; 32] },
}

impl PairVerify {
    pub fn handle(&mut self, body: &[u8], store: &Store, id: &Identity) -> (Vec<u8>, Option<Verified>) {
        let Some(items) = tlv::parse(body) else { return (error(2, E_UNKNOWN), None) };
        match (tlv::get_u8(&items, T_STATE).unwrap_or(0), std::mem::take(self)) {
            (1, _) => {
                let Some(theirs) = tlv::get(&items, T_PUBLIC_KEY).and_then(|k| <[u8; 32]>::try_from(k).ok()) else {
                    return (error(2, E_UNKNOWN), None);
                };
                let secret = x25519_dalek::StaticSecret::from(rand::random::<[u8; 32]>());
                let ours = x25519_dalek::PublicKey::from(&secret).to_bytes();
                let shared = secret.diffie_hellman(&x25519_dalek::PublicKey::from(theirs)).to_bytes();
                let mut info = ours.to_vec();
                info.extend(id.device_id.as_bytes());
                info.extend(theirs);
                let mut sub = tlv::Writer::new();
                sub.put(T_IDENTIFIER, id.device_id.as_bytes()).put(T_SIGNATURE, &id.sign(&info));
                let enc = hkdf(&shared, "Pair-Verify-Encrypt-Salt", "Pair-Verify-Encrypt-Info");
                let mut w = tlv::Writer::new();
                w.u8(T_STATE, 2).put(T_PUBLIC_KEY, &ours).put(T_ENCRYPTED, &seal(&enc, b"PV-Msg02", &sub.0));
                *self = PairVerify::Started { shared, ours, theirs };
                (w.done(), None)
            }
            (3, PairVerify::Started { shared, ours, theirs }) => {
                let enc = hkdf(&shared, "Pair-Verify-Encrypt-Salt", "Pair-Verify-Encrypt-Info");
                let Some(plain) = tlv::get(&items, T_ENCRYPTED).and_then(|e| open(&enc, b"PV-Msg03", e)) else {
                    return (error(4, E_AUTHENTICATION), None);
                };
                let Some(sub) = tlv::parse(&plain) else { return (error(4, E_UNKNOWN), None) };
                let (Some(cid), Some(sig)) = (tlv::get(&sub, T_IDENTIFIER), tlv::get(&sub, T_SIGNATURE)) else {
                    return (error(4, E_UNKNOWN), None);
                };
                let Some(controller) = store.find_pairing(cid) else { return (error(4, E_AUTHENTICATION), None) };
                let mut info = theirs.to_vec();
                info.extend(cid);
                info.extend(ours);
                if !verify(&controller.key, &info, sig) {
                    return (error(4, E_AUTHENTICATION), None);
                }
                let mut w = tlv::Writer::new();
                w.u8(T_STATE, 4);
                (w.done(), Some(Verified { controller, shared }))
            }
            (s, _) => (error(s.saturating_add(1), E_UNKNOWN), None),
        }
    }
}

/// What a `/pairings` request changed.
#[derive(Default, PartialEq, Debug)]
pub struct PairingsChange {
    /// Controllers whose connections must be closed.
    pub removed: Vec<Vec<u8>>,
    /// The last admin went: the accessory is unpaired.
    pub unpaired: bool,
}

/// Add, remove and list pairings; for admin controllers only.
pub fn pairings(body: &[u8], store: &Store, by: &Pairing) -> (Vec<u8>, PairingsChange) {
    let mut change = PairingsChange::default();
    let Some(items) = tlv::parse(body) else { return (error(2, E_UNKNOWN), change) };
    if !store.find_pairing(&by.id).is_some_and(|p| p.admin) {
        return (error(2, E_AUTHENTICATION), change);
    }
    let mut w = tlv::Writer::new();
    w.u8(T_STATE, 2);
    match tlv::get_u8(&items, T_METHOD) {
        Some(3) => {
            let (Some(cid), Some(key)) =
                (tlv::get(&items, T_IDENTIFIER), tlv::get(&items, T_PUBLIC_KEY).and_then(|k| <[u8; 32]>::try_from(k).ok()))
            else {
                return (error(2, E_UNKNOWN), change);
            };
            let admin = tlv::get_u8(&items, T_PERMISSIONS).unwrap_or(0) & 1 == 1;
            // A known identifier keeps its key: only the permissions change.
            if store.find_pairing(cid).is_some_and(|p| p.key != key) {
                return (error(2, E_UNKNOWN), change);
            }
            if store.save_pairing(&Pairing { id: cid.to_vec(), key, admin }).is_err() {
                return (error(2, E_MAX_PEERS), change);
            }
        }
        Some(4) => {
            let Some(cid) = tlv::get(&items, T_IDENTIFIER) else { return (error(2, E_UNKNOWN), change) };
            let before: Vec<Vec<u8>> = store.pairings().into_iter().map(|(_, p)| p.id).collect();
            change.unpaired = store.remove_pairing(cid);
            let after: Vec<Vec<u8>> = store.pairings().into_iter().map(|(_, p)| p.id).collect();
            change.removed = before.into_iter().filter(|id| !after.contains(id)).collect();
        }
        Some(5) => {
            for (i, (_, p)) in store.pairings().iter().enumerate() {
                if i > 0 {
                    w.sep(T_SEPARATOR);
                }
                w.put(T_IDENTIFIER, &p.id).put(T_PUBLIC_KEY, &p.key).u8(T_PERMISSIONS, p.admin as u8);
            }
        }
        _ => return (error(2, E_UNKNOWN), change),
    }
    (w.done(), change)
}

/// The encryption of a verified connection: frames of up to 1024 bytes, each
/// sealed with ChaCha20-Poly1305 under a counter, its length in the clear.
pub struct Sealer {
    cipher: ChaCha20Poly1305,
    count: u64,
}

pub const FRAME_MAX: usize = 1024;

impl Sealer {
    fn new(key: [u8; 32]) -> Self {
        Self { cipher: ChaCha20Poly1305::new(Key::from_slice(&key)), count: 0 }
    }

    /// (what we send with, what we receive with)
    pub fn pair(shared: &[u8; 32]) -> (Sealer, Sealer) {
        (
            Sealer::new(hkdf(shared, "Control-Salt", "Control-Read-Encryption-Key")),
            Sealer::new(hkdf(shared, "Control-Salt", "Control-Write-Encryption-Key")),
        )
    }

    fn next_nonce(&mut self) -> Nonce {
        let mut n = [0u8; 12];
        n[4..].copy_from_slice(&self.count.to_le_bytes());
        self.count += 1;
        Nonce::from(n)
    }

    /// Seals a whole message into frames.
    pub fn seal(&mut self, plain: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(plain.len() + plain.len() / FRAME_MAX * 18 + 18);
        for chunk in plain.chunks(FRAME_MAX) {
            let len = (chunk.len() as u16).to_le_bytes();
            let nonce = self.next_nonce();
            out.extend(len);
            out.extend(self.cipher.encrypt(&nonce, Payload { msg: chunk, aad: &len }).expect("sealing"));
        }
        out
    }

    /// Takes whole frames off the front of `buf`, appending their content to
    /// `plain`. Err when a frame does not open: the connection must close.
    pub fn open(&mut self, buf: &mut Vec<u8>, plain: &mut Vec<u8>) -> Result<(), ()> {
        loop {
            if buf.len() < 2 {
                return Ok(());
            }
            let len = u16::from_le_bytes([buf[0], buf[1]]) as usize;
            if len > FRAME_MAX {
                return Err(());
            }
            if buf.len() < 2 + len + 16 {
                return Ok(());
            }
            let nonce = self.next_nonce();
            let opened = self.cipher.decrypt(&nonce, Payload { msg: &buf[2..2 + len + 16], aad: &buf[..2] }).map_err(|_| ())?;
            plain.extend(opened);
            buf.drain(..2 + len + 16);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("umfula-pair-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    /// A whole pairing as a controller does it, then a verify, then the
    /// pairing list.
    #[test]
    fn setup_verify_and_list() {
        let dir = temp("flow");
        let store = Store::new(&dir.join("store"));
        super::super::setup::provision(&dir, &store).unwrap();
        let code = super::super::setup::read(&dir).unwrap().code;
        let id = Identity::load(&store).unwrap();
        let controller = SigningKey::from_bytes(&[9; 32]);
        let cid = b"b8ec9868-1731-4c24-822c-a0c172060d7d";

        // M1 -> M2
        let mut ps = PairSetup::default();
        let (m2, done) = ps.handle(&[T_STATE, 1, 1, T_METHOD, 1, 0], &store, &id);
        assert!(!done);
        let m2 = tlv::parse(&m2).unwrap();
        let (b, salt) = (tlv::get(&m2, T_PUBLIC_KEY).unwrap(), tlv::get(&m2, T_SALT).unwrap());
        // M3 -> M4
        let (a, proof, expect, key) = srp::client(salt, code.as_bytes(), b, &[0x44; 32]);
        let mut w = tlv::Writer::new();
        w.u8(T_STATE, 3).put(T_PUBLIC_KEY, &a).put(T_PROOF, &proof);
        let (m4, _) = ps.handle(&w.0, &store, &id);
        let m4 = tlv::parse(&m4).unwrap();
        assert_eq!(tlv::get(&m4, T_PROOF).unwrap(), expect);
        // M5 -> M6
        let enc = hkdf(&key, "Pair-Setup-Encrypt-Salt", "Pair-Setup-Encrypt-Info");
        let mut info = hkdf(&key, "Pair-Setup-Controller-Sign-Salt", "Pair-Setup-Controller-Sign-Info").to_vec();
        info.extend(cid);
        info.extend(controller.verifying_key().to_bytes());
        use ed25519_dalek::Signer;
        let mut sub = tlv::Writer::new();
        sub.put(T_IDENTIFIER, cid).put(T_PUBLIC_KEY, &controller.verifying_key().to_bytes()).put(T_SIGNATURE, &controller.sign(&info).to_bytes());
        let mut w = tlv::Writer::new();
        w.u8(T_STATE, 5).put(T_ENCRYPTED, &seal(&enc, b"PS-Msg05", &sub.0));
        let (m6, done) = ps.handle(&w.0, &store, &id);
        assert!(done);
        let m6 = tlv::parse(&m6).unwrap();
        let acc = tlv::parse(&open(&enc, b"PS-Msg06", tlv::get(&m6, T_ENCRYPTED).unwrap()).unwrap()).unwrap();
        assert_eq!(tlv::get(&acc, T_IDENTIFIER).unwrap(), id.device_id.as_bytes());
        let mut info = hkdf(&key, "Pair-Setup-Accessory-Sign-Salt", "Pair-Setup-Accessory-Sign-Info").to_vec();
        info.extend(id.device_id.as_bytes());
        info.extend(tlv::get(&acc, T_PUBLIC_KEY).unwrap());
        assert!(verify(tlv::get(&acc, T_PUBLIC_KEY).unwrap(), &info, tlv::get(&acc, T_SIGNATURE).unwrap()));
        assert!(store.is_paired());

        // A second pair setup is refused.
        let (again, _) = PairSetup::default().handle(&[T_STATE, 1, 1], &store, &id);
        assert_eq!(tlv::get_u8(&tlv::parse(&again).unwrap(), T_ERROR), Some(E_UNAVAILABLE));

        // Pair verify.
        let secret = x25519_dalek::StaticSecret::from([5u8; 32]);
        let cpub = x25519_dalek::PublicKey::from(&secret).to_bytes();
        let mut pv = PairVerify::default();
        let mut w = tlv::Writer::new();
        w.u8(T_STATE, 1).put(T_PUBLIC_KEY, &cpub);
        let (v2, none) = pv.handle(&w.0, &store, &id);
        assert!(none.is_none());
        let v2 = tlv::parse(&v2).unwrap();
        let apub: [u8; 32] = tlv::get(&v2, T_PUBLIC_KEY).unwrap().try_into().unwrap();
        let shared = secret.diffie_hellman(&x25519_dalek::PublicKey::from(apub)).to_bytes();
        let enc = hkdf(&shared, "Pair-Verify-Encrypt-Salt", "Pair-Verify-Encrypt-Info");
        assert!(open(&enc, b"PV-Msg02", tlv::get(&v2, T_ENCRYPTED).unwrap()).is_some());
        let mut info = cpub.to_vec();
        info.extend(cid);
        info.extend(apub);
        let mut sub = tlv::Writer::new();
        sub.put(T_IDENTIFIER, cid).put(T_SIGNATURE, &controller.sign(&info).to_bytes());
        let mut w = tlv::Writer::new();
        w.u8(T_STATE, 3).put(T_ENCRYPTED, &seal(&enc, b"PV-Msg03", &sub.0));
        let (v4, verified) = pv.handle(&w.0, &store, &id);
        assert_eq!(tlv::get_u8(&tlv::parse(&v4).unwrap(), T_ERROR), None);
        let verified = verified.expect("verified");
        assert_eq!(verified.shared, shared);

        // Frames in both directions.
        let (mut acc_out, mut acc_in) = Sealer::pair(&shared);
        let mut ctl_in = Sealer::new(hkdf(&shared, "Control-Salt", "Control-Read-Encryption-Key"));
        let mut ctl_out = Sealer::new(hkdf(&shared, "Control-Salt", "Control-Write-Encryption-Key"));
        let msg: Vec<u8> = (0..3000u32).map(|i| i as u8).collect();
        let mut wire = acc_out.seal(&msg);
        let mut plain = Vec::new();
        // Arrives in two pieces.
        let mut first = wire.drain(..1500).collect::<Vec<u8>>();
        ctl_in.open(&mut first, &mut plain).unwrap();
        first.extend(wire);
        ctl_in.open(&mut first, &mut plain).unwrap();
        assert_eq!(plain, msg);
        let mut wire = ctl_out.seal(b"GET /accessories HTTP/1.1\r\n\r\n");
        let mut plain = Vec::new();
        acc_in.open(&mut wire, &mut plain).unwrap();
        assert_eq!(plain, b"GET /accessories HTTP/1.1\r\n\r\n");
        let mut bad = vec![5, 0, 1, 2, 3, 4, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert!(acc_in.open(&mut bad, &mut plain).is_err());

        // The pairing list; adding a guest; removing the admin unpairs.
        let (list, _) = pairings(&[T_STATE, 1, 1, T_METHOD, 1, 5], &store, &verified.controller);
        let list = tlv::parse(&list).unwrap();
        assert_eq!(tlv::get(&list, T_IDENTIFIER).unwrap(), cid);
        let mut w = tlv::Writer::new();
        w.u8(T_STATE, 1).u8(T_METHOD, 3).put(T_IDENTIFIER, b"guest").put(T_PUBLIC_KEY, &[8; 32]).u8(T_PERMISSIONS, 0);
        pairings(&w.0, &store, &verified.controller);
        let guest = store.find_pairing(b"guest").unwrap();
        let (refused, _) = pairings(&[T_STATE, 1, 1, T_METHOD, 1, 5], &store, &guest);
        assert_eq!(tlv::get_u8(&tlv::parse(&refused).unwrap(), T_ERROR), Some(E_AUTHENTICATION));
        let mut w = tlv::Writer::new();
        w.u8(T_STATE, 1).u8(T_METHOD, 4).put(T_IDENTIFIER, cid);
        let (_, change) = pairings(&w.0, &store, &verified.controller);
        assert!(change.unpaired);
        assert_eq!(change.removed.len(), 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_wrong_code_counts_and_is_refused() {
        let dir = temp("wrong");
        let store = Store::new(&dir.join("store"));
        super::super::setup::provision(&dir, &store).unwrap();
        let id = Identity::load(&store).unwrap();
        let mut ps = PairSetup::default();
        let (m2, _) = ps.handle(&[T_STATE, 1, 1], &store, &id);
        let m2 = tlv::parse(&m2).unwrap();
        let (a, proof, ..) = srp::client(tlv::get(&m2, T_SALT).unwrap(), b"000-00-001", tlv::get(&m2, T_PUBLIC_KEY).unwrap(), &[1; 32]);
        let mut w = tlv::Writer::new();
        w.u8(T_STATE, 3).put(T_PUBLIC_KEY, &a).put(T_PROOF, &proof);
        let (m4, _) = ps.handle(&w.0, &store, &id);
        assert_eq!(tlv::get_u8(&tlv::parse(&m4).unwrap(), T_ERROR), Some(E_AUTHENTICATION));
        assert_eq!(store.failed_attempts(), 1);
        assert!(!store.is_paired());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
