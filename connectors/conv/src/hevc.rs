//! H.265 encoding on VA-API, written here because the codec library umfula uses (cros-codecs) has
//! no H.265 encoder for VA-API.
//!
//! Low delay: an IDR where the input had a key frame, otherwise P pictures that refer to the
//! picture before. One slice per picture, 32x32 coding tree blocks. The VPS, SPS, PPS and slice
//! headers are written here (packed headers) and the GPU writes the slice data. Rate control is
//! the driver's (VBR); it adjusts the quantiser per coding unit, so the QP in the slice header
//! (always the PPS's) stays true.

use std::rc::Rc;

use libva::bindings as va;
use libva::{BufferType, Context, Display, EncCodedBuffer, MappedCodedBuffer, Picture, Surface};

use crate::bits::{BitWriter, nal};
use crate::video::VideoSignal;

const CTB: u32 = 32;
const INIT_QP: i32 = 26;
const LOG2_MAX_POC_LSB: u32 = 8;

// NAL unit types.
const TRAIL_R: u8 = 1;
const IDR_W_RADL: u8 = 19;
const VPS: u8 = 32;
const SPS: u8 = 33;
const PPS: u8 = 34;

/// Everything the headers say about the stream.
#[derive(Clone, Debug, PartialEq)]
pub struct Params {
    /// Visible size.
    pub width: u32,
    pub height: u32,
    /// Coded size: the surfaces' size, a multiple of 16.
    pub coded_width: u32,
    pub coded_height: u32,
    pub fps: u32,
    pub signal: VideoSignal,
}

impl Params {
    fn level_idc(&self) -> u8 {
        // General level x 30 (H.265 Table A.8): 4.1 up to 1080p, 5.1 up to 4K, else 6.1.
        let samples = self.coded_width * self.coded_height;
        if samples <= 2_228_224 {
            123
        } else if samples <= 8_912_896 {
            153
        } else {
            183
        }
    }

    fn ctus(&self) -> u32 {
        self.coded_width.div_ceil(CTB) * self.coded_height.div_ceil(CTB)
    }
}

fn nal_header(kind: u8) -> [u8; 2] {
    // forbidden_zero_bit 0, nal_unit_type, nuh_layer_id 0, nuh_temporal_id_plus1 1
    [kind << 1, 1]
}

fn profile_tier_level(w: &mut BitWriter, level_idc: u8) {
    w.u(2, 0).flag(false).u(5, 1); // profile space 0, main tier, Main profile
    w.u(32, 0x6000_0000); // compatible with Main (1) and Main 10 (2)
    w.flag(true).flag(false).flag(false).flag(true); // progressive, not interlaced, packed: no, frame only
    w.u(32, 0).u(12, 0); // 43 reserved bits and general_inbld_flag
    w.u(8, level_idc as u64);
}

pub fn vps(p: &Params) -> Vec<u8> {
    let mut w = BitWriter::new();
    w.u(4, 0).flag(true).flag(true).u(6, 0).u(3, 0).flag(true).u(16, 0xffff);
    profile_tier_level(&mut w, p.level_idc());
    // Sub-layer ordering: a picture and its reference, no reordering.
    w.flag(true).ue(1).ue(0).ue(0);
    w.u(6, 0).ue(0).flag(false).flag(false).trailing();
    nal(&nal_header(VPS), &w.into_bytes())
}

pub fn sps(p: &Params) -> Vec<u8> {
    let mut w = BitWriter::new();
    w.u(4, 0).u(3, 0).flag(true);
    profile_tier_level(&mut w, p.level_idc());
    w.ue(0).ue(1); // sps id, 4:2:0
    w.ue(p.coded_width).ue(p.coded_height);
    let (right, bottom) = ((p.coded_width - p.width) / 2, (p.coded_height - p.height) / 2);
    w.flag(right > 0 || bottom > 0);
    if right > 0 || bottom > 0 {
        w.ue(0).ue(right).ue(0).ue(bottom);
    }
    w.ue(0).ue(0); // 8 bit
    w.ue(LOG2_MAX_POC_LSB - 4);
    w.flag(true).ue(1).ue(0).ue(0);
    w.ue(0).ue(2); // coding blocks 8 to 32
    w.ue(0).ue(3); // transform blocks 4 to 32
    w.ue(3).ue(3); // transform hierarchy depth inter, intra
    w.flag(false); // scaling lists
    w.flag(true); // asymmetric motion partitions
    w.flag(false); // sample adaptive offset
    w.flag(false); // PCM
    w.ue(0); // short-term reference picture sets: in the slice headers
    w.flag(false); // long-term references
    w.flag(false); // temporal motion vector prediction
    w.flag(false); // strong intra smoothing
    w.flag(true); // VUI
    vui(&mut w, p);
    w.flag(false).trailing();
    nal(&nal_header(SPS), &w.into_bytes())
}

fn vui(w: &mut BitWriter, p: &Params) {
    w.flag(true).u(8, 1); // square pixels
    w.flag(false); // overscan
    w.flag(true).u(3, 5).flag(p.signal.full_range); // video signal type: format unspecified
    match p.signal.colour {
        Some((primaries, transfer, matrix)) => {
            w.flag(true).u(8, primaries as u64).u(8, transfer as u64).u(8, matrix as u64);
        }
        None => {
            w.flag(false);
        }
    }
    w.flag(false).flag(false).flag(false).flag(false).flag(false); // chroma loc, neutral chroma, field, frame field, display window
    w.flag(true).u(32, 1).u(32, p.fps.max(1) as u64).flag(false).flag(false); // timing, no POC proportional, no HRD
    w.flag(false); // bitstream restriction
}

pub fn pps() -> Vec<u8> {
    let mut w = BitWriter::new();
    w.ue(0).ue(0); // pps id, sps id
    w.flag(false).flag(false).u(3, 0).flag(false).flag(false); // dependent slices, output flag, extra bits, sign hiding, cabac init
    w.ue(0).ue(0); // one reference by default
    w.se(INIT_QP - 26);
    w.flag(false).flag(false); // constrained intra, transform skip
    w.flag(true).ue(0); // cu_qp_delta (the driver's rate control), depth 0
    w.se(0).se(0).flag(false); // chroma QP offsets
    w.flag(false).flag(false).flag(false); // weighted pred, bipred, transquant bypass
    w.flag(false).flag(false); // tiles, entropy coding sync
    w.flag(false); // loop filter across slices
    w.flag(false); // deblocking control
    w.flag(false).flag(false); // scaling list, lists modification
    w.ue(0); // log2_parallel_merge_level_minus2
    w.flag(false).flag(false).trailing();
    nal(&nal_header(PPS), &w.into_bytes())
}

/// The slice header with its byte alignment (the GPU appends the slice data and does not add
/// the alignment itself). Returns the bytes and their length in bits.
pub fn slice_header(idr: bool, poc: u32) -> (Vec<u8>, u32) {
    let kind = if idr { IDR_W_RADL } else { TRAIL_R };
    let mut w = BitWriter::new();
    w.flag(true); // first slice segment in the picture
    if idr {
        w.flag(false); // no_output_of_prior_pics_flag
    }
    w.ue(0); // pps id
    w.ue(if idr { 2 } else { 1 }); // slice type I or P
    if !idr {
        w.u(LOG2_MAX_POC_LSB, (poc & ((1 << LOG2_MAX_POC_LSB) - 1)) as u64);
        // Short-term reference picture set, in the header: the picture before.
        w.flag(false).ue(1).ue(0).ue(0).flag(true);
        w.flag(false); // num_ref_idx_active_override_flag: one, as in the PPS
        w.ue(0); // five_minus_max_num_merge_cand
    }
    w.se(0); // slice_qp_delta
    w.trailing(); // byte_alignment(): a one, then zeros
    let out = nal(&nal_header(kind), &w.into_bytes());
    let bits = out.len() as u32 * 8;
    (out, bits)
}

#[repr(C)]
struct PackedHeaderParam {
    kind: u32,
    bit_length: u32,
    has_emulation_bytes: u8,
    va_reserved: [u32; 4],
}

const _: () = assert!(std::mem::size_of::<PackedHeaderParam>() == 28);

const PACKED_SEQUENCE: u32 = 1;
const PACKED_SLICE: u32 = 3;

pub struct Encoder {
    display: Rc<Display>,
    _config: libva::Config,
    context: Rc<Context>,
    p: Params,
    /// Reconstructed pictures: the current one and the one before.
    recon: Vec<Rc<Surface<()>>>,
    cur: usize,
    poc: u32,
    started: bool,
    bitrate: u32,
    max_bitrate: u32,
}

fn invalid() -> libva::PictureHEVC {
    libva::PictureHEVC::new(va::constants::VA_INVALID_SURFACE, 0, va::constants::VA_PICTURE_HEVC_INVALID)
}

impl Encoder {
    pub fn new(display: &Rc<Display>, p: Params, kbps: u32) -> anyhow::Result<Self> {
        use va::VAConfigAttribType as T;
        let attrs = vec![
            va::VAConfigAttrib { type_: T::VAConfigAttribRTFormat, value: va::constants::VA_RT_FORMAT_YUV420 },
            va::VAConfigAttrib { type_: T::VAConfigAttribRateControl, value: va::constants::VA_RC_VBR },
            va::VAConfigAttrib { type_: T::VAConfigAttribEncPackedHeaders, value: va::constants::VA_ENC_PACKED_HEADER_SEQUENCE | va::constants::VA_ENC_PACKED_HEADER_SLICE },
        ];
        let config = display.create_config(attrs, va::VAProfile::VAProfileHEVCMain, va::VAEntrypoint::VAEntrypointEncSlice)?;
        let recon_surfaces = display.create_surfaces(
            va::constants::VA_RT_FORMAT_YUV420,
            Some(va::constants::VA_FOURCC_NV12),
            p.coded_width,
            p.coded_height,
            Some(libva::UsageHint::USAGE_HINT_ENCODER),
            vec![(); 2],
        )?;
        let context = display.create_context(&config, p.coded_width, p.coded_height, Some(&recon_surfaces), true)?;
        let bitrate = kbps.saturating_mul(1000);
        Ok(Self {
            display: display.clone(),
            _config: config,
            context,
            p,
            recon: recon_surfaces.into_iter().map(Rc::new).collect(),
            cur: 0,
            poc: 0,
            started: false,
            bitrate,
            max_bitrate: bitrate.saturating_add(bitrate / 2),
        })
    }

    fn sequence(&self) -> BufferType {
        let seq_fields = libva::HEVCEncSeqFields::new(1, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0);
        let vui = libva::HevcEncVuiFields::new(1, 0, 0, 1, 0, 0, 1, 0, 15, 15);
        BufferType::EncSequenceParameter(libva::EncSequenceParameter::HEVC(libva::EncSequenceParameterBufferHEVC::new(
            1,
            self.p.level_idc(),
            0,
            0,
            0,
            1,
            self.max_bitrate,
            self.p.coded_width as u16,
            self.p.coded_height as u16,
            &seq_fields,
            0,
            2,
            0,
            3,
            3,
            3,
            0,
            0,
            0,
            0,
            Some(vui),
            1,
            1,
            1,
            1,
            self.p.fps.max(1),
            0,
            0,
            0,
            &libva::HevcEncSeqSccFields::new(0),
        )))
    }

    fn rate_control(&self) -> Vec<BufferType> {
        let flags = libva::RcFlags::new(1, 1, 1, 0, 0, 0, 0, 0, 0);
        let target = (self.bitrate as u64 * 100 / self.max_bitrate.max(1) as u64) as u32;
        vec![
            BufferType::EncMiscParameter(libva::EncMiscParameter::RateControl(libva::EncMiscParameterRateControl::new(
                self.max_bitrate,
                target,
                1000,
                INIT_QP as u32,
                10,
                0,
                flags,
                0,
                51,
                0,
                0,
            ))),
            BufferType::EncMiscParameter(libva::EncMiscParameter::FrameRate(libva::EncMiscParameterFrameRate::new(self.p.fps.max(1), 0))),
            // HRD: one second of the peak rate, starting half full (FFmpeg vaapi_encode sends it too).
            // Before 2026-12-04 there was none and rate control only went with IDRs: 2560x1440@25
            // came out at ~40 Mbit/s for a 2 Mbit/s plan, i.e. the encoder stayed near INIT_QP.
            BufferType::EncMiscParameter(libva::EncMiscParameter::HRD(libva::EncMiscParameterHRD::new(
                self.max_bitrate / 2,
                self.max_bitrate,
            ))),
        ]
    }

    /// Raw libva: a packed header (parameter and data buffers) rendered into the picture being
    /// built. The buffers are destroyed after the picture.
    fn packed(&self, kind: u32, data: &[u8], bits: u32, ids: &mut Vec<u32>) -> anyhow::Result<()> {
        let dpy = self.display.handle();
        let ctx = self.context.id();
        let mut param = PackedHeaderParam { kind, bit_length: bits, has_emulation_bytes: 1, va_reserved: [0; 4] };
        let (mut pid, mut did) = (0u32, 0u32);
        // SAFETY: valid display and context; libva copies the given memory into its buffers.
        unsafe {
            check(va::vaCreateBuffer(dpy, ctx, va::VABufferType::VAEncPackedHeaderParameterBufferType, std::mem::size_of::<PackedHeaderParam>() as u32, 1, &mut param as *mut _ as *mut _, &mut pid), "packed header")?;
            ids.push(pid);
            check(va::vaCreateBuffer(dpy, ctx, va::VABufferType::VAEncPackedHeaderDataBufferType, data.len() as u32, 1, data.as_ptr() as *mut _, &mut did), "packed header data")?;
            ids.push(did);
        }
        Ok(())
    }

    /// Encodes one picture (an NV12 surface of the coded size). Returns the access unit, Annex-B,
    /// with VPS, SPS and PPS in front of every IDR.
    /// A new bitrate, used from the next picture (rate-control parameters go with every picture).
    pub fn set_kbps(&mut self, kbps: u32) {
        self.bitrate = kbps.saturating_mul(1000);
        self.max_bitrate = self.bitrate.saturating_add(self.bitrate / 2);
    }

    pub fn encode(&mut self, input: Rc<Surface<()>>, idr: bool) -> anyhow::Result<Vec<u8>> {
        let idr = idr || !self.started;
        self.started = true;
        if idr {
            self.poc = 0;
        } else {
            self.poc = self.poc.wrapping_add(1);
        }
        let prev = 1 - self.cur;
        let recon = self.recon[self.cur].clone();
        let coded = self.context.create_enc_coded(((self.p.coded_width * self.p.coded_height * 3 / 2) as usize).max(1 << 20))?;

        let current = libva::PictureHEVC::new(recon.id(), self.poc as i32, 0);
        let refs: [libva::PictureHEVC; 15] = std::array::from_fn(|i| {
            if i == 0 && !idr {
                libva::PictureHEVC::new(self.recon[prev].id(), self.poc as i32 - 1, va::constants::VA_PICTURE_HEVC_RPS_ST_CURR_BEFORE)
            } else {
                invalid()
            }
        });
        let pic_fields = libva::HEVCEncPicFields::new(idr as u32, if idr { 1 } else { 2 }, 1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0);
        let picture = libva::EncPictureParameterBufferHEVC::new(
            current,
            refs,
            coded.id(),
            0xff,
            0,
            INIT_QP as u8,
            0,
            0,
            0,
            0,
            0,
            [0; 19],
            [0; 21],
            0,
            0,
            0,
            0,
            0,
            if idr { IDR_W_RADL } else { TRAIL_R },
            &pic_fields,
            0,
            0,
            &libva::HevcEncPicSccFields::new(0),
        );
        let list0: [libva::PictureHEVC; 15] = std::array::from_fn(|i| {
            if i == 0 && !idr {
                libva::PictureHEVC::new(self.recon[prev].id(), self.poc as i32 - 1, va::constants::VA_PICTURE_HEVC_RPS_ST_CURR_BEFORE)
            } else {
                invalid()
            }
        });
        let list1: [libva::PictureHEVC; 15] = std::array::from_fn(|_| invalid());
        let slice_fields = libva::HevcEncSliceFields::new(1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1);
        let slice = libva::EncSliceParameterBufferHEVC::new(
            0,
            self.p.ctus(),
            if idr { 2 } else { 1 },
            0,
            0,
            0,
            list0,
            list1,
            0,
            0,
            [0; 15],
            [0; 15],
            [[0; 2]; 15],
            [[0; 2]; 15],
            [0; 15],
            [0; 15],
            [[0; 2]; 15],
            [[0; 2]; 15],
            5,
            0,
            0,
            0,
            0,
            0,
            &slice_fields,
            0,
            0,
        );

        let mut pic = Picture::new(self.poc as u64, self.context.clone(), input);
        if idr {
            pic.add_buffer(self.context.create_buffer(self.sequence())?);
        }
        // Rate control with every picture, as cros-codecs does for H.264.
        for b in self.rate_control() {
            pic.add_buffer(self.context.create_buffer(b)?);
        }
        pic.add_buffer(self.context.create_buffer(BufferType::EncPictureParameter(libva::EncPictureParameter::HEVC(picture)))?);
        pic.add_buffer(self.context.create_buffer(BufferType::EncSliceParameter(libva::EncSliceParameter::HEVC(slice)))?);

        let mut raw = Vec::new();
        let result = (|| -> anyhow::Result<Vec<u8>> {
            let pic = pic.begin().map_err(|e| anyhow::anyhow!("begin: {e}"))?;
            if idr {
                let mut headers = vps(&self.p);
                headers.extend(sps(&self.p));
                headers.extend(pps());
                self.packed(PACKED_SEQUENCE, &headers, headers.len() as u32 * 8, &mut raw)?;
            }
            let (sh, bits) = slice_header(idr, self.poc);
            self.packed(PACKED_SLICE, &sh, bits, &mut raw)?;
            // SAFETY: the buffers were created on this context; libva reads them until vaEndPicture.
            unsafe {
                check(va::vaRenderPicture(self.display.handle(), self.context.id(), raw.as_mut_ptr(), raw.len() as i32), "render packed headers")?;
            }
            let pic = pic.render().map_err(|e| anyhow::anyhow!("render: {e}"))?;
            let pic = pic.end().map_err(|e| anyhow::anyhow!("end: {e}"))?;
            pic.sync().map_err(|(e, _)| anyhow::anyhow!("sync: {e}"))?;
            let mapped = MappedCodedBuffer::new(&coded)?;
            let mut out = Vec::new();
            for seg in mapped.iter() {
                out.extend_from_slice(seg.buf);
            }
            Ok(out)
        })();
        for id in raw {
            // SAFETY: buffers created above on this display, not used any more.
            unsafe { va::vaDestroyBuffer(self.display.handle(), id) };
        }
        let _keep: &EncCodedBuffer = &coded;
        self.cur = prev;
        result
    }
}

fn check(status: i32, what: &str) -> anyhow::Result<()> {
    anyhow::ensure!(status == 0, "{what}: VA status {status}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params() -> Params {
        Params { width: 640, height: 360, coded_width: 640, coded_height: 368, fps: 25, signal: VideoSignal { full_range: true, colour: Some((1, 1, 1)) } }
    }

    #[test]
    fn headers_are_nal_units() {
        let p = params();
        for (data, kind) in [(vps(&p), VPS), (sps(&p), SPS), (pps(), PPS)] {
            assert_eq!(&data[..4], &[0, 0, 0, 1]);
            assert_eq!(data[4] >> 1, kind);
            assert_eq!(data[5], 1);
            assert_ne!(*data.last().unwrap(), 0, "ends with the stop bit");
        }
        assert_eq!(p.level_idc(), 123);
        assert_eq!(p.ctus(), 20 * 12);
    }

    #[test]
    fn slice_header_lengths() {
        // IDR: first 1, no_output 0, pps ue(0)=1, I ue(2)=011, qp se(0)=1 -> 7 bits after the NAL header.
        let (h, bits) = slice_header(true, 0);
        assert_eq!(&h[..6], &[0, 0, 0, 1, IDR_W_RADL << 1, 1]);
        assert_eq!(bits, 7 * 8);
        assert_eq!(h[6], 0b1010_1111, "seven bits, then the alignment one");
        // P: 1, ue0 1, ue1 010, poc 8 bits, rps 0 010 1 1 1, override 0, merge 1, qp 1 -> 1+1+3+8+1+3+1+1+1+1+1+1 = 23
        let (h, bits) = slice_header(false, 5);
        assert_eq!(bits, (6 + 3) * 8, "23 bits and the alignment one");
        assert_eq!(h.len(), 6 + 3);
    }
}
