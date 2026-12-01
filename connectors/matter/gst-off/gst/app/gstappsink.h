/* gst-off: see gst/gst.h. SPDX-License-Identifier: Apache-2.0 */
#pragma once

#include <gst/gst.h>

typedef struct _GstAppSink
{
    int unused;
} GstAppSink;
#define GST_APP_SINK(o) ((GstAppSink *) (o))

typedef struct
{
    void (*eos)(GstAppSink * appsink, gpointer user_data);
    GstFlowReturn (*new_preroll)(GstAppSink * appsink, gpointer user_data);
    GstFlowReturn (*new_sample)(GstAppSink * appsink, gpointer user_data);
    gpointer _gst_reserved[4];
} GstAppSinkCallbacks;

static inline void gst_app_sink_set_callbacks(GstAppSink *, GstAppSinkCallbacks *, gpointer, GDestroyNotify) {}
static inline GstSample * gst_app_sink_pull_sample(GstAppSink *)
{
    return nullptr;
}
static inline GstSample * gst_app_sink_try_pull_sample(GstAppSink *, GstClockTime)
{
    return nullptr;
}
