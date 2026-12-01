//! H.265 over RTP (RFC 7798): single NAL unit packets and FU fragments.
//! Adapted from xiu's `rtp_h265.rs` (MIT, Copyright (c) 2020 HarlanC).

use super::{MAX_PAYLOAD, Packetizer, nal_units};

const FU: u8 = 49;
const FU_START: u8 = 0x80;
const FU_END: u8 = 0x40;

pub(super) fn pack(p: &mut Packetizer, channel: u8, timestamp: u32, frame: &[u8], out: &mut Vec<u8>) {
    let nals: Vec<&[u8]> = nal_units(frame).into_iter().filter(|n| n.len() >= 2).collect();
    let last = nals.len().saturating_sub(1);
    for (i, nal) in nals.iter().enumerate() {
        let end_of_frame = i == last;
        if nal.len() <= MAX_PAYLOAD {
            p.packet(channel, timestamp, end_of_frame, &[nal], out);
            continue;
        }
        // The two-byte payload header is the NAL header with its type
        // replaced by 49 (FU); the real type moves into the FU header.
        let payload_header = [(nal[0] & 0x81) | (FU << 1), nal[1]];
        let nal_type = (nal[0] >> 1) & 0x3f;
        let mut chunks = nal[2..].chunks(MAX_PAYLOAD - 3).peekable();
        let mut first = true;
        while let Some(chunk) = chunks.next() {
            let is_last = chunks.peek().is_none();
            let mut header = nal_type;
            if first {
                header |= FU_START;
            }
            if is_last {
                header |= FU_END;
            }
            first = false;
            p.packet(
                channel,
                timestamp,
                end_of_frame && is_last,
                &[&payload_header[..], &[header][..], chunk],
                out,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::hub::Codec;
    use crate::rtp::testutil::{frame, parse};
    use crate::rtp::{MAX_PAYLOAD, Packetizer};

    #[test]
    fn large_nal_is_fragmented_and_reassembles() {
        // IDR_W_RADL = type 19: first header byte 19 << 1 = 0x26.
        let mut nal = vec![0x26u8, 0x01];
        nal.extend((0..3000u32).map(|i| (i % 253) as u8));
        let vps = [0x40u8, 0x01, 0xaa];
        let mut p = Packetizer::with_state(Codec::H265, 96, 7, 0);
        let mut out = Vec::new();
        p.push(0, 5, &frame(&[&vps, &nal]), &mut out);
        let pk = parse(&out);
        assert_eq!(pk.len(), 4);
        assert_eq!(pk[0].payload, vps);
        assert!(pk.iter().all(|p| p.payload.len() <= MAX_PAYLOAD));
        for f in &pk[1..] {
            assert_eq!(f.payload[0], 49 << 1);
            assert_eq!(f.payload[1], 0x01);
            assert_eq!(f.payload[2] & 0x3f, 19);
        }
        assert_eq!(pk[1].payload[2] & 0xc0, 0x80);
        assert_eq!(pk[2].payload[2] & 0xc0, 0x00);
        assert_eq!(pk[3].payload[2] & 0xc0, 0x40);
        assert_eq!(
            pk.iter().map(|p| p.marker).collect::<Vec<_>>(),
            [false, false, false, true]
        );
        let mut rebuilt = vec![(pk[1].payload[2] & 0x3f) << 1, pk[1].payload[1]];
        for f in &pk[1..] {
            rebuilt.extend_from_slice(&f.payload[3..]);
        }
        assert_eq!(rebuilt, nal);
    }
}
