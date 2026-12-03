//! H.265 in RTP (RFC 7798), as HKSV3 live view plays it: a key frame's VPS, SPS and PPS together in one
//! aggregation packet, a NAL unit that fits as a single NAL unit packet, a larger one as fragmentation
//! units, the marker bit on the last packet of a frame.

use super::srtp;

const AP: u8 = 48;
const FU: u8 = 49;

fn nal_type(n: &[u8]) -> u8 {
    (n[0] >> 1) & 0x3f
}

/// IRAP pictures (BLA, IDR, CRA): where a decoder can start.
pub fn is_key(n: &[u8]) -> bool {
    (16..=21).contains(&nal_type(n))
}

pub struct Packetizer {
    pub payload_type: u8,
    pub ssrc: u32,
    pub seq: u16,
    max: usize,
    vps: Vec<u8>,
    sps: Vec<u8>,
    pps: Vec<u8>,
    pub packets: u32,
    pub octets: u32,
}

impl Packetizer {
    pub fn new(payload_type: u8, ssrc: u32, seq: u16, mtu: u16) -> Self {
        let max = (mtu as usize).clamp(400, 1500) - 12 - srtp::TAG;
        Self { payload_type, ssrc, seq, max, vps: Vec::new(), sps: Vec::new(), pps: Vec::new(), packets: 0, octets: 0 }
    }

    /// Parameter sets from the stream description, used until the stream sends its own.
    pub fn set_parameter_sets(&mut self, vps: &[u8], sps: &[u8], pps: &[u8]) {
        (self.vps, self.sps, self.pps) = (vps.to_vec(), sps.to_vec(), pps.to_vec());
    }

    fn header(&mut self, marker: bool, ts: u32) -> Vec<u8> {
        let mut p = Vec::with_capacity(self.max + 12 + srtp::TAG);
        p.extend([0x80, (marker as u8) << 7 | (self.payload_type & 0x7F)]);
        p.extend(self.seq.to_be_bytes());
        p.extend(ts.to_be_bytes());
        p.extend(self.ssrc.to_be_bytes());
        self.seq = self.seq.wrapping_add(1);
        p
    }

    fn nal(&mut self, nal: &[u8], last: bool, ts: u32, out: &mut Vec<Vec<u8>>) {
        if nal.len() <= self.max {
            let mut p = self.header(last, ts);
            p.extend(nal);
            out.push(p);
            return;
        }
        let ty = nal_type(nal);
        // PayloadHdr: the NAL header with type 49 (layer and temporal id kept).
        let hdr = [(nal[0] & 0x81) | (FU << 1), nal[1]];
        let chunks: Vec<&[u8]> = nal[2..].chunks(self.max - 3).collect();
        for (i, chunk) in chunks.iter().enumerate() {
            let end = i + 1 == chunks.len();
            let mut p = self.header(end && last, ts);
            p.extend(hdr);
            p.push(((i == 0) as u8) << 7 | (end as u8) << 6 | ty);
            p.extend(*chunk);
            out.push(p);
        }
    }

    /// The packets of one access unit. A key frame without parameter sets gets the last ones seen; they go
    /// together in one aggregation packet. Access unit delimiters and SEI are left out.
    pub fn frame(&mut self, nals: &[&[u8]], ts: u32) -> Vec<Vec<u8>> {
        let nals: Vec<&[u8]> = nals.iter().copied().filter(|n| n.len() >= 2).collect();
        let mut key = false;
        for n in &nals {
            match nal_type(n) {
                32 => self.vps = n.to_vec(),
                33 => self.sps = n.to_vec(),
                34 => self.pps = n.to_vec(),
                _ if is_key(n) => key = true,
                _ => {}
            }
        }
        let pictures: Vec<&[u8]> = nals.iter().copied().filter(|n| !matches!(nal_type(n), 32..=40)).collect();
        let mut out = Vec::new();
        if key && !self.vps.is_empty() && !self.sps.is_empty() && !self.pps.is_empty() {
            let sets = [self.vps.clone(), self.sps.clone(), self.pps.clone()];
            let size: usize = 2 + sets.iter().map(|s| 2 + s.len()).sum::<usize>();
            if size <= self.max {
                let mut p = self.header(pictures.is_empty(), ts);
                // PayloadHdr of type 48 with the lowest layer id and temporal id of what it carries (all 0, 1 here).
                p.extend([(sets[0][0] & 0x81) | (AP << 1), sets[0][1]]);
                for s in &sets {
                    p.extend((s.len() as u16).to_be_bytes());
                    p.extend(s);
                }
                out.push(p);
            } else {
                for (i, s) in sets.iter().enumerate() {
                    self.nal(s, pictures.is_empty() && i == 2, ts, &mut out);
                }
            }
        }
        for (i, n) in pictures.iter().enumerate() {
            self.nal(n, i + 1 == pictures.len(), ts, &mut out);
        }
        self.packets = self.packets.wrapping_add(out.len() as u32);
        self.octets = self.octets.wrapping_add(out.iter().map(|p| p.len() as u32 - 12).sum::<u32>());
        out
    }
}

/// The VPS, SPS and PPS of an H.265 stream description (`sprop-vps`, `sprop-sps`, `sprop-pps`).
pub fn params_from_fmtp(fmtp: &str) -> Option<(Vec<u8>, Vec<u8>, Vec<u8>)> {
    let get = |key: &str| {
        fmtp.split(';').find_map(|p| {
            let (k, v) = p.trim().split_once('=')?;
            k.trim().eq_ignore_ascii_case(key).then(|| crate::h264::sprop_nals(v.trim()).into_iter().next())?
        })
    };
    Some((get("sprop-vps")?, get("sprop-sps")?, get("sprop-pps")?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nal(ty: u8, len: usize) -> Vec<u8> {
        let mut n = vec![ty << 1, 1];
        n.extend((0..len).map(|i| i as u8));
        n
    }

    #[test]
    fn key_frames_carry_the_parameter_sets_in_one_aggregation_packet() {
        let mut pk = Packetizer::new(99, 7, 100, 500);
        let (vps, sps, pps) = (nal(32, 20), nal(33, 40), nal(34, 6));
        let idr = nal(19, 1200);
        let out = pk.frame(&[&nal(35, 1), &vps, &sps, &pps, &idr], 9000);
        // AP, then the IDR in fragments.
        assert_eq!(out[0][12] >> 1 & 0x3f, AP);
        assert_eq!(&out[0][14..16], &(vps.len() as u16).to_be_bytes());
        assert_eq!(&out[0][16..16 + vps.len()], &vps[..]);
        assert_eq!(out[0][1] & 0x80, 0, "no marker before the picture");
        let frags = &out[1..];
        assert!(frags.len() >= 3);
        assert_eq!(frags[0][12] >> 1 & 0x3f, FU);
        assert_eq!(frags[0][14], 0x80 | 19, "start");
        assert_eq!(frags[frags.len() - 1][14], 0x40 | 19, "end");
        assert_eq!(frags[frags.len() - 1][1] & 0x80, 0x80, "marker on the last packet");
        let joined: Vec<u8> = frags.iter().flat_map(|p| p[15..].to_vec()).collect();
        assert_eq!(joined, idr[2..]);
        assert!(out.iter().all(|p| p.len() <= 500 - srtp::TAG));
        // A later key frame without parameter sets gets the remembered ones; a plain frame is one packet.
        let out = pk.frame(&[&nal(19, 10)], 18000);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0][12] >> 1 & 0x3f, AP);
        let out = pk.frame(&[&nal(1, 10)], 21600);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0][1], 0x80 | 99);
        let seqs: Vec<u16> = out.iter().map(|p| u16::from_be_bytes([p[2], p[3]])).collect();
        assert_eq!(seqs[0], pk.seq.wrapping_sub(1));
    }
}
