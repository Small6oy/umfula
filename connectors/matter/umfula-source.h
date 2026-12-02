/*
 * umfula video source for the Matter camera-app.
 *
 * Under umfula (an RTSP restreamer) the camera-app does not capture or encode: it reads the camera's own H.264
 * from umfula over a Unix socket, the same protocol umfula's HomeKit connector (rhkd) uses:
 *
 *   app -> "OPEN <stream>\n"       umfula -> INFO "codec=h264 width=W height=H\n" (or END)
 *   app -> "OPEN <stream> opus\n"  the stream's sound as Opus (umfula converts while playing): INFO
 *                                  "codec=opus rate=48000 channels=1\n", FRAME = one Opus packet
 *   app -> "PLAY\n" / "STOP\n"     frames start / stop
 *   umfula -> 16-byte header (u8 type, u8 flags, u16 0, u32 length BE, i64 timestamp_us BE) + payload;
 *             type 2 FRAME = Annex-B access unit (flags bit 0 = key frame), 3 END = stream gone.
 *   app -> "SNAP <width> <quality>\n"   umfula -> 4 PICTURE (a JPEG of the stream now) or 5 NOPICTURE (reason)
 *
 * Environment: UMFULA_SOCK (socket path), UMFULA_RINGS ("main=<stream>[,sub=<stream>]").
 * A started source holds the stream open but asks for frames (PLAY) only while SetPlaying(true): the camera-app
 * calls that while a viewer (WebRTC session or push transport) is registered for the stream, so an allocated
 * stream nobody watches costs nothing.
 *
 * SPDX-License-Identifier: Apache-2.0
 */
#pragma once

#include <atomic>
#include <cstddef>
#include <cstdint>
#include <functional>
#include <mutex>
#include <string>
#include <thread>
#include <vector>

namespace Camera {

class UmfulaVideoSource
{
public:
    // Frame callback: Annex-B access unit, timestamp in ms (steady clock based), key frame flag.
    using Sink = std::function<void(const uint8_t * data, size_t size, int64_t timestampMs, bool key)>;

    // True when the app runs under umfula (UMFULA_SOCK is set).
    static bool Enabled();
    // The umfula stream a ring name ("main", "sub") maps to; empty when not mapped.
    static std::string StreamFor(const char * ring);
    // Asks umfula for a stream's codec and size without playing it.
    static bool Describe(const char * ring, std::string & codec, uint16_t & width, uint16_t & height);
    // Asks umfula for one JPEG of a ring's stream (umfula decodes; width 0 keeps the camera's size, the aspect is
    // kept). On failure `why` says why.
    static bool Snapshot(const char * ring, uint32_t width, int quality, std::vector<uint8_t> & jpeg, std::string & why);
    // The size in a JPEG's frame header.
    static bool JpegSize(const std::vector<uint8_t> & jpeg, uint16_t & width, uint16_t & height);

    UmfulaVideoSource() = default;
    ~UmfulaVideoSource() { Stop(); }
    UmfulaVideoSource(const UmfulaVideoSource &)             = delete;
    UmfulaVideoSource & operator=(const UmfulaVideoSource &) = delete;

    // Opens the stream; frames flow from the start only when `play` is true. `kind` "opus" opens the stream's
    // sound as Opus packets instead of its video (the key-frame flag is then meaningless).
    bool Start(const char * ring, Sink sink, bool play = true, const char * kind = nullptr);
    // Starts (PLAY) or pauses (STOP) the frames; does nothing when already in that state.
    void SetPlaying(bool play);
    void Stop();

private:
    void Run(Sink sink);

    int mFd = -1;
    std::thread mThread;
    std::atomic<bool> mStop{ false };
    std::mutex mSendMutex;
    bool mPlaying = false;
    std::atomic<bool> mReanchor{ true }; // next frame starts a new timestamp mapping (set on PLAY)
    std::string mStream;
};

} // namespace Camera
