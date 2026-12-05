//! The H.264 slice header that umfula-conv writes for drivers wanting it as a packed header (Mesa, AMD): it must read
//! back with cros-codecs' own parser, with the same fields and the same length. (The vendored crate's own tests need
//! test data that was left out when it was vendored, so this one lives here.)
use std::io::Cursor;
use std::rc::Rc;

use cros_codecs::codec::h264::parser::{Level, Nalu, NaluType, Parser, PpsBuilder, Pps, Profile, SliceHeaderBuilder, SliceType, Sps, SpsBuilder};
use cros_codecs::codec::h264::synthesizer::{synthesize_slice_header, Synthesizer};

#[test]
fn slice_header_round_trip() {
    let sps = SpsBuilder::new()
        .seq_parameter_set_id(0)
        .profile_idc(Profile::High)
        .level_idc(Level::L4)
        .max_frame_num(30000)
        .pic_order_cnt_type(0)
        .max_pic_order_cnt_lsb(60000)
        .max_num_ref_frames(1)
        .frame_mbs_only_flag(true)
        .direct_8x8_inference_flag(true)
        .resolution(1280, 720)
        .bit_depth_luma(8)
        .bit_depth_chroma(8)
        .chroma_format_idc(1)
        .build();
    let pps = PpsBuilder::new(Rc::clone(&sps))
        .pic_parameter_set_id(0)
        .pic_init_qp(26)
        .deblocking_filter_control_present_flag(true)
        .num_ref_idx_l0_default_active(1)
        .num_ref_idx_l1_default_active_minus1(0)
        .build();

    let mut raw = Vec::new();
    Synthesizer::<Sps, &mut Vec<u8>>::synthesize(3, &sps, &mut raw, true).unwrap();
    Synthesizer::<Pps, &mut Vec<u8>>::synthesize(3, &pps, &mut raw, true).unwrap();

    // (idr, frame_num, poc lsb, idr_pic_id)
    for (idr, frame_num, poc, idr_pic_id) in [(true, 0u32, 0u16, 1u16), (false, 1, 2, 0), (false, 5000, 10000, 0)] {
        let header = SliceHeaderBuilder::new(&pps)
            .slice_type(if idr { SliceType::I } else { SliceType::P })
            .first_mb_in_slice(0)
            .pic_order_cnt_lsb(poc)
            .idr_pic_id(idr_pic_id)
            .build();
        let mut buf = raw.clone();
        let start = buf.len();
        let bits = synthesize_slice_header(3, idr, frame_num, &sps, &pps, &header, &mut buf).unwrap() as usize;
        assert_eq!(buf.len() - start, bits.div_ceil(8));
        // Some slice data after the header, as the driver would write.
        buf.extend_from_slice(&[0xaa, 0x55, 0xaa]);

        let mut parser = Parser::default();
        let mut cursor = Cursor::new(&buf[..]);
        let mut slice = None;
        while let Ok(nalu) = Nalu::next(&mut cursor) {
            match nalu.header.type_ {
                NaluType::Sps => {
                    parser.parse_sps(&nalu).unwrap();
                }
                NaluType::Pps => {
                    parser.parse_pps(&nalu).unwrap();
                }
                NaluType::Slice | NaluType::SliceIdr => slice = Some(parser.parse_slice_header(nalu).unwrap()),
                t => panic!("unexpected {t:?}"),
            }
        }
        let slice = slice.unwrap();
        let h = &slice.header;
        assert_eq!(slice.nalu.header.type_, if idr { NaluType::SliceIdr } else { NaluType::Slice });
        assert_eq!(slice.nalu.header.ref_idc, 3);
        assert_eq!(h.slice_type, header.slice_type);
        assert_eq!(h.frame_num as u32, frame_num);
        assert_eq!(h.pic_order_cnt_lsb, poc);
        assert_eq!(h.idr_pic_id, if idr { idr_pic_id } else { 0 });
        // header_bit_size counts from the NAL header byte, so everything but the 4-byte start code (32 bits).
        assert_eq!(h.header_bit_size + 32, bits, "idr={idr}");
    }
}
