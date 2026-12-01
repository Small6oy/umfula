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

# mDNS: the SDK listens on every interface that is up. On a container host that is dozens of Docker bridges and veth
# pairs, each costing a socket, until the app runs out of them (CHIP_ERROR_ENDPOINT_POOL_FULL) and cannot even accept
# the TCP connection a snapshot needs. Skip container plumbing.
edit("src/lib/dnssd/minimal_mdns/AddressPolicy_DefaultImpl.cpp", [
    ('''    // skip IEEE 802.15.4 / Thread interfaces''', '''    // UMFULA: skip container plumbing (Docker bridges, veth pairs, libvirt); see connectors/matter/apply.py.
    if (strncmp(name, "veth", 4) == 0 || strncmp(name, "docker", 6) == 0 || strncmp(name, "br-", 3) == 0 ||
        strncmp(name, "virbr", 5) == 0)
    {
        return false;
    }

    // skip IEEE 802.15.4 / Thread interfaces'''),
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
if "UmfulaDecodeToJpeg" not in s:
    if "CameraDevice::UmfulaCaptureSnapshot" in s:  # older version of the helper: replace it
        s = s[: s.index("\n// UMFULA: a snapshot under umfula.")] + "\n"
    s += '''
// UMFULA: decodes one H.264 key frame (Annex-B, with SPS/PPS) and encodes it as JPEG at w x h (letterboxed).
static constexpr size_t kUmfulaMaxSnapshotBytes = 60000;
static bool UmfulaDecodeToJpeg(const std::vector<uint8_t> & key, uint16_t w, uint16_t h, int quality, std::vector<uint8_t> & out)
{
    std::string desc = "appsrc name=src caps=video/x-h264,stream-format=byte-stream,alignment=au ! avdec_h264 ! videoconvert ! "
                       "videoscale add-borders=true ! video/x-raw,width=" +
        std::to_string(w) + ",height=" + std::to_string(h) + " ! jpegenc quality=" + std::to_string(quality) +
        " ! appsink name=sink sync=false";
    GError * err          = nullptr;
    GstElement * pipeline = gst_parse_launch(desc.c_str(), &err);
    if (pipeline == nullptr)
    {
        ChipLogError(Camera, "umfula snapshot pipeline: %s", err ? err->message : "unknown");
        if (err)
            g_error_free(err);
        return false;
    }
    GstElement * appsrc  = gst_bin_get_by_name(GST_BIN(pipeline), "src");
    GstElement * appsink = gst_bin_get_by_name(GST_BIN(pipeline), "sink");
    gst_element_set_state(pipeline, GST_STATE_PLAYING);
    GstBuffer * buf = gst_buffer_new_allocate(nullptr, key.size(), nullptr);
    gst_buffer_fill(buf, 0, key.data(), key.size());
    gst_app_src_push_buffer(GST_APP_SRC(appsrc), buf); // takes the buffer
    gst_app_src_end_of_stream(GST_APP_SRC(appsrc));
    GstSample * sample = gst_app_sink_try_pull_sample(GST_APP_SINK(appsink), 5 * GST_SECOND);
    bool ok            = false;
    if (sample != nullptr)
    {
        GstBuffer * jpeg = gst_sample_get_buffer(sample);
        GstMapInfo map;
        if (jpeg != nullptr && gst_buffer_map(jpeg, &map, GST_MAP_READ))
        {
            out.assign(map.data, map.data + map.size);
            gst_buffer_unmap(jpeg, &map);
            ok = true;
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
    return ok;
}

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
    // Matter caps a snapshot at about 62 KiB; lower the JPEG quality until the picture fits.
    CameraError result = CameraError::ERROR_CAPTURE_SNAPSHOT_FAILED;
    for (int quality : { 85, 70, 55, 40, 25 })
    {
        std::vector<uint8_t> jpeg;
        if (!UmfulaDecodeToJpeg(key, w, h, quality, jpeg))
        {
            break;
        }
        if (jpeg.size() <= kUmfulaMaxSnapshotBytes || quality == 25)
        {
            ChipLogProgress(Camera, "umfula snapshot: %u bytes, %ux%u, quality %d", static_cast<unsigned>(jpeg.size()), w, h,
                            quality);
            outImageSnapshot.data       = std::move(jpeg);
            outImageSnapshot.imageRes   = { w, h };
            outImageSnapshot.imageCodec = ImageCodecEnum::kJpeg;
            result                      = CameraError::SUCCESS;
            break;
        }
    }
    return result;
}
'''
    p.write_text(s)

# Video only while somebody watches. The SDK starts a video stream when a controller allocates it and stops it only
# on deallocation; Home Assistant keeps its allocation, so the camera would pull from umfula around the clock. Under
# umfula the stream is opened at allocation and plays only while a transport (WebRTC session, push recording) is
# registered for it.
edit("examples/camera-app/linux/include/camera-device.h", [
    ('    CameraError UmfulaCaptureSnapshot(const VideoResolutionStruct & resolution, ImageSnapshot & outImageSnapshot);',
     '    CameraError UmfulaCaptureSnapshot(const VideoResolutionStruct & resolution, ImageSnapshot & outImageSnapshot);\n'
     '    std::mutex mUmfulaMutex; // UMFULA-DEMAND: guards mUmfulaVideo'),
    ('    size_t GetPreRollBufferSize()',
     '    // UMFULA-DEMAND: the media controller calls this after a transport registers or unregisters.\n'
     '    void UmfulaDemandChanged();\n'
     '    size_t GetPreRollBufferSize()'),
], marker="UMFULA-DEMAND")

edit(cpp, [
    ("""        auto source = std::make_unique<UmfulaVideoSource>();
        bool ok     = source->Start(ring, [this, streamID](const uint8_t * data, size_t size, int64_t ts, bool) {
            DistributeVideoIfCurrentGeneration(data, size, streamID, ts, GetPrivacyZoneGeneration());
        });""",
     """        // UMFULA-DEMAND: frames flow only while a transport is registered for this stream.
        bool watched = mMediaController.GetTransportForVideoStream(streamID) != nullptr;
        auto source  = std::make_unique<UmfulaVideoSource>();
        bool ok      = source->Start(
            ring,
            [this, streamID](const uint8_t * data, size_t size, int64_t ts, bool) {
                DistributeVideoIfCurrentGeneration(data, size, streamID, ts, GetPrivacyZoneGeneration());
            },
            watched);"""),
    ("""        mUmfulaVideo[streamID] = std::move(source);""",
     """        {
            std::lock_guard<std::mutex> lock(mUmfulaMutex);
            mUmfulaVideo[streamID] = std::move(source);
        }
        UmfulaDemandChanged(); // a transport may have registered while the source was opening"""),
    ("""    if (auto u = mUmfulaVideo.find(streamID); u != mUmfulaVideo.end())
    {
        mUmfulaVideo.erase(u); // stops the source""",
     """    std::unique_ptr<UmfulaVideoSource> umfulaSource;
    {
        std::lock_guard<std::mutex> lock(mUmfulaMutex);
        if (auto u = mUmfulaVideo.find(streamID); u != mUmfulaVideo.end())
        {
            umfulaSource = std::move(u->second);
            mUmfulaVideo.erase(u);
        }
    }
    if (umfulaSource)
    {
        umfulaSource.reset(); // stops the source, outside the lock"""),
], marker="UMFULA-DEMAND")

p2 = chip / cpp
s2 = p2.read_text()
if "CameraDevice::UmfulaDemandChanged" not in s2:
    s2 += """
// UMFULA-DEMAND: plays each umfula source while a transport is registered for its stream, pauses it otherwise.
void CameraDevice::UmfulaDemandChanged()
{
    std::lock_guard<std::mutex> lock(mUmfulaMutex);
    for (auto & entry : mUmfulaVideo)
    {
        entry.second->SetPlaying(mMediaController.GetTransportForVideoStream(entry.first) != nullptr);
    }
}
"""
    p2.write_text(s2)

edit("examples/camera-app/linux/include/media-controller/default-media-controller.h", [
    ('    void UnregisterTransportLocked(Transport * transport) CHIP_REQUIRES(mConnectionsMutex);',
     '    void UnregisterTransportLocked(Transport * transport) CHIP_REQUIRES(mConnectionsMutex);\n'
     '    // UMFULA-DEMAND: the original RegisterTransport; the public one also tells the camera device.\n'
     '    void RegisterTransportImpl(Transport * transport, const std::vector<uint16_t> & videoStreams,\n'
     '                               const std::vector<uint16_t> & audioStreams);'),
], marker="UMFULA-DEMAND")

edit("examples/camera-app/linux/src/media-controller/default-media-controller.cpp", [
    ("""void DefaultMediaController::RegisterTransport(Transport * transport, const std::vector<uint16_t> & videoStreams,
                                               const std::vector<uint16_t> & audioStreams)
{""",
     """void DefaultMediaController::RegisterTransport(Transport * transport, const std::vector<uint16_t> & videoStreams,
                                               const std::vector<uint16_t> & audioStreams)
{
    RegisterTransportImpl(transport, videoStreams, audioStreams);
    if (mCameraDevice) // UMFULA-DEMAND: outside mConnectionsMutex
    {
        mCameraDevice->UmfulaDemandChanged();
    }
}

void DefaultMediaController::RegisterTransportImpl(Transport * transport, const std::vector<uint16_t> & videoStreams,
                                                   const std::vector<uint16_t> & audioStreams)
{"""),
    ("""void DefaultMediaController::UnregisterTransport(Transport * transport)
{
    std::lock_guard<std::mutex> lock(mConnectionsMutex);
    UnregisterTransportLocked(transport);
}""",
     """void DefaultMediaController::UnregisterTransport(Transport * transport)
{
    {
        std::lock_guard<std::mutex> lock(mConnectionsMutex);
        UnregisterTransportLocked(transport);
    }
    if (mCameraDevice) // UMFULA-DEMAND: outside mConnectionsMutex
    {
        mCameraDevice->UmfulaDemandChanged();
    }
}"""),
], marker="UMFULA-DEMAND")

# A commissioned camera keeps TCP connections to its controller. After a restart those closing connections still
# hold the port, and the SDK binds its TCP listener without SO_REUSEADDR, so Server init failed with EADDRINUSE and
# the app aborted, 1-4 times per restart. Set SO_REUSEADDR (not SO_REUSEPORT) on every TCP bind, as servers do.
edit("src/inet/TCPEndPointImplSockets.cpp", [
    ("""    CHIP_ERROR res = GetSocket(addrType);

    if (res == CHIP_NO_ERROR && reuseAddr)""",
     """    CHIP_ERROR res = GetSocket(addrType);

    if (res == CHIP_NO_ERROR && !reuseAddr) // UMFULA-TCPREUSE: restart without waiting for old connections to close
    {
        int one = 1;
        setsockopt(mSocket, SOL_SOCKET, SO_REUSEADDR, &one, sizeof(one));
    }

    if (res == CHIP_NO_ERROR && reuseAddr)"""),
], marker="UMFULA-TCPREUSE")

print("applied")
