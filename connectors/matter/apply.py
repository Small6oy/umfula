#!/usr/bin/env python3
"""Applies umfula's changes to a connectedhomeip checkout (examples/camera-app/linux and the Linux storage paths).

Usage: apply.py <chip checkout> <dir with umfula-source.h/.cpp>
Idempotent: a tree that already has the changes is left as it is.
"""
import shutil
import sys
from pathlib import Path

chip, src = Path(sys.argv[1]), Path(sys.argv[2])
app = chip / "examples/camera-app/linux"


def edit(path, pairs, marker="UMFULA"):
    """Applies pairs unless the file already has `marker` (each block of changes has its own marker)."""
    p = chip / path if not str(path).startswith("/") else Path(path)
    s = p.read_text()
    if marker in s:
        return
    for old, new in pairs:
        if old not in s:
            sys.exit(f"{p}: anchor not found: {old[:70]!r}")
        s = s.replace(old, new, 1)
    p.write_text(s)


shutil.copy(src / "umfula-source.h", app / "include/umfula-source.h")
shutil.copy(src / "umfula-source.cpp", app / "src/umfula-source.cpp")

# Several camera-app instances run side by side under umfula (one per Matter client), each in its own folder:
# keep the chip_*.ini state files in the working directory instead of /tmp.
edit("src/platform/Linux/CHIPLinuxStorage.h", [
    ('#ifndef FATCONFDIR\n#define FATCONFDIR "/tmp"', '#ifndef FATCONFDIR\n#define FATCONFDIR "." // UMFULA: per-instance state in the working directory'),
    ('#ifndef SYSCONFDIR\n#define SYSCONFDIR "/tmp"', '#ifndef SYSCONFDIR\n#define SYSCONFDIR "."'),
    ('#ifndef LOCALSTATEDIR\n#define LOCALSTATEDIR "/tmp"', '#ifndef LOCALSTATEDIR\n#define LOCALSTATEDIR "."'),
])

edit("examples/camera-app/linux/BUILD.gn", [
    ('"${chip_root}/examples/camera-app/linux/src/camera-device.cpp",', '"${chip_root}/examples/camera-app/linux/src/camera-device.cpp",\n    "${chip_root}/examples/camera-app/linux/src/umfula-source.cpp", # UMFULA'),
])

edit("examples/camera-app/linux/include/camera-device.h", [
    ('#include "default-media-controller.h"', '#include "default-media-controller.h"\n#include "umfula-source.h"\n#include <memory>'),
    ('    std::map<uint16_t, int64_t> mAudioStreamPtsOffsetMs;',
     '    std::map<uint16_t, int64_t> mAudioStreamPtsOffsetMs;\n'
     '    // UMFULA: under umfula, one pass-through source per started video stream (no capture, no encoding).\n'
     '    std::map<uint16_t, std::unique_ptr<UmfulaVideoSource>> mUmfulaVideo;\n'
     '    CameraError UmfulaCaptureSnapshot(const VideoResolutionStruct & resolution, ImageSnapshot & outImageSnapshot);'),
])

cpp = "examples/camera-app/linux/src/camera-device.cpp"
edit(cpp, [
    ('#include <gst/app/gstappsink.h>', '#include <condition_variable>\n#include <gst/app/gstappsink.h>\n#include <gst/app/gstappsrc.h> // UMFULA'),
    # snapshots
    ('''                                          const VideoResolutionStruct & resolution, ImageSnapshot & outImageSnapshot)
{
''', '''                                          const VideoResolutionStruct & resolution, ImageSnapshot & outImageSnapshot)
{
    if (UmfulaVideoSource::Enabled())
    {
        return UmfulaCaptureSnapshot(resolution, outImageSnapshot);
    }
'''),
    # video start
    ('''    if (it == mVideoStreams.end())
    {
        return CameraError::ERROR_VIDEO_STREAM_START_FAILED;
    }
''', '''    if (it == mVideoStreams.end())
    {
        return CameraError::ERROR_VIDEO_STREAM_START_FAILED;
    }

    if (UmfulaVideoSource::Enabled())
    {
        // Under umfula: the camera's own H.264 passes through. A small allocation uses the camera's sub stream
        // when umfula maps one.
        const char * ring = (allocatedStream.maxResolution.width <= k720pResolutionWidth &&
                             !UmfulaVideoSource::StreamFor("sub").empty())
            ? "sub"
            : "main";
        auto source = std::make_unique<UmfulaVideoSource>();
        bool ok     = source->Start(ring, [this, streamID](const uint8_t * data, size_t size, int64_t ts, bool) {
            DistributeVideoIfCurrentGeneration(data, size, streamID, ts, GetPrivacyZoneGeneration());
        });
        if (!ok)
        {
            return CameraError::ERROR_VIDEO_STREAM_START_FAILED;
        }
        mUmfulaVideo[streamID] = std::move(source);
        mCurrentVideoFrameRate = k30fpsVideoFrameRate;
        ChipLogProgress(Camera, "Video stream %u from umfula (%s)", streamID, ring);
        return CameraError::SUCCESS;
    }
'''),
    # video stop
    ('''    if (it == mVideoStreams.end())
    {
        return CameraError::ERROR_VIDEO_STREAM_STOP_FAILED;
    }
''', '''    if (it == mVideoStreams.end())
    {
        return CameraError::ERROR_VIDEO_STREAM_STOP_FAILED;
    }

    if (auto u = mUmfulaVideo.find(streamID); u != mUmfulaVideo.end())
    {
        mUmfulaVideo.erase(u); // stops the source
        ChipLogProgress(Camera, "Video stream %u from umfula stopped", streamID);
        return CameraError::SUCCESS;
    }
'''),
    # audio start / stop: no audio under umfula yet (no re-encoding)
    ('''        ChipLogError(Camera, "Audio streamID : %u not found", streamID);
        return CameraError::ERROR_AUDIO_STREAM_START_FAILED;
    }
''', '''        ChipLogError(Camera, "Audio streamID : %u not found", streamID);
        return CameraError::ERROR_AUDIO_STREAM_START_FAILED;
    }

    if (UmfulaVideoSource::Enabled())
    {
        ChipLogProgress(Camera, "Audio stream %u: no audio under umfula yet", streamID);
        return CameraError::SUCCESS;
    }
'''),
    ('''    if (it == mAudioStreams.end())
    {
        return CameraError::ERROR_AUDIO_STREAM_STOP_FAILED;
    }
''', '''    if (it == mAudioStreams.end())
    {
        return CameraError::ERROR_AUDIO_STREAM_STOP_FAILED;
    }

    if (UmfulaVideoSource::Enabled())
    {
        return CameraError::SUCCESS;
    }
'''),
    # sensor size from the real stream
    ('''                                                         chip::Optional<uint16_t>(30) }; // Typical numbers for Pi camera.
''', '''                                                         chip::Optional<uint16_t>(30) }; // Typical numbers for Pi camera.
    static bool umfulaChecked = false;
    if (!umfulaChecked && UmfulaVideoSource::Enabled())
    {
        umfulaChecked = true;
        std::string codec;
        uint16_t w = 0, h = 0;
        if (UmfulaVideoSource::Describe("main", codec, w, h) && w > 0 && h > 0)
        {
            videoSensorParams.sensorWidth  = w;
            videoSensorParams.sensorHeight = h;
            videoSensorParams.maxFPS       = k30fpsVideoFrameRate;
        }
    }
'''),
])

# Snapshot streams: under umfula there is no capture pipeline to keep running; snapshots are taken on request.
edit(cpp, [
    ('''        ChipLogError(Camera, "Snapshot streamID : %u not found", streamID);
        return CameraError::ERROR_SNAPSHOT_STREAM_START_FAILED;
    }
''', '''        ChipLogError(Camera, "Snapshot streamID : %u not found", streamID);
        return CameraError::ERROR_SNAPSHOT_STREAM_START_FAILED;
    }

    if (UmfulaVideoSource::Enabled()) // UMFULA-SNAPSTREAM: snapshots are taken on request
    {
        return CameraError::SUCCESS;
    }
'''),
    ('''    if (it == mSnapshotStreams.end())
    {
        return CameraError::ERROR_SNAPSHOT_STREAM_STOP_FAILED;
    }
''', '''    if (it == mSnapshotStreams.end())
    {
        return CameraError::ERROR_SNAPSHOT_STREAM_STOP_FAILED;
    }

    if (UmfulaVideoSource::Enabled())
    {
        return CameraError::SUCCESS;
    }
'''),
], marker="UMFULA-SNAPSTREAM")

# The snapshot helper goes at the end of the file.
p = chip / cpp
s = p.read_text()
if "CameraDevice::UmfulaCaptureSnapshot" not in s:
    s += '''
// UMFULA: a snapshot under umfula. Takes the next key frame of the camera's stream (sub when mapped, as it is
// smaller) and decodes it to JPEG at the requested size. Runs only when a controller asks for a snapshot.
CameraError CameraDevice::UmfulaCaptureSnapshot(const VideoResolutionStruct & resolution, ImageSnapshot & outImageSnapshot)
{
    std::mutex m;
    std::condition_variable cv;
    std::vector<uint8_t> key;
    {
        UmfulaVideoSource source;
        const char * ring = UmfulaVideoSource::StreamFor("sub").empty() ? "main" : "sub";
        if (!source.Start(ring, [&](const uint8_t * data, size_t size, int64_t, bool isKey) {
                std::lock_guard<std::mutex> lock(m);
                if (isKey && key.empty())
                {
                    key.assign(data, data + size);
                    cv.notify_all();
                }
            }))
        {
            return CameraError::ERROR_CAPTURE_SNAPSHOT_FAILED;
        }
        std::unique_lock<std::mutex> lock(m);
        cv.wait_for(lock, std::chrono::seconds(6), [&] { return !key.empty(); });
    } // the source stops here
    if (key.empty())
    {
        ChipLogError(Camera, "umfula snapshot: no key frame within 6 s");
        return CameraError::ERROR_CAPTURE_SNAPSHOT_FAILED;
    }

    uint16_t w = resolution.width ? resolution.width : 640, h = resolution.height ? resolution.height : 360;
    std::string desc = "appsrc name=src caps=video/x-h264,stream-format=byte-stream,alignment=au ! "
                       "avdec_h264 ! videoconvert ! videoscale ! video/x-raw,width=" +
        std::to_string(w) + ",height=" + std::to_string(h) + " ! jpegenc quality=85 ! appsink name=sink sync=false";
    GError * err          = nullptr;
    GstElement * pipeline = gst_parse_launch(desc.c_str(), &err);
    if (pipeline == nullptr)
    {
        ChipLogError(Camera, "umfula snapshot pipeline: %s", err ? err->message : "unknown");
        if (err)
            g_error_free(err);
        return CameraError::ERROR_CAPTURE_SNAPSHOT_FAILED;
    }
    GstElement * appsrc  = gst_bin_get_by_name(GST_BIN(pipeline), "src");
    GstElement * appsink = gst_bin_get_by_name(GST_BIN(pipeline), "sink");
    gst_element_set_state(pipeline, GST_STATE_PLAYING);
    GstBuffer * buf = gst_buffer_new_allocate(nullptr, key.size(), nullptr);
    gst_buffer_fill(buf, 0, key.data(), key.size());
    gst_app_src_push_buffer(GST_APP_SRC(appsrc), buf); // takes the buffer
    gst_app_src_end_of_stream(GST_APP_SRC(appsrc));
    GstSample * sample = gst_app_sink_try_pull_sample(GST_APP_SINK(appsink), 5 * GST_SECOND);
    CameraError result = CameraError::ERROR_CAPTURE_SNAPSHOT_FAILED;
    if (sample != nullptr)
    {
        GstBuffer * out = gst_sample_get_buffer(sample);
        GstMapInfo map;
        if (out != nullptr && gst_buffer_map(out, &map, GST_MAP_READ))
        {
            outImageSnapshot.data.assign(map.data, map.data + map.size);
            outImageSnapshot.imageRes   = { w, h };
            outImageSnapshot.imageCodec = ImageCodecEnum::kJpeg;
            gst_buffer_unmap(out, &map);
            result = CameraError::SUCCESS;
            ChipLogProgress(Camera, "umfula snapshot: %u bytes, %ux%u", static_cast<unsigned>(map.size), w, h);
        }
        gst_sample_unref(sample);
    }
    else
    {
        ChipLogError(Camera, "umfula snapshot: no JPEG from the decoder");
    }
    gst_element_set_state(pipeline, GST_STATE_NULL);
    gst_object_unref(appsrc);
    gst_object_unref(appsink);
    gst_object_unref(pipeline);
    return result;
}
'''
    p.write_text(s)

print("applied")
