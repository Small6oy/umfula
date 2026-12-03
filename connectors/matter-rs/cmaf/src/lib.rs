//! umfula-cmaf: the CMAF/DASH writer of umfula's Matter camera connector (push-AV recordings).
//!
//! It writes what FFmpeg's DASH muxer wrote for the Matter SDK's clip recorder: per-track init and media
//! segments and index.mpd (see `dash`), so the connector needs no FFmpeg.

pub mod dash;
pub mod mp4;
