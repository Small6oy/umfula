//! Picture size of an H.264 stream from its SDP (`sprop-parameter-sets`).

/// `(width, height)` from an H.264 `a=fmtp` line, when it carries the SPS.
pub fn size_from_fmtp(fmtp: &str) -> Option<(u32, u32)> {
    let sets = crate::sdp::fmtp_param(fmtp, "sprop-parameter-sets")?;
    sprop_nals(sets).into_iter().find(|n| n.first().map(|b| b & 0x1f) == Some(7)).and_then(|sps| sps_size(&sps))
}

/// The SPS and PPS an H.264 `a=fmtp` line carries.
pub fn parameter_sets_from_fmtp(fmtp: &str) -> Option<(Vec<u8>, Vec<u8>)> {
    let nals = sprop_nals(crate::sdp::fmtp_param(fmtp, "sprop-parameter-sets")?);
    let of = |t: u8| nals.iter().find(|n| n.first().map(|b| b & 0x1f) == Some(t)).cloned();
    Some((of(7)?, of(8)?))
}

/// The NAL units of a `sprop-*` value: base64 items separated by commas.
/// Some cameras put Annex-B start codes inside the base64 (one item holding
/// `00 00 00 01 SPS 00 00 00 01 PPS`, or a start code in front of each
/// item); those are split off, so every unit comes out bare (go2rtc #2730).
pub fn sprop_nals(value: &str) -> Vec<Vec<u8>> {
    value.split(',').filter_map(base64).flat_map(|b| split_annex_b(&b).into_iter().map(<[u8]>::to_vec).collect::<Vec<_>>()).collect()
}

/// Splits bytes on Annex-B start codes (`00 00 01`, `00 00 00 01`); zero
/// bytes in front of a start code belong to it. Bytes before the first start
/// code (or with none at all) are a unit too. Empty units are left out.
pub fn split_annex_b(data: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let (mut start, mut i) = (0, 0);
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            let mut end = i;
            while end > start && data[end - 1] == 0 {
                end -= 1;
            }
            if end > start {
                out.push(&data[start..end]);
            }
            i += 3;
            start = i;
        } else {
            i += 1;
        }
    }
    if start < data.len() {
        out.push(&data[start..]);
    }
    out
}

fn base64(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0);
    for c in s.trim().bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            _ => return None,
        };
        acc = acc << 6 | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

struct Bits {
    data: Vec<u8>,
    pos: usize,
}

impl Bits {
    fn bit(&mut self) -> Option<u32> {
        let b = *self.data.get(self.pos / 8)?;
        let v = (b >> (7 - self.pos % 8)) & 1;
        self.pos += 1;
        Some(v as u32)
    }
    fn bits(&mut self, n: u32) -> Option<u32> {
        (0..n).try_fold(0, |a, _| Some(a << 1 | self.bit()?))
    }
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some((1u32 << zeros) - 1 + self.bits(zeros)?)
    }
    fn se(&mut self) -> Option<i32> {
        let k = self.ue()?;
        Some(if k % 2 == 1 { k.div_ceil(2) as i32 } else { -((k / 2) as i32) })
    }
}

/// Removes emulation prevention bytes (00 00 03) after a NAL header of `skip` bytes.
fn rbsp(nal: &[u8], skip: usize) -> Vec<u8> {
    let mut data = Vec::with_capacity(nal.len());
    let mut zeros = 0;
    for &b in nal.get(skip..).unwrap_or(&[]) {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        data.push(b);
    }
    data
}

/// What an MP4 `hvcC` box repeats from an H.265 sequence parameter set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct H265Sps {
    /// general_profile_space .. general_level_idc: the 12 bytes of the
    /// general profile_tier_level, as they are in the SPS.
    pub profile_tier_level: [u8; 12],
    pub chroma_format: u32,
    pub luma_bits: u32,
    pub chroma_bits: u32,
    pub sub_layers: u32,
    pub temporal_id_nesting: bool,
    pub width: u32,
    pub height: u32,
}

/// Picture size from an H.265 sequence parameter set NAL unit (with its 2-byte header).
pub fn h265_sps_size(nal: &[u8]) -> Option<(u32, u32)> {
    h265_sps(nal).map(|s| (s.width, s.height))
}

/// Parses an H.265 sequence parameter set NAL unit (with its 2-byte header).
pub fn h265_sps(nal: &[u8]) -> Option<H265Sps> {
    if (nal.first()? >> 1) & 0x3f != 33 {
        return None;
    }
    let data = rbsp(nal, 2);
    let profile_tier_level: [u8; 12] = data.get(1..13)?.try_into().ok()?;
    let mut r = Bits { data, pos: 0 };
    r.bits(4)?; // vps id
    let sub_layers = r.bits(3)?;
    let temporal_id_nesting = r.bit()? == 1;
    // profile_tier_level: general part is 88 bits of profile plus 8 of level
    r.bits(32)?;
    r.bits(32)?;
    r.bits(32)?;
    let mut present = Vec::new();
    for _ in 0..sub_layers {
        present.push((r.bit()?, r.bit()?));
    }
    if sub_layers > 0 {
        for _ in sub_layers..8 {
            r.bits(2)?;
        }
    }
    for (profile, level) in present {
        if profile == 1 {
            r.bits(32)?;
            r.bits(32)?;
            r.bits(24)?;
        }
        if level == 1 {
            r.bits(8)?;
        }
    }
    r.ue()?; // sps id
    let chroma = r.ue()?;
    if chroma == 3 {
        r.bit()?;
    }
    let w = r.ue()?;
    let h = r.ue()?;
    let (mut cl, mut cr, mut ct, mut cb) = (0, 0, 0, 0);
    if r.bit()? == 1 {
        (cl, cr, ct, cb) = (r.ue()?, r.ue()?, r.ue()?, r.ue()?);
    }
    let (sub_w, sub_h) = match chroma {
        1 => (2, 2),
        2 => (2, 1),
        _ => (1, 1),
    };
    let luma_bits = r.ue()?.checked_add(8)?;
    let chroma_bits = r.ue()?.checked_add(8)?;
    Some(H265Sps {
        profile_tier_level,
        chroma_format: chroma,
        luma_bits,
        chroma_bits,
        sub_layers,
        temporal_id_nesting,
        width: w.checked_sub(cl.checked_add(cr)?.checked_mul(sub_w)?)?,
        height: h.checked_sub(ct.checked_add(cb)?.checked_mul(sub_h)?)?,
    })
}

/// Parses a sequence parameter set NAL unit (with its 1-byte header).
pub fn sps_size(nal: &[u8]) -> Option<(u32, u32)> {
    if nal.first()? & 0x1f != 7 {
        return None;
    }
    // Remove emulation prevention bytes (00 00 03).
    let mut data = Vec::with_capacity(nal.len());
    let mut zeros = 0;
    for &b in &nal[1..] {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        data.push(b);
    }
    let mut r = Bits { data, pos: 0 };
    let profile = r.bits(8)?;
    r.bits(16)?; // constraint flags, level
    r.ue()?; // sps id
    let mut chroma = 1;
    if matches!(profile, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135) {
        chroma = r.ue()?;
        if chroma == 3 {
            r.bit()?;
        }
        r.ue()?;
        r.ue()?;
        r.bit()?;
        if r.bit()? == 1 {
            for i in 0..if chroma == 3 { 12 } else { 8 } {
                if r.bit()? == 1 {
                    let size = if i < 6 { 16 } else { 64 };
                    let (mut last, mut next) = (8i32, 8i32);
                    for _ in 0..size {
                        if next != 0 {
                            next = (last + r.se()?.rem_euclid(256)) % 256;
                        }
                        if next != 0 {
                            last = next;
                        }
                    }
                }
            }
        }
    }
    r.ue()?; // log2_max_frame_num
    match r.ue()? {
        0 => {
            r.ue()?;
        }
        1 => {
            r.bit()?;
            r.se()?;
            r.se()?;
            for _ in 0..r.ue()? {
                r.se()?;
            }
        }
        _ => {}
    }
    r.ue()?; // max_num_ref_frames
    r.bit()?;
    let w_mbs = r.ue()?.checked_add(1)?;
    let h_units = r.ue()?.checked_add(1)?;
    let frame_mbs_only = r.bit()?;
    if frame_mbs_only == 0 {
        r.bit()?;
    }
    r.bit()?;
    let (mut cl, mut cr, mut ct, mut cb) = (0, 0, 0, 0);
    if r.bit()? == 1 {
        (cl, cr, ct, cb) = (r.ue()?, r.ue()?, r.ue()?, r.ue()?);
    }
    let (sub_w, sub_h) = match chroma {
        0 | 3 => (1, 1),
        1 => (2, 2),
        _ => (2, 1),
    };
    let crop_x = if chroma == 0 { 1 } else { sub_w };
    let crop_y = (if chroma == 0 { 1 } else { sub_h }) * (2 - frame_mbs_only);
    let w = w_mbs.checked_mul(16)?.checked_sub(cl.checked_add(cr)?.checked_mul(crop_x)?)?;
    let h = h_units.checked_mul(16 * (2 - frame_mbs_only))?.checked_sub(ct.checked_add(cb)?.checked_mul(crop_y)?)?;
    Some((w, h))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_from_real_fmtp_lines() {
        // From the streams on .5 (2026-12-01): a Thingino T41 main stream (High, 2560x1440) and a
        // wyze-bridge stream (Main profile).
        let t41 = "packetization-mode=1;profile-level-id=640033;sprop-parameter-sets=J2QAM60AzoAoALWm4CAg3gAAAwACAAADAGRgQAAtxsAAESqP//gU,KO48sA==";
        assert_eq!(size_from_fmtp(t41), Some((2560, 1440)));
        let sub = "packetization-mode=1;profile-level-id=640033;sprop-parameter-sets=J2QAM60AzoCgL/lm4CAg3gAAAwACAAADAGRgQAD0JAAFuN//+BQ=,KO48sA==";
        assert_eq!(size_from_fmtp(sub), Some((640, 360)));
        let bridge = "packetization-mode=1;profile-level-id=4d0032;sprop-parameter-sets=J00AMudAUBf8s1AQEB8AAAMAAQAAAwAoM1AE4gB1N//wKA==,KO48gA==";
        assert_eq!(size_from_fmtp(bridge), Some((640, 360)));
        assert_eq!(size_from_fmtp("packetization-mode=1"), None);
    }

    /// An H.265 SPS from an x265 encode of a 640x360 test picture.
    const H265_SPS: &[u8] = &[
        0x42, 0x01, 0x01, 0x04, 0x08, 0x00, 0x00, 0x03, 0x00, 0x9e, 0x08, 0x00, 0x00, 0x03, 0x00, 0x00, 0x3f, 0x90, 0x00, 0xa0, 0x40,
        0x2d, 0x2c, 0xb2, 0xb3, 0x49, 0x26, 0x57, 0x80, 0xb7, 0x02, 0x02, 0x00, 0x04, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00, 0x00, 0x03,
        0x00, 0x14, 0x20,
    ];
    const T41: &str = "packetization-mode=1;profile-level-id=640033;sprop-parameter-sets=J2QAM60AzoAoALWm4CAg3gAAAwACAAADAGRgQAAtxsAAESqP//gU,KO48sA==";

    #[test]
    fn h265_sps_from_x265() {
        assert_eq!(h265_sps_size(H265_SPS), Some((640, 360)));
    }

    #[test]
    fn sprop_with_annex_b_start_codes() {
        use base64::Engine;
        let b64 = |b: &[u8]| base64::engine::general_purpose::STANDARD.encode(b);
        let (sps, pps) = parameter_sets_from_fmtp(T41).unwrap();
        let sc = |n: &[u8]| [&[0u8, 0, 0, 1][..], n].concat();
        // A start code in front of each item (go2rtc #2730), a three-byte one,
        // and both units in one item.
        for sets in [
            format!("{},{}", b64(&sc(&sps)), b64(&sc(&pps))),
            format!("{},{}", b64(&[&[0u8, 0, 1][..], &sps].concat()), b64(&pps)),
            b64(&[sc(&sps), sc(&pps)].concat()),
        ] {
            let fmtp = format!("packetization-mode=1;sprop-parameter-sets={sets}");
            assert_eq!(size_from_fmtp(&fmtp), Some((2560, 1440)), "{sets}");
            assert_eq!(parameter_sets_from_fmtp(&fmtp), Some((sps.clone(), pps.clone())), "{sets}");
        }
        // Spaces around the key and its value are fine too.
        assert_eq!(size_from_fmtp(&T41.replace("sprop-parameter-sets=", " sprop-parameter-sets = ")), Some((2560, 1440)));
    }

    #[test]
    fn split_annex_b_units() {
        assert_eq!(split_annex_b(&[0x67, 1, 2]), vec![&[0x67, 1, 2][..]]);
        assert_eq!(split_annex_b(&[0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 2]), vec![&[0x67, 1][..], &[0x68, 2][..]]);
        // Zero bytes between units go with the start code.
        assert_eq!(split_annex_b(&[0, 0, 1, 0x67, 1, 0, 0, 0, 0, 1, 0x68]), vec![&[0x67, 1][..], &[0x68][..]]);
        assert!(split_annex_b(&[0, 0, 1]).is_empty());
        assert!(split_annex_b(&[]).is_empty());
    }

    /// Parsers of camera SDP and SPS never panic on mangled input (a test
    /// build also panics on integer overflow).
    #[test]
    fn mangled_input_never_panics() {
        let mut m = crate::mangle::Mangler::new(0x2a30);
        let (sps, _) = parameter_sets_from_fmtp(T41).unwrap();
        for _ in 0..30_000 {
            let s = m.bytes(&sps);
            let _ = sps_size(&s);
            let h = m.bytes(H265_SPS);
            let _ = h265_sps(&h);
            let _ = split_annex_b(&s);
            let f = m.text(T41);
            let _ = size_from_fmtp(&f);
            let _ = parameter_sets_from_fmtp(&f);
        }
    }
}
