/* gst-off: see gst/gst.h. SPDX-License-Identifier: Apache-2.0 */
#pragma once

#include <gst/gst.h>

typedef enum
{
    GST_VIDEO_FORMAT_UNKNOWN = 0,
    GST_VIDEO_FORMAT_I420    = 2,
} GstVideoFormat;

typedef struct _GstVideoInfo
{
    GstVideoFormat format;
    gint width;
    gint height;
} GstVideoInfo;
#define GST_VIDEO_INFO_FORMAT(i) ((i)->format)
#define GST_VIDEO_INFO_WIDTH(i) ((i)->width)
#define GST_VIDEO_INFO_HEIGHT(i) ((i)->height)

typedef struct _GstVideoFrame
{
    GstVideoInfo info;
    gpointer data[4];
    gint stride[4];
} GstVideoFrame;
#define GST_VIDEO_FRAME_WIDTH(f) GST_VIDEO_INFO_WIDTH(&(f)->info)
#define GST_VIDEO_FRAME_HEIGHT(f) GST_VIDEO_INFO_HEIGHT(&(f)->info)
#define GST_VIDEO_FRAME_PLANE_DATA(f, p) ((f)->data[p])
#define GST_VIDEO_FRAME_PLANE_STRIDE(f, p) ((f)->stride[p])

static inline void gst_video_info_init(GstVideoInfo * info)
{
    info->format = GST_VIDEO_FORMAT_UNKNOWN;
    info->width = info->height = 0;
}
static inline gboolean gst_video_info_from_caps(GstVideoInfo *, const GstCaps *)
{
    return FALSE;
}
static inline gboolean gst_video_frame_map(GstVideoFrame *, const GstVideoInfo *, GstBuffer *, GstMapFlags)
{
    return FALSE;
}
static inline void gst_video_frame_unmap(GstVideoFrame *) {}
static inline GstEvent * gst_video_event_new_downstream_force_key_unit(GstClockTime, GstClockTime, GstClockTime, gboolean, guint)
{
    return nullptr;
}
