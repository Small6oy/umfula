/*
 * av-lite: the few FFmpeg declarations the Matter camera's push-AV recorder still uses under umfula.
 *
 * The recorder (pushav-clip-recorder.cpp) queues media as AVPackets with AVRational time bases, and the transport
 * names codecs by AVCodecID. The muxing itself is umfula-cmaf (Rust, connectors/matter/cmaf), so FFmpeg is not linked:
 * these headers give the types and the packet helpers, with the same names and meaning. Anything else from FFmpeg
 * fails to compile, which is intended: an SDK update that uses more of it needs a look.
 *
 * SPDX-License-Identifier: Apache-2.0
 */
#pragma once

#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#define AV_VERSION_INT(a, b, c) ((a) << 16 | (b) << 8 | (c))
/* FFmpeg 6.1, the API the recorder was written against. */
#define LIBAVCODEC_VERSION_INT AV_VERSION_INT(60, 31, 102)

#define AV_NOPTS_VALUE ((int64_t) UINT64_C(0x8000000000000000))
#define AV_PKT_FLAG_KEY 0x0001

enum AVCodecID
{
    AV_CODEC_ID_NONE = 0,
    AV_CODEC_ID_H264 = 27,
    AV_CODEC_ID_OPUS = 86076,
};

enum AVMediaType
{
    AVMEDIA_TYPE_UNKNOWN = -1,
    AVMEDIA_TYPE_VIDEO   = 0,
    AVMEDIA_TYPE_AUDIO   = 1,
};

typedef struct AVRational
{
    int num;
    int den;
} AVRational;

typedef struct AVPacket
{
    uint8_t * data;
    int size;
    int64_t pts;
    int64_t dts;
    int64_t pos;
    int flags;
    int stream_index;
} AVPacket;

/* Kept as members of the recorder, never created. */
typedef struct AVFormatContext AVFormatContext;
typedef struct AVStream AVStream;
typedef struct AVCodecContext AVCodecContext;
typedef struct AVDictionary AVDictionary;

static inline void * av_malloc(size_t size)
{
    return malloc(size ? size : 1);
}

static inline void av_free(void * p)
{
    free(p);
}

static inline AVPacket * av_packet_alloc(void)
{
    AVPacket * p = (AVPacket *) calloc(1, sizeof(AVPacket));
    if (p)
    {
        p->pts = p->dts = AV_NOPTS_VALUE;
        p->pos          = -1;
    }
    return p;
}

static inline void av_packet_unref(AVPacket * p)
{
    if (p)
    {
        free(p->data);
        p->data = NULL;
        p->size = 0;
    }
}

static inline void av_packet_free(AVPacket ** pp)
{
    if (pp && *pp)
    {
        av_packet_unref(*pp);
        free(*pp);
        *pp = NULL;
    }
}

/* a * bq / cq, rounded to nearest with halves away from zero (FFmpeg's default AV_ROUND_NEAR_INF). */
static inline int64_t av_rescale_q(int64_t a, AVRational bq, AVRational cq)
{
    __int128 b = (__int128) a * bq.num * cq.den;
    __int128 c = (__int128) bq.den * cq.num;
    if (c <= 0)
        return AV_NOPTS_VALUE;
    __int128 r = b >= 0 ? (b + c / 2) / c : -((-b + c / 2) / c);
    return (int64_t) r;
}
