/*
 * umfula video source for the Matter camera-app.
 *
 * Under umfula (an RTSP restreamer) the camera-app does not capture or encode: it reads the camera's own H.264
 * from umfula over a Unix socket, the same protocol umfula's HomeKit connector (rhkd) uses:
 *
 *   app -> "OPEN <stream>\n"       umfula -> INFO "codec=h264 width=W height=H\n" (or END)
 *   app -> "PLAY\n" / "STOP\n"     frames start / stop
 *   umfula -> 16-byte header (u8 type, u8 flags, u16 0, u32 length BE, i64 timestamp_us BE) + payload;
 *             type 2 FRAME = Annex-B access unit (flags bit 0 = key frame), 3 END = stream gone.
 *
 * Environment: UMFULA_SOCK (socket path), UMFULA_RINGS ("main=<stream>[,sub=<stream>]").
 * Frames flow only while a stream is started, i.e. while a controller watches.
 *
 * SPDX-License-Identifier: Apache-2.0
 */
#pragma once

#include <atomic>
#include <cstddef>
#include <cstdint>
#include <functional>
#include <string>
#include <thread>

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

    UmfulaVideoSource() = default;
    ~UmfulaVideoSource() { Stop(); }
    UmfulaVideoSource(const UmfulaVideoSource &)             = delete;
    UmfulaVideoSource & operator=(const UmfulaVideoSource &) = delete;

    bool Start(const char * ring, Sink sink);
    void Stop();

private:
    void Run(Sink sink);

    int mFd = -1;
    std::thread mThread;
    std::atomic<bool> mStop{ false };
};

} // namespace Camera
