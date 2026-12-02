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
    ('#include <gst/app/gstappsink.h>', '#include <condition_variable>\n#include <gst/app/gstappsink.h> // UMFULA'),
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

# Snapshots (UMFULA-SNAPSOCK): umfula makes the JPEG (SNAP on the media socket, the same decoder as its /snapshot
# page), so this program decodes nothing. Replaces the older GStreamer helper in a tree that has it; the helpers
# appended after it are added again further down.
p = chip / cpp
s = p.read_text()
s = s.replace("#include <gst/app/gstappsrc.h> // UMFULA\n", "")
if "UMFULA-SNAPSOCK" not in s:
    for older in ("\n// UMFULA: decodes one H.264 key frame", "\n// UMFULA: a snapshot under umfula."):
        if older in s:
            s = s[: s.index(older)] + "\n"
            break
    s += """
// UMFULA-SNAPSOCK: a snapshot under umfula. umfula decodes the newest picture of the camera's stream (sub when
// mapped, as it is smaller) and sends a JPEG at the requested width, keeping the camera's aspect. Matter caps a
// snapshot at about 62 KiB, so the quality goes down until it fits. Runs only when a controller asks.
static constexpr size_t kUmfulaMaxSnapshotBytes = 60000;
CameraError CameraDevice::UmfulaCaptureSnapshot(const VideoResolutionStruct & resolution, ImageSnapshot & outImageSnapshot)
{
    const char * ring = UmfulaVideoSource::StreamFor("sub").empty() ? "main" : "sub";
    uint32_t width    = resolution.width ? resolution.width : 640;
    for (int quality : { 80, 65, 50, 35, 20 })
    {
        std::vector<uint8_t> jpeg;
        std::string why;
        if (!UmfulaVideoSource::Snapshot(ring, width, quality, jpeg, why))
        {
            ChipLogError(Camera, "umfula snapshot: %s", why.c_str());
            return CameraError::ERROR_CAPTURE_SNAPSHOT_FAILED;
        }
        if (jpeg.size() <= kUmfulaMaxSnapshotBytes || quality == 20)
        {
            uint16_t w = 0, h = 0;
            if (!UmfulaVideoSource::JpegSize(jpeg, w, h))
            {
                w = static_cast<uint16_t>(width);
                h = resolution.height;
            }
            ChipLogProgress(Camera, "umfula snapshot: %u bytes, %ux%u, quality %d", static_cast<unsigned>(jpeg.size()), w, h,
                            quality);
            outImageSnapshot.data       = std::move(jpeg);
            outImageSnapshot.imageRes   = { w, h };
            outImageSnapshot.imageCodec = ImageCodecEnum::kJpeg;
            return CameraError::SUCCESS;
        }
    }
    return CameraError::ERROR_CAPTURE_SNAPSHOT_FAILED;
}
"""
    p.write_text(s)

# No GStreamer (UMFULA-GSTOFF): nothing in this program uses it under umfula, so it compiles against gst-off/, a
# stand-in for the few GStreamer declarations the stock code needs, where nothing can be created. The program does
# not link libgstreamer and umfula's image does not carry it.
gstoff = app / "third_party/gst-off"
if gstoff.exists():
    shutil.rmtree(gstoff)
shutil.copytree(src / "gst-off", gstoff)
edit("examples/camera-app/linux/BUILD.gn", [
    ('''pkg_config("gstreamer") {
  packages = [
    "gstreamer-1.0",
    "gstreamer-app-1.0",
    "gstreamer-video-1.0",
    "gobject-2.0",
  ]
}''', '''# UMFULA-GSTOFF: GLib only; GStreamer is the gst-off stand-in.
pkg_config("gstreamer") {
  packages = [ "gobject-2.0" ]
}

config("gst_off") {
  include_dirs = [ "${chip_root}/examples/camera-app/linux/third_party/gst-off" ]
}'''),
    ('''  configs += [ ":gstreamer" ]''', '''  configs += [
    ":gst_off",
    ":gstreamer",
  ]'''),
], marker="UMFULA-GSTOFF")

# No FFmpeg (UMFULA-CMAF): the push-AV clip recorder writes its CMAF/DASH clips with umfula-cmaf (Rust,
# connectors/matter/cmaf, built by build.sh into third_party/umfula-cmaf) instead of FFmpeg's DASH muxer. It writes
# the same files, so the recorder's upload and MPD code is unchanged. av-lite stands in for the FFmpeg types the
# recorder and the transport keep (packets, time bases, codec ids).
avlite = app / "third_party/av-lite"
if avlite.exists():
    shutil.rmtree(avlite)
shutil.copytree(src / "av-lite", avlite)


def replace_between(s, start, end, new, path):
    """Replaces s[start .. end) (end excluded) with new; both markers must be found, in that order."""
    i = s.find(start)
    j = s.find(end, i + len(start)) if i >= 0 else -1
    if i < 0 or j < 0:
        sys.exit(f"{path}: anchors not found: {start[:60]!r} .. {end[:60]!r}")
    return s[:i] + new + s[j:]


gn = app / "BUILD.gn"
g = gn.read_text()
if "UMFULA-CMAF" not in g:
    i = g.find('# UMFULA-FFMIN')
    if i < 0:
        i = g.find('pkg_config("ffmpeg") {')
    if i < 0:
        sys.exit(f"{gn}: no ffmpeg config found")
    j = g.find("\n}\n", i) + 3
    g = g[:i] + '''# UMFULA-CMAF: no FFmpeg. av-lite stands in for the FFmpeg types the recorder keeps; umfula-cmaf (Rust) writes the
# push-AV clips.
config("ffmpeg") {
  include_dirs = [
    "${chip_root}/examples/camera-app/linux/third_party/av-lite",
    "${chip_root}/examples/camera-app/linux/third_party/umfula-cmaf/include",
  ]
  lib_dirs = [ "${chip_root}/examples/camera-app/linux/third_party/umfula-cmaf/lib" ]
  libs = [
    "umfula_cmaf",
    "gcc_s",
    "util",
    "rt",
    "dl",
    "pthread",
    "m",
  ]
}
''' + g[j:]
    gn.write_text(g)

rec = "examples/camera-app/linux/src/pushav-clip-recorder.cpp"
p = chip / rec
s = p.read_text()
if "UMFULA-CMAF" not in s:
    s = s.replace('#include "pushav-clip-recorder.h"\n', '#include "pushav-clip-recorder.h"\n#include "umfula-cmaf.h" // UMFULA-CMAF\n', 1)
    # FFmpeg custom input (stream probing) is not needed: the writer reads SPS/PPS from the first key frame.
    s = replace_between(s, "int ReadPacket(void * opaque, uint8_t * buf, int bufSize)", "/**\n * @brief Writes a vector of lines",
                        "", rec)
    s = replace_between(s, "RecorderStatus PushAVClipRecorder::SetupOutput(", "RecorderStatus PushAVClipRecorder::StartClipRecording()",
                        '''RecorderStatus PushAVClipRecorder::SetupOutput(const std::string & outputPrefix, const std::string & initSegPattern,
                                               const std::string & mediaSegPattern)
{
    // UMFULA-CMAF: umfula-cmaf (Rust) in place of FFmpeg's DASH muxer. It writes the files the muxer wrote with these
    // patterns (#__<n>__#.init, #__<n>__#segment_<NNNN>.m4s, index.mpd), each complete once it exists without ".tmp".
    (void) initSegPattern;
    (void) mediaSegPattern;
    mUmfulaAudioRate = (mAudioInfo.mAudioTimeBase.num == 1 && mAudioInfo.mAudioTimeBase.den > 0) ? mAudioInfo.mAudioTimeBase.den
                                                                                                   : static_cast<int>(mAudioInfo.mSampleRate);
    UmfulaCmafConfig cfg{};
    cfg.has_video      = mClipInfo.mHasVideo ? 1 : 0;
    cfg.has_audio      = mClipInfo.mHasAudio ? 1 : 0;
    cfg.width          = static_cast<uint32_t>(mVideoInfo.mWidth);
    cfg.height         = static_cast<uint32_t>(mVideoInfo.mHeight);
    cfg.frame_rate     = static_cast<uint32_t>(mVideoInfo.mFrameRate);
    cfg.video_bitrate  = static_cast<uint32_t>(mVideoInfo.mBitRate);
    cfg.audio_rate     = static_cast<uint32_t>(mUmfulaAudioRate);
    cfg.audio_channels = static_cast<uint32_t>(mAudioInfo.mChannels);
    cfg.audio_bitrate  = static_cast<uint32_t>(mAudioInfo.mBitRate);
    cfg.segment_ms     = static_cast<uint32_t>(mClipInfo.mSegmentDurationMs);
    cfg.chunk_ms       = static_cast<uint32_t>(mClipInfo.mChunkDurationMs);
    mCmaf              = umfula_cmaf_open(outputPrefix.c_str(), &cfg);
    if (mCmaf == nullptr)
    {
        ChipLogError(Camera, "ERROR: cannot open the clip writer in %s", outputPrefix.c_str());
        return RecorderStatus::kFail;
    }
    return RecorderStatus::kSuccess;
}

''', rec)
    s = replace_between(s, "RecorderStatus PushAVClipRecorder::AddStreamToOutput(AVMediaType type)",
                        "RecorderStatus PushAVClipRecorder::ProcessBuffersAndWrite()",
                        '''RecorderStatus PushAVClipRecorder::AddStreamToOutput(AVMediaType type)
{
    (void) type; // UMFULA-CMAF: the writer sets up its tracks from the config given to SetupOutput
    return RecorderStatus::kSuccess;
}

''', rec)
    s = replace_between(s, "        mInputFormatContext      = avformat_alloc_context();",
                        "        if (SetupOutput(mUploadFileBasePath, initSegName, mediaSegName) == RecorderStatus::kFail)",
                        "        // UMFULA-CMAF: no stream probing; the writer takes SPS/PPS from the first key frame.\n", rec)
    for a, b in [
        ("        if (!mFormatContext)\n        {\n            ChipLogError(Camera, \"Error: Output context not initialized. Skipping packet\");",
         "        if (!mCmaf)\n        {\n            ChipLogError(Camera, \"Error: Output context not initialized. Skipping packet\");"),
        ("    if (av_interleaved_write_frame(mFormatContext, pkt) < 0)",
         """    // UMFULA-CMAF: the writer takes video in 1/90000 and audio in 1/(audio rate).
    const AVRational inBase  = useVideo ? mVideoInfo.mVideoTimeBase : mAudioInfo.mAudioTimeBase;
    const AVRational outBase = useVideo ? AVRational{ 1, 90000 } : AVRational{ 1, mUmfulaAudioRate };
    if (umfula_cmaf_write(mCmaf, useVideo ? 1 : 0, pkt->data, static_cast<size_t>(pkt->size), av_rescale_q(pkt->pts, inBase, outBase),
                          (pkt->flags & AV_PKT_FLAG_KEY) ? 1 : 0) != 0)"""),
    ]:
        if a not in s:
            sys.exit(f"{rec}: anchor not found: {a[:70]!r}")
        s = s.replace(a, b, 1)
    s = replace_between(s, "void PushAVClipRecorder::CleanupOutput()\n{",
                        "    FinalizeCurrentClip(ClipFinalizationReason::kCleanupUpload);\n    mVideoStream = nullptr;",
                        '''void PushAVClipRecorder::CleanupOutput()
{
    if (mCmaf != nullptr) // UMFULA-CMAF: writes the last segment and the final index.mpd
    {
        if (umfula_cmaf_close(mCmaf) != 0)
        {
            ChipLogError(Camera, "Error writing the last segment of the clip");
        }
        mCmaf = nullptr;
    }
''', rec)
    p.write_text(s)

edit("examples/camera-app/linux/include/pushav-clip-recorder.h", [
    ("#include <libavutil/timestamp.h>\n}\n", "#include <libavutil/timestamp.h>\n}\n#include \"umfula-cmaf.h\" // UMFULA-CMAF: the clip writer\n"),
    ("    AVCodecContext * mAudioEncoderContext;\n",
     "    AVCodecContext * mAudioEncoderContext;\n"
     "    UmfulaCmaf * mCmaf    = nullptr; // UMFULA-CMAF: the clip writer, in place of FFmpeg's DASH muxer\n"
     "    int mUmfulaAudioRate = 48000;   // UMFULA-CMAF: the audio time base the writer gets (1/rate)\n"),
], marker="UMFULA-CMAF")

# Video streams up to the real sensor size (UMFULA-SENSORMAX). The example's streams stop at 1080p, but under umfula
# the sensor size is the camera's (2560x1440 on ours), and a controller that asks for a stream up to the sensor size
# (as the certification tests do) found no compatible stream: VideoStreamAllocate failed with DYNAMIC_CONSTRAINT_ERROR.
# The streams that reach 1080p now reach the sensor size; the 720p one stays as it is.
edit(cpp, [
    ("""    mVideoStreams.push_back(videoStream3);
}
""", """    mVideoStreams.push_back(videoStream3);

    if (UmfulaVideoSource::Enabled()) // UMFULA-SENSORMAX
    {
        const VideoSensorParamsStruct & sensor = GetVideoSensorParams();
        for (VideoStream & stream : mVideoStreams)
        {
            auto & maxRes = stream.videoStreamParams.maxResolution;
            if (maxRes.width == kMaxResolutionWidth && maxRes.height == kMaxResolutionHeight)
            {
                maxRes.width  = std::max<uint16_t>(maxRes.width, sensor.sensorWidth);
                maxRes.height = std::max<uint16_t>(maxRes.height, sensor.sensorHeight);
            }
        }
    }
}
"""),
], marker="UMFULA-SENSORMAX")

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

# Sound (UMFULA-AUDIO). The example takes sound from a microphone through GStreamer, which is gone here (gst-off), so
# under umfula it had none, and Home Assistant's AudioStreamAllocate failed with DYNAMIC_CONSTRAINT_ERROR: HA asks for
# the most the capabilities advertise (Opus, 8 channels, 48 kHz, 32-bit) and no stream offered 32-bit. Under umfula the
# camera advertises what umfula delivers, the camera's sound as Opus mono 48 kHz (converted from its AAC while
# playing, `OPEN <stream> opus` on the media socket), and offers one matching stream. Its packets go to
# DistributeAudio like the GStreamer pipeline's did, and flow only while a transport is registered for the audio
# stream (as video, UMFULA-DEMAND).
edit("examples/camera-app/linux/include/camera-device.h", [
    ('    std::mutex mUmfulaMutex; // UMFULA-DEMAND: guards mUmfulaVideo',
     '    std::mutex mUmfulaMutex; // UMFULA-DEMAND: guards mUmfulaVideo\n'
     '    std::map<uint16_t, std::unique_ptr<UmfulaVideoSource>> mUmfulaAudio; // UMFULA-AUDIO: guarded by mUmfulaMutex'),
], marker="UMFULA-AUDIO")

edit(cpp, [
    ("""AudioCapabilitiesStruct & CameraDevice::GetMicrophoneCapabilities()
{""",
     """AudioCapabilitiesStruct & CameraDevice::GetMicrophoneCapabilities()
{
    if (UmfulaVideoSource::Enabled()) // UMFULA-AUDIO: what umfula delivers
    {
        static std::array<AudioCodecEnum, 1> umfulaCodecs = { AudioCodecEnum::kOpus };
        static std::array<uint32_t, 1> umfulaRates       = { 48000 };
        static std::array<uint8_t, 1> umfulaDepths       = { 16 };
        static AudioCapabilitiesStruct umfulaCapabilities = { 1, chip::Span<AudioCodecEnum>(umfulaCodecs),
                                                              chip::Span<uint32_t>(umfulaRates), chip::Span<uint8_t>(umfulaDepths) };
        return umfulaCapabilities;
    }"""),
    ("""void CameraDevice::InitializeAudioStreams()
{""",
     """void CameraDevice::InitializeAudioStreams()
{
    if (UmfulaVideoSource::Enabled()) // UMFULA-AUDIO: one stream, as the capabilities say
    {
        AudioStream umfulaStream = { { 1 /* Id */, StreamUsageEnum::kLiveView, AudioCodecEnum::kOpus, 1 /* mono */,
                                       48000 /* SampleRate */, 32000 /* BitRate */, 16 /* BitDepth */, 0 /* RefCount */ },
                                     false,
                                     nullptr };
        mAudioStreams.push_back(umfulaStream);
        return;
    }"""),
    ("""    if (UmfulaVideoSource::Enabled())
    {
        ChipLogProgress(Camera, "Audio stream %u: no audio under umfula yet", streamID);
        return CameraError::SUCCESS;
    }""",
     """    if (UmfulaVideoSource::Enabled()) // UMFULA-AUDIO
    {
        bool watched = mMediaController.GetTransportForAudioStream(streamID) != nullptr;
        auto source  = std::make_unique<UmfulaVideoSource>();
        bool ok      = source->Start(
            "main",
            [this, streamID](const uint8_t * data, size_t size, int64_t ts, bool) {
                mMediaController.DistributeAudio(data, size, streamID, ts);
            },
            watched, "opus");
        if (!ok)
        {
            // Video works without sound: the allocation stands, the stream stays silent.
            ChipLogError(Camera, "Audio stream %u: umfula has no sound for this camera", streamID);
            return CameraError::SUCCESS;
        }
        {
            std::lock_guard<std::mutex> lock(mUmfulaMutex);
            mUmfulaAudio[streamID] = std::move(source);
        }
        UmfulaDemandChanged(); // a transport may have registered while the source was opening
        return CameraError::SUCCESS;
    }"""),
    ("""    if (UmfulaVideoSource::Enabled())
    {
        return CameraError::SUCCESS;
    }

    GstElement * audioPipeline = reinterpret_cast<GstElement *>(it->audioContext);""",
     """    if (UmfulaVideoSource::Enabled()) // UMFULA-AUDIO
    {
        std::unique_ptr<UmfulaVideoSource> source;
        {
            std::lock_guard<std::mutex> lock(mUmfulaMutex);
            if (auto u = mUmfulaAudio.find(streamID); u != mUmfulaAudio.end())
            {
                source = std::move(u->second);
                mUmfulaAudio.erase(u);
            }
        }
        source.reset(); // stops the source, outside the lock
        return CameraError::SUCCESS;
    }

    GstElement * audioPipeline = reinterpret_cast<GstElement *>(it->audioContext);"""),
    ("""    for (auto & entry : mUmfulaVideo)
    {
        entry.second->SetPlaying(mMediaController.GetTransportForVideoStream(entry.first) != nullptr);
    }""",
     """    for (auto & entry : mUmfulaVideo)
    {
        entry.second->SetPlaying(mMediaController.GetTransportForVideoStream(entry.first) != nullptr);
    }
    for (auto & entry : mUmfulaAudio) // UMFULA-AUDIO
    {
        entry.second->SetPlaying(mMediaController.GetTransportForAudioStream(entry.first) != nullptr);
    }"""),
], marker="UMFULA-AUDIO")

print("applied")
