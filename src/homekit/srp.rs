//! SRP-6a as HomeKit pair setup uses it: the 3072-bit group of RFC 5054,
//! g = 5, SHA-512, user name "Pair-Setup". The padding rules follow Apple's
//! HomeKit ADK (where they differ between implementations, a pairing fails
//! about once in 256 tries, so they matter).

use num_bigint::BigUint;
use sha2::{Digest, Sha512};

const N_HEX: &str = "FFFFFFFFFFFFFFFFC90FDAA22168C234C4C6628B80DC1CD129024E088A67CC74020BBEA63B139B22514A08798E3404DDEF9519B3CD3A431B302B0A6DF25F14374FE1356D6D51C245E485B576625E7EC6F44C42E9A637ED6B0BFF5CB6F406B7EDEE386BFB5A899FA5AE9F24117C4B1FE649286651ECE45B3DC2007CB8A163BF0598DA48361C55D39A69163FA8FD24CF5F83655D23DCA3AD961C62F356208552BB9ED529077096966D670C354E4ABC9804F1746C08CA18217C32905E462E36CE3BE39E772C180E86039B2783A2EC07A28FB5C55DF06F4C52C9DE2BCBF6955817183995497CEA956AE515D2261898FA051015728E5A8AAAC42DAD33170D04507A33A85521ABDF1CBA64ECFB850458DBEF0A8AEA71575D060C7DB3970F85A6E1E4C7ABF5AE8CDB0933D71E8C94E04A25619DCEE3D2261AD2EE6BF12FFA06D98A0864D87602733EC86A64521F2B18177B200CBBE117577A615D6C770988C0BAD946E208E24FA074E5AB3143DB5BFCE0FD108E4B82D120A93AD2CAFFFFFFFFFFFFFFFF";
const G: u8 = 5;
pub const USER: &[u8] = b"Pair-Setup";
pub const KEY_BYTES: usize = 384;

fn n() -> BigUint {
    BigUint::parse_bytes(N_HEX.as_bytes(), 16).expect("the group prime")
}

fn pad(v: &BigUint) -> Vec<u8> {
    let b = v.to_bytes_be();
    let mut out = vec![0u8; KEY_BYTES.saturating_sub(b.len())];
    out.extend(b);
    out
}

fn strip(b: &[u8]) -> &[u8] {
    let z = b.iter().take_while(|x| **x == 0).count();
    &b[z..]
}

fn sha(parts: &[&[u8]]) -> [u8; 64] {
    let mut h = Sha512::new();
    for p in parts {
        h.update(p);
    }
    h.finalize().into()
}

fn x(salt: &[u8], password: &[u8]) -> BigUint {
    let inner = sha(&[USER, b":", password]);
    BigUint::from_bytes_be(&sha(&[salt, &inner]))
}

/// The verifier stored instead of the setup code (384 bytes).
pub fn verifier(salt: &[u8], password: &[u8]) -> Vec<u8> {
    pad(&BigUint::from(G).modpow(&x(salt, password), &n()))
}

/// The accessory's side of one pair-setup exchange.
pub struct Server {
    salt: Vec<u8>,
    v: BigUint,
    b: BigUint,
    /// Our public key B, padded.
    pub public: Vec<u8>,
}

impl Server {
    /// `secret` is 32 or more random bytes.
    pub fn new(salt: &[u8], verifier: &[u8], secret: &[u8]) -> Self {
        let n = n();
        let v = BigUint::from_bytes_be(verifier);
        let b = BigUint::from_bytes_be(secret);
        let mut g_pad = vec![0u8; KEY_BYTES];
        g_pad[KEY_BYTES - 1] = G;
        let k = BigUint::from_bytes_be(&sha(&[&pad(&n), &g_pad]));
        let public = (BigUint::from(G).modpow(&b, &n) + (k * &v) % &n) % &n;
        Self { salt: salt.to_vec(), v, b, public: pad(&public) }
    }

    /// Checks the controller's proof (M1) for its public key A. On success
    /// returns the session key K and our proof (M2).
    pub fn verify(&self, a_pub: &[u8], m1: &[u8]) -> Option<([u8; 64], [u8; 64])> {
        let n = n();
        let a = BigUint::from_bytes_be(a_pub);
        if (&a % &n) == BigUint::from(0u8) {
            return None;
        }
        let a_pad = pad(&a);
        let u = BigUint::from_bytes_be(&sha(&[&a_pad, &self.public]));
        let s = pad(&((&a * self.v.modpow(&u, &n)) % &n).modpow(&self.b, &n));
        let key = sha(&[strip(&s)]);
        let h_n = sha(&[&pad(&n)]);
        let h_g = sha(&[&[G]]);
        let h_ng: Vec<u8> = h_n.iter().zip(h_g).map(|(a, b)| a ^ b).collect();
        let expect = sha(&[&h_ng, &sha(&[USER]), &self.salt, strip(&a_pad), strip(&self.public), &key]);
        // Constant time is not needed for a value the other side already knows, but it costs nothing.
        if m1.len() != 64 || expect.iter().zip(m1).fold(0u8, |d, (a, b)| d | (a ^ b)) != 0 {
            return None;
        }
        Some((key, sha(&[&a_pad, &expect, &key])))
    }
}

/// The controller's side, for tests: (A, M1, expected M2, K).
#[cfg(test)]
pub fn client(salt: &[u8], password: &[u8], b_pub: &[u8], secret: &[u8]) -> (Vec<u8>, [u8; 64], [u8; 64], [u8; 64]) {
    let n = n();
    let a = BigUint::from_bytes_be(secret);
    let a_pub = pad(&BigUint::from(G).modpow(&a, &n));
    let b = BigUint::from_bytes_be(b_pub);
    let mut g_pad = vec![0u8; KEY_BYTES];
    g_pad[KEY_BYTES - 1] = G;
    let k = BigUint::from_bytes_be(&sha(&[&pad(&n), &g_pad]));
    let u = BigUint::from_bytes_be(&sha(&[&a_pub, &pad(&b)]));
    let xv = x(salt, password);
    let gx = BigUint::from(G).modpow(&xv, &n);
    let base = (&b + &n - (k * gx) % &n) % &n;
    let s = pad(&base.modpow(&(a + u * xv), &n));
    let key = sha(&[strip(&s)]);
    let h_n = sha(&[&pad(&n)]);
    let h_g = sha(&[&[G]]);
    let h_ng: Vec<u8> = h_n.iter().zip(h_g).map(|(a, b)| a ^ b).collect();
    let m1 = sha(&[&h_ng, &sha(&[USER]), salt, strip(&a_pub), strip(&pad(&b)), &key]);
    let m2 = sha(&[&a_pub, &m1, &key]);
    (a_pub, m1, m2, key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_sides_agree_and_a_wrong_code_fails() {
        let salt = [7u8; 16];
        let v = verifier(&salt, b"783-44-329");
        assert_eq!(v.len(), KEY_BYTES);
        let server = Server::new(&salt, &v, &[0x5a; 32]);
        let (a, m1, m2, key) = client(&salt, b"783-44-329", &server.public, &[0x33; 32]);
        let (k, proof) = server.verify(&a, &m1).expect("the right code is accepted");
        assert_eq!(k, key);
        assert_eq!(proof, m2);
        let (a, m1, ..) = client(&salt, b"783-44-320", &server.public, &[0x33; 32]);
        assert!(server.verify(&a, &m1).is_none());
        assert!(server.verify(&[0u8; 384], &m1).is_none(), "A = 0 is refused");
    }

    /// The verifier hap-setupgen (HomeKit ADK) wrote for a known code and salt.
    #[test]
    fn verifier_matches_the_adk() {
        let salt = hex("A938C48E7037F2F180BEA9AE10756D15");
        let v = verifier(&salt, b"783-44-329");
        assert_eq!(&v[..16], &hex("5CFC5A47F15974EF3AADE4FE4628C592")[..]);
        assert_eq!(&v[380..], &hex("B870AAC9")[..]);
    }

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }
}
