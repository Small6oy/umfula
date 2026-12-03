//! Test helper: mangled copies of real inputs, for checking that parsers of
//! what cameras and controllers send never panic (go2rtc 1.10.0 fixed a dozen
//! such panics in its own parsers). Test builds check integer overflow too,
//! so an overflow shows up as a panic here.

/// Deterministic xorshift, so a failing round can be found again.
pub struct Mangler {
    state: u64,
}

impl Mangler {
    pub fn new(seed: u64) -> Self {
        Self { state: seed | 1 }
    }

    pub fn next(&mut self) -> u64 {
        self.state ^= self.state << 13;
        self.state ^= self.state >> 7;
        self.state ^= self.state << 17;
        self.state
    }

    pub fn below(&mut self, n: usize) -> usize {
        if n == 0 { 0 } else { (self.next() % n as u64) as usize }
    }

    /// A changed copy of `seed`: cut short, bytes changed, bytes added, or
    /// all random.
    pub fn bytes(&mut self, seed: &[u8]) -> Vec<u8> {
        let mut buf = seed.to_vec();
        match self.next() % 5 {
            0 => buf.truncate(self.below(buf.len() + 1)),
            1 if !buf.is_empty() => {
                for _ in 0..1 + self.next() % 4 {
                    let i = self.below(buf.len());
                    buf[i] = self.next() as u8;
                }
            }
            2 => buf = (0..self.next() % 96).map(|_| self.next() as u8).collect(),
            3 => {
                let i = self.below(buf.len() + 1);
                for _ in 0..1 + self.next() % 8 {
                    buf.insert(i, self.next() as u8);
                }
            }
            _ if !buf.is_empty() => {
                // A run of 0xff / 0x00: long Exp-Golomb codes and huge lengths.
                let i = self.below(buf.len());
                let b = if self.next().is_multiple_of(2) { 0xff } else { 0x00 };
                for j in i..(i + 1 + self.below(12)).min(buf.len()) {
                    buf[j] = b;
                }
            }
            _ => {}
        }
        buf
    }

    /// A changed copy of a text input; may hold any UTF-8.
    pub fn text(&mut self, seed: &str) -> String {
        let mut s = String::from_utf8_lossy(&self.bytes(seed.as_bytes())).into_owned();
        if self.next().is_multiple_of(6) {
            let at = s.char_indices().map(|(i, _)| i).nth(self.below(s.chars().count() + 1)).unwrap_or(s.len());
            s.insert(at, ['é', '%', '=', ';', ',', '\r', '\n', '😀'][self.below(8)]);
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::Mangler;
    use crate::hub::{Codec, Track};

    const SDP: &str = "v=0\r\no=- 0 0 IN IP4 0.0.0.0\r\ns=x\r\nm=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\n\
a=fmtp:96 packetization-mode=1;profile-level-id=640033;sprop-parameter-sets=J2QAM60AzoAoALWm4CAg3gAAAwACAAADAGRgQAAtxsAAESqP//gU,KO48sA==\r\n\
a=control:track1\r\nm=audio 0 RTP/AVP 97\r\na=rtpmap:97 MPEG4-GENERIC/16000/1\r\n\
a=fmtp:97 streamtype=5;profile-level-id=1;mode=AAC-hbr;sizelength=13;indexlength=3;indexdeltalength=3;config=1408\r\n\
m=video 0 RTP/AVP 98\r\na=rtpmap:98 H265/90000\r\na=fmtp:98 sprop-vps=QAE=;sprop-sps=QgEBAWAAAAMAAAMAAAMAAAMAlqAFAgFx;sprop-pps=RAHA\r\n";

    /// SDP, parameter sets, RTP packetisers and the fMP4 init segment take
    /// whatever a camera sends without panicking.
    #[test]
    fn camera_input_never_panics() {
        let mut m = Mangler::new(0x1_0a0);
        let idr: Vec<u8> = [&[0, 0, 0, 5, 0x67, 0x64, 0, 0x33, 0xac][..], &[0, 0, 0, 3, 0x68, 0xee, 0x3c], &[0, 0, 0, 6, 0x65, 0x88, 0x84, 1, 2, 3]].concat();
        for round in 0..20_000 {
            let sdp = m.text(SDP);
            for d in crate::sdp::parse_media(&sdp) {
                let codec = [Codec::H264, Codec::H265, Codec::Aac, Codec::Passthrough][round % 4];
                let _ = crate::sdp::out_fmtp(codec, d.fmtp.as_deref());
                let t = Track { media: d.media.clone(), codec, payload_type: d.payload_type, clock_rate: 90_000, rtpmap: d.rtpmap.clone(), fmtp: d.fmtp.clone() };
                let params = crate::outputs::video::param_sets(&t);
                let frame = m.bytes(&idr);
                let _ = crate::outputs::video::annex_b(codec, &params, &frame, round % 2 == 0);
                let _ = crate::convert::height_of(codec, &frame);
                let _ = crate::convert::annex_b_to_avcc(&frame);
                let _ = crate::convert::avcc_to_annex_b(&frame);
                let mut p = crate::rtp::Packetizer::with_state(codec, 96, 1, m.next() as u16);
                let mut out = Vec::new();
                p.push(0, m.next() as u32, &frame, &mut out);
                // Big frames: FU fragmentation and the AU size limit.
                let big: Vec<u8> = (0..m.below(9000)).map(|_| m.next() as u8).collect();
                p.push(0, 0, &big, &mut out);
                let sps = params.first().cloned().unwrap_or_default();
                let pps = params.get(1).cloned().unwrap_or_default();
                let hevc = crate::h264::h265_sps(&sps).map(|s| (pps.clone(), s));
                let v = crate::outputs::fmp4::Video { hevc, sps, pps, width: m.next() as u32, height: m.next() as u32 };
                let _ = crate::outputs::fmp4::init(&v, None);
            }
        }
    }
}
