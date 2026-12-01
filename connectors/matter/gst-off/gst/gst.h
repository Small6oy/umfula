/*
 * gst-off: GStreamer stand-in for the Matter camera-app under umfula.
 *
 * Under umfula the camera-app neither captures nor encodes nor decodes: video comes from umfula over the media
 * socket and snapshots are JPEGs umfula makes (SNAP). The stock capture, encoding, audio and privacy-mask code still
 * has to compile, so these headers declare the part of the GStreamer API it uses with nothing behind it: elements and
 * pipelines are never created (nullptr), state changes fail, maps fail. The stock code already treats those as
 * errors, so that code reports "could not create pipeline" instead of crashing, and the program does not link
 * libgstreamer (about 125 MB less in umfula's image). GLib itself stays real.
 *
 * Only the identifiers camera-device.cpp/.h use are here; a compile error after an SDK update names the next one.
 *
 * SPDX-License-Identifier: Apache-2.0
 */
#pragma once

#include <glib-object.h>
#include <stdint.h>

/* ---- basic types ---- */
typedef guint64 GstClockTime;
#define GST_SECOND ((GstClockTime) 1000000000)
#define GST_CLOCK_TIME_NONE ((GstClockTime) -1)

typedef struct _GstMiniObject
{
    int unused;
} GstMiniObject;
#define GST_MINI_OBJECT_CAST(o) ((GstMiniObject *) (o))

typedef struct _GstElement
{
    int unused;
} GstElement;
typedef struct _GstBin
{
    int unused;
} GstBin;
typedef struct _GstPad
{
    int unused;
} GstPad;
typedef struct _GstBus
{
    int unused;
} GstBus;
typedef struct _GstCaps
{
    int unused;
} GstCaps;
typedef struct _GstStructure
{
    int unused;
} GstStructure;
typedef struct _GstEvent
{
    int unused;
} GstEvent;
typedef struct _GstSample
{
    int unused;
} GstSample;

typedef struct _GstBuffer
{
    GstMiniObject mini_object;
    GstClockTime pts;
    GstClockTime dts;
    guint flags;
} GstBuffer;
#define GST_BUFFER_PTS(b) ((b)->pts)
#define GST_BUFFER_DTS(b) ((b)->dts)
#define GST_BUFFER_FLAG_HEADER (1u << 10)
#define GST_BUFFER_FLAG_IS_SET(b, f) (((b)->flags & (f)) != 0)

typedef enum
{
    GST_MESSAGE_ERROR   = 1 << 1,
    GST_MESSAGE_WARNING = 1 << 2,
} GstMessageType;
typedef struct _GstMessage
{
    GstMessageType type;
} GstMessage;
#define GST_MESSAGE_TYPE(m) ((m)->type)

typedef enum
{
    GST_STATE_VOID_PENDING = 0,
    GST_STATE_NULL         = 1,
    GST_STATE_READY        = 2,
    GST_STATE_PAUSED       = 3,
    GST_STATE_PLAYING      = 4,
} GstState;
typedef enum
{
    GST_STATE_CHANGE_FAILURE    = 0,
    GST_STATE_CHANGE_SUCCESS    = 1,
    GST_STATE_CHANGE_ASYNC      = 2,
    GST_STATE_CHANGE_NO_PREROLL = 3,
} GstStateChangeReturn;
typedef enum
{
    GST_FLOW_OK    = 0,
    GST_FLOW_ERROR = -5,
} GstFlowReturn;

typedef int GstMapFlags;
enum
{
    GST_MAP_READ  = 1 << 0,
    GST_MAP_WRITE = 1 << 1,
};
typedef struct _GstMapInfo
{
    guint8 * data;
    gsize size;
    gsize maxsize;
} GstMapInfo;

typedef enum
{
    GST_PAD_LINK_OK = 0,
    GST_PAD_LINK_REFUSED = -6,
} GstPadLinkReturn;
typedef int GstPadProbeType;
#define GST_PAD_PROBE_TYPE_BUFFER (1 << 4)
typedef enum
{
    GST_PAD_PROBE_DROP = 0,
    GST_PAD_PROBE_OK   = 1,
} GstPadProbeReturn;
typedef struct _GstPadProbeInfo
{
    GstPadProbeType type;
    gulong id;
    gpointer data;
} GstPadProbeInfo;
#define GST_PAD_PROBE_INFO_DATA(i) ((i)->data)
#define GST_PAD_PROBE_INFO_BUFFER(i) ((GstBuffer *) GST_PAD_PROBE_INFO_DATA(i))
typedef GstPadProbeReturn (*GstPadProbeCallback)(GstPad * pad, GstPadProbeInfo * info, gpointer user_data);

#define GST_TYPE_FRACTION G_TYPE_INT
#define GST_BIN(o) ((GstBin *) (o))

/* ---- functions: nothing is created, nothing runs ---- */
static inline void gst_init(int *, char ***) {}
static inline GstElement * gst_element_factory_make(const gchar *, const gchar *)
{
    return nullptr;
}
static inline GstElement * gst_pipeline_new(const gchar *)
{
    return nullptr;
}
static inline void gst_object_unref(gpointer) {}
static inline void gst_bin_add_many(GstBin *, GstElement *, ...) {}
static inline GstElement * gst_bin_get_by_name(GstBin *, const gchar *)
{
    return nullptr;
}
static inline gboolean gst_element_link_many(GstElement *, GstElement *, ...)
{
    return FALSE;
}
static inline GstStateChangeReturn gst_element_set_state(GstElement *, GstState)
{
    return GST_STATE_CHANGE_FAILURE;
}
static inline GstStateChangeReturn gst_element_get_state(GstElement *, GstState * state, GstState * pending, GstClockTime)
{
    if (state)
        *state = GST_STATE_NULL;
    if (pending)
        *pending = GST_STATE_VOID_PENDING;
    return GST_STATE_CHANGE_FAILURE;
}
static inline GstBus * gst_element_get_bus(GstElement *)
{
    return nullptr;
}
static inline GstPad * gst_element_get_static_pad(GstElement *, const gchar *)
{
    return nullptr;
}
static inline GstMessage * gst_bus_pop_filtered(GstBus *, GstMessageType)
{
    return nullptr;
}
static inline void gst_message_parse_error(GstMessage *, GError ** err, gchar ** debug)
{
    if (err)
        *err = nullptr;
    if (debug)
        *debug = nullptr;
}
static inline void gst_message_parse_warning(GstMessage *, GError ** err, gchar ** debug)
{
    gst_message_parse_error(nullptr, err, debug);
}
static inline void gst_message_unref(GstMessage *) {}

static inline GstCaps * gst_caps_new_simple(const char *, const char *, ...)
{
    return nullptr;
}
static inline GstCaps * gst_caps_new_empty()
{
    return nullptr;
}
static inline void gst_caps_unref(GstCaps *) {}
static inline GstStructure * gst_structure_new_empty(const gchar *)
{
    return nullptr;
}
static inline void gst_caps_append_structure(GstCaps *, GstStructure *) {}

static inline gboolean gst_pad_is_linked(GstPad *)
{
    return FALSE;
}
static inline GstPadLinkReturn gst_pad_link(GstPad *, GstPad *)
{
    return GST_PAD_LINK_REFUSED;
}
static inline GstCaps * gst_pad_get_current_caps(GstPad *)
{
    return nullptr;
}
static inline gulong gst_pad_add_probe(GstPad *, GstPadProbeType, GstPadProbeCallback, gpointer, GDestroyNotify)
{
    return 0;
}
static inline gboolean gst_pad_send_event(GstPad *, GstEvent *)
{
    return FALSE;
}

static inline GstBuffer * gst_buffer_make_writable(GstBuffer * b)
{
    return b;
}
static inline gboolean gst_buffer_map(GstBuffer *, GstMapInfo *, GstMapFlags)
{
    return FALSE;
}
static inline void gst_buffer_unmap(GstBuffer *, GstMapInfo *) {}
static inline GstBuffer * gst_sample_get_buffer(GstSample *)
{
    return nullptr;
}
static inline void gst_sample_unref(GstSample *) {}
static inline gpointer gst_mini_object_get_qdata(GstMiniObject *, GQuark)
{
    return nullptr;
}
static inline void gst_mini_object_set_qdata(GstMiniObject *, GQuark, gpointer data, GDestroyNotify destroy)
{
    if (destroy && data) // nothing keeps it, so hand it back at once
        destroy(data);
}
