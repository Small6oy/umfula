//! RTP packetisers: turn the frames the hub carries back into RTP packets for
//! one client.
//!
//! The fragmentation logic (H.264 FU-A, H.265 FU, AAC AU headers) is adapted
//! from xiu's `protocol/rtsp/src/rtp/{rtp_h264,rtp_h265,rtp_aac}.rs`
//! (https://github.com/harlanc/xiu), Copyright (c) 2020 HarlanC, MIT licence.
//! See the NOTICE file. Changes from xiu: synchronous, writes straight into
//! one output buffer with RTSP interleaved framing, takes length-prefixed NAL
//! units, sets the marker bit only on the last packet of an access unit, uses
//! the NAL type (not the low five bits) in the last H.265 FU header, and wraps
//! sequence numbers.

mod aac;
mod h264;
mod h265;

use crate::hub::Codec;

/// Largest RTP payload written. Small enough that a client relaying the
/// packets over UDP stays under a 1500-byte MTU.
pub const MAX_PAYLOAD: usize = 1400;

const RTP_HEADER_LEN: usize = 12;

/// Per-client, per-track RTP state.
pub struct Packetizer {
    codec: Codec,
    payload_type: u8,
    ssrc: u32,
    seq: u16,
    packets: u32,
    octets: u32,
}

impl Packetizer {
    pub fn new(codec: Codec, payload_type: u8) -> Self {
        Self::with_state(codec, payload_type, rand::random(), rand::random())
    }

    pub fn with_state(codec: Codec, payload_type: u8, ssrc: u32, seq: u16) -> Self {
        Self {
            codec,
            payload_type,
            ssrc,
            seq,
            packets: 0,
            octets: 0,
        }
    }

    pub fn ssrc(&self) -> u32 {
        self.ssrc
    }

    /// Appends one frame to `out` as interleaved RTP packets on `channel`.
    pub fn push(&mut self, channel: u8, timestamp: u32, frame: &[u8], out: &mut Vec<u8>) {
        match self.codec {
            Codec::H264 => h264::pack(self, channel, timestamp, frame, out),
            Codec::H265 => h265::pack(self, channel, timestamp, frame, out),
            Codec::Aac => aac::pack(self, channel, timestamp, frame, out),
            Codec::Passthrough => {
                if !frame.is_empty() {
                    self.packet(channel, timestamp, false, &[frame], out)
                }
            }
        }
    }

    /// Appends an RTCP sender report that maps `rtp_timestamp` to `ntp`, so
    /// clients can line audio up with video.
    pub fn sender_report(&self, channel: u8, ntp: u64, rtp_timestamp: u32, out: &mut Vec<u8>) {
        out.extend_from_slice(&[b'$', channel, 0, 28]);
        out.extend_from_slice(&[0x80, 200, 0, 6]);
        out.extend_from_slice(&self.ssrc.to_be_bytes());
        out.extend_from_slice(&ntp.to_be_bytes());
        out.extend_from_slice(&rtp_timestamp.to_be_bytes());
        out.extend_from_slice(&self.packets.to_be_bytes());
        out.extend_from_slice(&self.octets.to_be_bytes());
    }

    /// An empty RTCP receiver report (no report blocks, no timing): a keepalive while the
    /// source is silent, so clients with a short read timeout (go2rtc: 5 s) don't drop the
    /// stream during a short camera stall. It leaves their A/V sync alone, unlike an SR.
    pub fn keepalive(&self, channel: u8, out: &mut Vec<u8>) {
        out.extend_from_slice(&[b'$', channel, 0, 8]);
        out.extend_from_slice(&[0x80, 201, 0, 1]);
        out.extend_from_slice(&self.ssrc.to_be_bytes());
    }

    /// Writes one RTP packet whose payload is `parts` joined together.
    fn packet(
        &mut self,
        channel: u8,
        timestamp: u32,
        marker: bool,
        parts: &[&[u8]],
        out: &mut Vec<u8>,
    ) {
        let payload_len: usize = parts.iter().map(|p| p.len()).sum();
        // Interleaved frames carry a 16-bit length. Only an oversized
        // unfragmented audio frame could exceed it; drop that one packet.
        let Ok(framed_len) = u16::try_from(RTP_HEADER_LEN + payload_len) else {
            return;
        };
        out.push(b'$');
        out.push(channel);
        out.extend_from_slice(&framed_len.to_be_bytes());
        out.push(0x80);
        out.push((u8::from(marker) << 7) | (self.payload_type & 0x7f));
        out.extend_from_slice(&self.seq.to_be_bytes());
        out.extend_from_slice(&timestamp.to_be_bytes());
        out.extend_from_slice(&self.ssrc.to_be_bytes());
        for p in parts {
            out.extend_from_slice(p);
        }
        self.seq = self.seq.wrapping_add(1);
        self.packets = self.packets.wrapping_add(1);
        self.octets = self.octets.wrapping_add(payload_len as u32);
    }
}

/// Splits a frame of 4-byte length-prefixed NAL units. Stops at the first
/// malformed length instead of reading past the end.
pub fn nal_units(frame: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let mut rest = frame;
    while rest.len() >= 4 {
        let len = u32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]) as usize;
        rest = &rest[4..];
        if len > rest.len() {
            break;
        }
        if len > 0 {
            nals.push(&rest[..len]);
        }
        rest = &rest[len..];
    }
    nals
}

#[cfg(test)]
pub(crate) mod testutil {
    /// One parsed interleaved RTP packet.
    #[derive(Debug)]
    pub struct Pkt {
        pub channel: u8,
        pub marker: bool,
        pub payload_type: u8,
        pub seq: u16,
        pub timestamp: u32,
        pub payload: Vec<u8>,
    }

    pub fn parse(mut buf: &[u8]) -> Vec<Pkt> {
        let mut out = Vec::new();
        while !buf.is_empty() {
            assert_eq!(buf[0], b'$');
            let len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
            let p = &buf[4..4 + len];
            assert_eq!(p[0], 0x80);
            out.push(Pkt {
                channel: buf[1],
                marker: p[1] & 0x80 != 0,
                payload_type: p[1] & 0x7f,
                seq: u16::from_be_bytes([p[2], p[3]]),
                timestamp: u32::from_be_bytes([p[4], p[5], p[6], p[7]]),
                payload: p[12..].to_vec(),
            });
            buf = &buf[4 + len..];
        }
        out
    }

    pub fn frame(nals: &[&[u8]]) -> Vec<u8> {
        let mut f = Vec::new();
        for n in nals {
            f.extend_from_slice(&(n.len() as u32).to_be_bytes());
            f.extend_from_slice(n);
        }
        f
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nal_units_stop_at_bad_length() {
        let mut f = testutil::frame(&[&[1, 2, 3], &[4]]);
        f.extend_from_slice(&[0, 0, 0, 9, 1]);
        let n = nal_units(&f);
        assert_eq!(n, vec![&[1u8, 2, 3][..], &[4u8][..]]);
    }

    #[test]
    fn sender_report_layout() {
        let mut p = Packetizer::with_state(Codec::Passthrough, 8, 0x01020304, 10);
        let mut out = Vec::new();
        p.push(0, 160, &[0u8; 160], &mut out);
        out.clear();
        p.sender_report(1, 0x1111222233334444, 320, &mut out);
        assert_eq!(out.len(), 32);
        assert_eq!(&out[..4], &[b'$', 1, 0, 28]);
        assert_eq!(&out[4..8], &[0x80, 200, 0, 6]);
        assert_eq!(&out[8..12], &[1, 2, 3, 4]);
        assert_eq!(&out[20..24], &320u32.to_be_bytes());
        assert_eq!(&out[24..28], &1u32.to_be_bytes());
        assert_eq!(&out[28..32], &160u32.to_be_bytes());
    }

    #[test]
    fn keepalive_layout() {
        let p = Packetizer::with_state(Codec::Passthrough, 8, 0x01020304, 10);
        let mut out = Vec::new();
        p.keepalive(3, &mut out);
        assert_eq!(out, [b'$', 3, 0, 8, 0x80, 201, 0, 1, 1, 2, 3, 4]);
    }

    #[test]
    fn sequence_wraps() {
        let mut p = Packetizer::with_state(Codec::Passthrough, 0, 1, u16::MAX);
        let mut out = Vec::new();
        p.push(0, 0, &[1], &mut out);
        p.push(0, 0, &[2], &mut out);
        let pk = testutil::parse(&out);
        assert_eq!(pk[0].seq, u16::MAX);
        assert_eq!(pk[1].seq, 0);
    }
}
