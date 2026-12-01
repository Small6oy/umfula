//! H.264 over RTP (RFC 6184): single NAL unit packets and FU-A fragments.
//! Adapted from xiu's `rtp_h264.rs` (MIT, Copyright (c) 2020 HarlanC).

use super::{MAX_PAYLOAD, Packetizer, nal_units};

const FU_A: u8 = 28;
const FU_START: u8 = 0x80;
const FU_END: u8 = 0x40;

pub(super) fn pack(p: &mut Packetizer, channel: u8, timestamp: u32, frame: &[u8], out: &mut Vec<u8>) {
    let nals = nal_units(frame);
    let last = nals.len().saturating_sub(1);
    for (i, nal) in nals.iter().enumerate() {
        let end_of_frame = i == last;
        if nal.len() <= MAX_PAYLOAD {
            p.packet(channel, timestamp, end_of_frame, &[nal], out);
            continue;
        }
        let indicator = (nal[0] & 0xe0) | FU_A;
        let nal_type = nal[0] & 0x1f;
        let mut chunks = nal[1..].chunks(MAX_PAYLOAD - 2).peekable();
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
                &[&[indicator, header][..], chunk],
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
    fn small_nals_go_out_whole() {
        let mut p = Packetizer::with_state(Codec::H264, 96, 7, 100);
        let mut out = Vec::new();
        p.push(2, 9000, &frame(&[&[0x67, 1, 2], &[0x68, 3], &[0x65, 4, 5, 6]]), &mut out);
        let pk = parse(&out);
        assert_eq!(pk.len(), 3);
        assert_eq!(pk[0].payload, [0x67, 1, 2]);
        assert_eq!(pk[2].payload, [0x65, 4, 5, 6]);
        assert_eq!(
            pk.iter().map(|p| p.marker).collect::<Vec<_>>(),
            [false, false, true]
        );
        assert_eq!(pk.iter().map(|p| p.seq).collect::<Vec<_>>(), [100, 101, 102]);
        assert!(pk.iter().all(|p| p.timestamp == 9000 && p.channel == 2 && p.payload_type == 96));
    }

    #[test]
    fn large_nal_is_fragmented_and_reassembles() {
        let mut nal = vec![0x65u8];
        nal.extend((0..4000u32).map(|i| (i % 251) as u8));
        let mut p = Packetizer::with_state(Codec::H264, 96, 7, 0);
        let mut out = Vec::new();
        p.push(0, 1, &frame(&[&nal]), &mut out);
        let pk = parse(&out);
        assert_eq!(pk.len(), 3);
        assert!(pk.iter().all(|p| p.payload.len() <= MAX_PAYLOAD));
        assert!(pk.iter().all(|p| p.payload[0] == 0x60 | 28));
        assert_eq!(pk[0].payload[1], 0x80 | 5);
        assert_eq!(pk[1].payload[1], 5);
        assert_eq!(pk[2].payload[1], 0x40 | 5);
        assert_eq!(pk.iter().map(|p| p.marker).collect::<Vec<_>>(), [false, false, true]);
        let mut rebuilt = vec![(pk[0].payload[0] & 0xe0) | (pk[0].payload[1] & 0x1f)];
        for p in &pk {
            rebuilt.extend_from_slice(&p.payload[2..]);
        }
        assert_eq!(rebuilt, nal);
    }
}
