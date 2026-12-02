//! umfula-cmaf: the CMAF/DASH writer of umfula's Matter camera connector.
//!
//! The Matter SDK's camera example records push-AV clips with FFmpeg's DASH
//! muxer. Under umfula the recorder calls this instead (see
//! include/umfula-cmaf.h): it writes the same files (per-track init and
//! media segments, index.mpd), so the recorder's upload code is unchanged,
//! and the connector needs no FFmpeg.

pub mod dash;
pub mod mp4;

use std::ffi::{CStr, c_char};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;

/// Mirrors `UmfulaCmafConfig` in include/umfula-cmaf.h.
#[repr(C)]
pub struct UmfulaCmafConfig {
    pub has_video: u8,
    pub has_audio: u8,
    pub width: u32,
    pub height: u32,
    pub frame_rate: u32,
    pub video_bitrate: u32,
    pub audio_rate: u32,
    pub audio_channels: u32,
    pub audio_bitrate: u32,
    pub segment_ms: u32,
    pub chunk_ms: u32,
}

pub struct UmfulaCmaf(dash::Writer);

/// Opens a writer that puts its files in `dir`; null on error.
///
/// # Safety
/// `dir` is a NUL-terminated path and `cfg` points to a valid config.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn umfula_cmaf_open(dir: *const c_char, cfg: *const UmfulaCmafConfig) -> *mut UmfulaCmaf {
    if dir.is_null() || cfg.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: checked for null; the caller passes valid pointers.
    let (dir, c) = unsafe { (CStr::from_ptr(dir), &*cfg) };
    let Ok(dir) = dir.to_str() else { return std::ptr::null_mut() };
    let cfg = dash::Config {
        has_video: c.has_video != 0,
        has_audio: c.has_audio != 0,
        width: c.width,
        height: c.height,
        frame_rate: c.frame_rate,
        video_bitrate: c.video_bitrate,
        audio_rate: c.audio_rate,
        audio_channels: c.audio_channels,
        audio_bitrate: c.audio_bitrate,
        segment_ms: c.segment_ms.max(1),
        chunk_ms: c.chunk_ms,
    };
    match catch_unwind(|| dash::Writer::new(Path::new(dir), cfg)) {
        Ok(Ok(w)) => Box::into_raw(Box::new(UmfulaCmaf(w))),
        _ => std::ptr::null_mut(),
    }
}

/// Writes one video access unit (Annex-B) or Opus packet. `pts` is in the
/// stream's time base (1/90000 video, 1/audio_rate audio). 0 on success.
///
/// # Safety
/// `w` comes from umfula_cmaf_open; `data` points to `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn umfula_cmaf_write(w: *mut UmfulaCmaf, video: u8, data: *const u8, len: usize, pts: i64, key: u8) -> i32 {
    if w.is_null() || (data.is_null() && len > 0) {
        return -1;
    }
    // SAFETY: as documented above.
    let (w, data) = unsafe { (&mut *w, if len == 0 { &[][..] } else { std::slice::from_raw_parts(data, len) }) };
    match catch_unwind(AssertUnwindSafe(|| w.0.write(video != 0, data, pts, key != 0))) {
        Ok(Ok(())) => 0,
        _ => -1,
    }
}

/// Writes the last segment and the final MPD and frees the writer. 0 on success.
///
/// # Safety
/// `w` comes from umfula_cmaf_open and is not used afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn umfula_cmaf_close(w: *mut UmfulaCmaf) -> i32 {
    if w.is_null() {
        return -1;
    }
    // SAFETY: as documented above; ownership comes back here once.
    let mut w = unsafe { Box::from_raw(w) };
    match catch_unwind(AssertUnwindSafe(|| w.0.finish())) {
        Ok(Ok(())) => 0,
        _ => -1,
    }
}
