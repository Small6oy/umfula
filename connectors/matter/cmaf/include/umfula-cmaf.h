/*
 * umfula-cmaf: CMAF/DASH writer for the Matter camera's push-AV clip recorder (Rust, connectors/matter/cmaf).
 * Writes what FFmpeg's DASH muxer wrote for the recorder: #__<n>__#.init, #__<n>__#segment_<NNNN>.m4s (video n=0,
 * then audio) and index.mpd, each file as <name>.tmp renamed when complete.
 *
 * SPDX-License-Identifier: MIT
 */
#pragma once

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct UmfulaCmaf UmfulaCmaf;

typedef struct
{
    uint8_t has_video;
    uint8_t has_audio;
    uint32_t width;
    uint32_t height;
    uint32_t frame_rate;
    uint32_t video_bitrate;
    uint32_t audio_rate; /* time base of audio timestamps (1/rate), and the captured rate */
    uint32_t audio_channels;
    uint32_t audio_bitrate;
    uint32_t segment_ms;
    uint32_t chunk_ms; /* 0: one fragment per segment */
} UmfulaCmafConfig;

/* NULL on error. */
UmfulaCmaf * umfula_cmaf_open(const char * dir, const UmfulaCmafConfig * cfg);
/* One H.264 access unit (Annex-B) or Opus packet; pts in 1/90000 (video) or 1/audio_rate (audio). 0 on success. */
int umfula_cmaf_write(UmfulaCmaf * w, uint8_t video, const uint8_t * data, size_t len, int64_t pts, uint8_t key);
/* Writes the last segment and the final index.mpd, frees the writer. 0 on success. */
int umfula_cmaf_close(UmfulaCmaf * w);

#ifdef __cplusplus
}
#endif
