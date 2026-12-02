//! SRTP and SRTCP with AES_CM_128_HMAC_SHA1_80 (RFC 3711), the one suite
//! HomeKit live view uses. Sending only: what the controller sends back
//! (receiver reports) is taken as a sign of life and not opened.

use aes::Aes128;
use aes::cipher::{KeyIvInit, StreamCipher};
use hmac::{Hmac, Mac};
use sha1::Sha1;

type Ctr = ctr::Ctr128BE<Aes128>;

pub const TAG: usize = 10;

pub struct Srtp {
    rtp_key: [u8; 16],
    rtp_salt: [u8; 14],
    rtp_auth: [u8; 20],
    rtcp_key: [u8; 16],
    rtcp_salt: [u8; 14],
    rtcp_auth: [u8; 20],
    /// Rollover counter: how often the 16-bit sequence number has wrapped.
    roc: u32,
    last_seq: Option<u16>,
    rtcp_index: u32,
}

/// The session keys come from the master key by running AES-CTR over zeros
/// with the label mixed into the salt.
fn derive(master: &[u8; 16], salt: &[u8; 14], label: u8, out: &mut [u8]) {
    let mut iv = [0u8; 16];
    iv[..14].copy_from_slice(salt);
    iv[7] ^= label;
    out.fill(0);
    Ctr::new(master.into(), &iv.into()).apply_keystream(out);
}

fn tag(key: &[u8; 20], parts: &[&[u8]]) -> [u8; TAG] {
    let mut mac = Hmac::<Sha1>::new_from_slice(key).expect("any key length");
    for p in parts {
        mac.update(p);
    }
    let full = mac.finalize().into_bytes();
    full[..TAG].try_into().unwrap()
}

impl Srtp {
    pub fn new(master: &[u8; 16], salt: &[u8; 14]) -> Self {
        let mut s = Self {
            rtp_key: [0; 16],
            rtp_salt: [0; 14],
            rtp_auth: [0; 20],
            rtcp_key: [0; 16],
            rtcp_salt: [0; 14],
            rtcp_auth: [0; 20],
            roc: 0,
            last_seq: None,
            rtcp_index: 0,
        };
        derive(master, salt, 0, &mut s.rtp_key);
        derive(master, salt, 1, &mut s.rtp_auth);
        derive(master, salt, 2, &mut s.rtp_salt);
        derive(master, salt, 3, &mut s.rtcp_key);
        derive(master, salt, 4, &mut s.rtcp_auth);
        derive(master, salt, 5, &mut s.rtcp_salt);
        s
    }

    /// Encrypts the payload of an RTP packet (12-byte header, no extensions)
    /// in place and appends the tag. Packets must come in sequence order.
    pub fn protect_rtp(&mut self, pkt: &mut Vec<u8>) {
        if pkt.len() < 12 {
            return;
        }
        let seq = u16::from_be_bytes([pkt[2], pkt[3]]);
        if let Some(last) = self.last_seq
            && seq < last
            && last - seq > 0x8000
        {
            self.roc = self.roc.wrapping_add(1);
        }
        self.last_seq = Some(seq);
        let index = (self.roc as u64) << 16 | seq as u64;
        let mut iv = [0u8; 16];
        iv[..14].copy_from_slice(&self.rtp_salt);
        for i in 0..4 {
            iv[4 + i] ^= pkt[8 + i];
        }
        for (i, b) in index.to_be_bytes()[2..].iter().enumerate() {
            iv[8 + i] ^= b;
        }
        Ctr::new((&self.rtp_key).into(), &iv.into()).apply_keystream(&mut pkt[12..]);
        let t = tag(&self.rtp_auth, &[pkt, &self.roc.to_be_bytes()]);
        pkt.extend(t);
    }

    /// Encrypts an RTCP compound packet (after its first 8 bytes) in place and
    /// appends the index word and the tag.
    pub fn protect_rtcp(&mut self, pkt: &mut Vec<u8>) {
        if pkt.len() < 8 {
            return;
        }
        let index = self.rtcp_index & 0x7FFF_FFFF;
        self.rtcp_index = self.rtcp_index.wrapping_add(1);
        let mut iv = [0u8; 16];
        iv[..14].copy_from_slice(&self.rtcp_salt);
        for i in 0..4 {
            iv[4 + i] ^= pkt[4 + i];
        }
        for (i, b) in index.to_be_bytes().iter().enumerate() {
            iv[10 + i] ^= b;
        }
        Ctr::new((&self.rtcp_key).into(), &iv.into()).apply_keystream(&mut pkt[8..]);
        pkt.extend((index | 0x8000_0000).to_be_bytes());
        let t = tag(&self.rtcp_auth, &[pkt]);
        pkt.extend(t);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    /// RFC 3711 appendix B.3.
    #[test]
    fn key_derivation_matches_the_rfc() {
        let key: [u8; 16] = hex("E1F97A0D3E018BE0D64FA32C06DE4139").try_into().unwrap();
        let salt: [u8; 14] = hex("0EC675AD498AFEEBB6960B3AABE6").try_into().unwrap();
        let s = Srtp::new(&key, &salt);
        assert_eq!(s.rtp_key.to_vec(), hex("C61E7A93744F39EE10734AFE3FF7A087"));
        assert_eq!(s.rtp_salt.to_vec(), hex("30CBBC08863D8C85D49DB34A9AE1"));
        assert_eq!(s.rtp_auth.to_vec(), hex("CEBE321F6FF7716B6FD4AB49AF256A156D38BAA4"));
    }

    /// RFC 3711 appendix B.2: the AES-CM key stream for a session key, salt
    /// and all-zero SSRC and index.
    #[test]
    fn keystream_matches_the_rfc() {
        let mut s = Srtp::new(&[0; 16], &[0; 14]);
        s.rtp_key = hex("2B7E151628AED2A6ABF7158809CF4F3C").try_into().unwrap();
        s.rtp_salt = hex("F0F1F2F3F4F5F6F7F8F9FAFBFCFD").try_into().unwrap();
        let mut pkt = vec![0u8; 12 + 32];
        pkt[0] = 0x80;
        s.protect_rtp(&mut pkt);
        assert_eq!(pkt[12..44].to_vec(), hex("E03EAD0935C95E80E166B16DD92B4EB4D23513162B02D0F72A43A2FE4A5F97AB"));
        assert_eq!(pkt.len(), 12 + 32 + TAG);
    }

    #[test]
    fn the_rollover_counter_follows_the_sequence_number() {
        let mut s = Srtp::new(&[1; 16], &[2; 14]);
        for seq in [65534u16, 65535, 0, 1] {
            let mut pkt = vec![0x80, 96, (seq >> 8) as u8, seq as u8, 0, 0, 0, 0, 1, 2, 3, 4, 9, 9];
            s.protect_rtp(&mut pkt);
        }
        assert_eq!(s.roc, 1);
        let mut rtcp = vec![0x80, 200, 0, 6, 1, 2, 3, 4, 0, 0, 0, 0];
        s.protect_rtcp(&mut rtcp);
        assert_eq!(rtcp.len(), 12 + 4 + TAG);
        assert_eq!(&rtcp[12..16], &[0x80, 0, 0, 0], "encrypted flag and index 0");
        assert_eq!(&rtcp[..8], &[0x80, 200, 0, 6, 1, 2, 3, 4], "the first 8 bytes stay clear");
    }
}
