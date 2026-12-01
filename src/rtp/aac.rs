//! AAC over RTP (RFC 3640, AAC-hbr): one access unit per packet.
//! Adapted from xiu's `rtp_aac.rs` (MIT, Copyright (c) 2020 HarlanC).

use super::Packetizer;

pub(super) fn pack(p: &mut Packetizer, channel: u8, timestamp: u32, frame: &[u8], out: &mut Vec<u8>) {
    // The AU size field is 13 bits.
    if frame.is_empty() || frame.len() > 0x1fff {
        return;
    }
    let len = frame.len();
    // AU-headers-length (16 bits), then one AU header: 13-bit size, 3-bit index.
    let header = [0x00, 0x10, (len >> 5) as u8, ((len & 0x1f) << 3) as u8];
    p.packet(channel, timestamp, true, &[&header[..], frame], out);
}

#[cfg(test)]
mod tests {
    use crate::hub::Codec;
    use crate::rtp::Packetizer;
    use crate::rtp::testutil::parse;

    #[test]
    fn au_header_holds_the_size() {
        let data = vec![0xabu8; 371];
        let mut p = Packetizer::with_state(Codec::Aac, 97, 1, 0);
        let mut out = Vec::new();
        p.push(2, 1024, &data, &mut out);
        let pk = parse(&out);
        assert_eq!(pk.len(), 1);
        assert!(pk[0].marker);
        let h = &pk[0].payload[..4];
        assert_eq!(&h[..2], &[0x00, 0x10]);
        assert_eq!((usize::from(h[2]) << 5) | (usize::from(h[3]) >> 3), 371);
        assert_eq!(&pk[0].payload[4..], &data[..]);
    }
}
