/*
 * umfula video source for the Matter camera-app. See umfula-source.h.
 *
 * SPDX-License-Identifier: Apache-2.0
 */
#include "umfula-source.h"

#include <cerrno>
#include <chrono>
#include <cstdlib>
#include <cstring>
#include <lib/support/logging/CHIPLogging.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <sys/un.h>
#include <unistd.h>
#include <vector>

namespace Camera {
namespace {

constexpr uint8_t kInfo    = 1;
constexpr uint8_t kFrame   = 2;
constexpr uint8_t kEnd     = 3;
constexpr uint8_t kPicture   = 4;
constexpr uint8_t kNoPicture = 5;
constexpr uint32_t kMaxLen = 8u << 20;

bool ReadFull(int fd, void * buf, size_t len)
{
    auto * p = static_cast<uint8_t *>(buf);
    while (len)
    {
        ssize_t r = recv(fd, p, len, 0);
        if (r < 0 && errno == EINTR)
            continue;
        if (r <= 0)
            return false;
        p += r;
        len -= static_cast<size_t>(r);
    }
    return true;
}

bool SendLine(int fd, const std::string & line)
{
    return send(fd, line.data(), line.size(), MSG_NOSIGNAL) == static_cast<ssize_t>(line.size());
}

uint32_t Be32(const uint8_t * b)
{
    return static_cast<uint32_t>(b[0]) << 24 | static_cast<uint32_t>(b[1]) << 16 | static_cast<uint32_t>(b[2]) << 8 | b[3];
}

bool ReadMessage(int fd, uint8_t & type, uint8_t & flags, int64_t & tsUs, std::vector<uint8_t> & body)
{
    uint8_t h[16];
    if (!ReadFull(fd, h, sizeof h))
        return false;
    type        = h[0];
    flags       = h[1];
    uint32_t n  = Be32(h + 4);
    tsUs        = static_cast<int64_t>(static_cast<uint64_t>(Be32(h + 8)) << 32 | Be32(h + 12));
    if (n > kMaxLen)
        return false;
    body.resize(n);
    return n == 0 || ReadFull(fd, body.data(), n);
}

// Connects and opens a stream; returns the socket (with the INFO text) or -1.
int Open(const std::string & stream, std::string & info, const char * kind = nullptr)
{
    const char * path = getenv("UMFULA_SOCK");
    if (path == nullptr || stream.empty() || strlen(path) >= sizeof(sockaddr_un::sun_path))
        return -1;
    int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (fd < 0)
        return -1;
    sockaddr_un a{};
    a.sun_family = AF_UNIX;
    strcpy(a.sun_path, path);
    timeval tv{ 8, 0 }; // umfula may have to connect to the camera first
    setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    uint8_t type = 0, flags = 0;
    int64_t ts = 0;
    std::vector<uint8_t> body;
    if (connect(fd, reinterpret_cast<sockaddr *>(&a), sizeof a) != 0 || !SendLine(fd, "OPEN " + stream + (kind ? std::string(" ") + kind : std::string()) + "\n") ||
        !ReadMessage(fd, type, flags, ts, body) || type != kInfo)
    {
        if (type == kEnd)
            ChipLogError(Camera, "umfula: %s: %.*s", stream.c_str(), static_cast<int>(body.size()),
                         reinterpret_cast<const char *>(body.data()));
        close(fd);
        return -1;
    }
    timeval none{ 0, 0 };
    setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &none, sizeof none);
    info.assign(body.begin(), body.end());
    return fd;
}

} // namespace

bool UmfulaVideoSource::Enabled()
{
    const char * s = getenv("UMFULA_SOCK");
    return s != nullptr && *s != '\0';
}

std::string UmfulaVideoSource::StreamFor(const char * ring)
{
    const char * map = getenv("UMFULA_RINGS");
    if (map == nullptr)
        return {};
    std::string all(map), key = std::string(ring) + "=";
    size_t pos = 0;
    while (pos <= all.size())
    {
        size_t end       = all.find(',', pos);
        std::string item = all.substr(pos, end == std::string::npos ? std::string::npos : end - pos);
        if (item.rfind(key, 0) == 0)
            return item.substr(key.size());
        if (end == std::string::npos)
            break;
        pos = end + 1;
    }
    return {};
}

bool UmfulaVideoSource::Snapshot(const char * ring, uint32_t width, int quality, std::vector<uint8_t> & jpeg,
                                 std::string & why)
{
    std::string info;
    int fd = Open(StreamFor(ring), info);
    if (fd < 0)
    {
        why = "cannot open the stream";
        return false;
    }
    timeval tv{ 20, 0 }; // umfula may wait up to 12 s for a key frame, then decodes
    setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    bool ok = false;
    if (!SendLine(fd, "SNAP " + std::to_string(width) + " " + std::to_string(quality) + "\n"))
    {
        why = "umfula did not take the request";
    }
    else
    {
        uint8_t type = 0, flags = 0;
        int64_t ts = 0;
        std::vector<uint8_t> body;
        while (true)
        {
            if (!ReadMessage(fd, type, flags, ts, body))
            {
                why = "no answer from umfula";
                break;
            }
            if (type == kPicture)
            {
                ok = !body.empty();
                jpeg.swap(body);
                if (!ok)
                    why = "empty picture";
                break;
            }
            if (type == kNoPicture || type == kEnd)
            {
                why.assign(body.begin(), body.end());
                break;
            }
        }
    }
    close(fd);
    return ok;
}

bool UmfulaVideoSource::JpegSize(const std::vector<uint8_t> & j, uint16_t & width, uint16_t & height)
{
    size_t i = 2;
    if (j.size() < 4 || j[0] != 0xFF || j[1] != 0xD8)
        return false;
    while (i + 4 <= j.size())
    {
        if (j[i] != 0xFF)
            return false;
        uint8_t m = j[i + 1];
        if (m == 0xFF)
        {
            i++;
            continue;
        }
        size_t len = static_cast<size_t>(j[i + 2]) << 8 | j[i + 3];
        bool sof   = m >= 0xC0 && m <= 0xCF && m != 0xC4 && m != 0xC8 && m != 0xCC;
        if (sof && i + 9 <= j.size())
        {
            height = static_cast<uint16_t>(j[i + 5] << 8 | j[i + 6]);
            width  = static_cast<uint16_t>(j[i + 7] << 8 | j[i + 8]);
            return width > 0 && height > 0;
        }
        if (len < 2)
            return false;
        i += 2 + len;
    }
    return false;
}

bool UmfulaVideoSource::Describe(const char * ring, std::string & codec, uint16_t & width, uint16_t & height)
{
    std::string info;
    int fd = Open(StreamFor(ring), info);
    if (fd < 0)
        return false;
    close(fd);
    unsigned w = 0, h = 0;
    char c[16] = { 0 };
    if (sscanf(info.c_str(), "codec=%15s width=%u height=%u", c, &w, &h) < 1)
        return false;
    codec  = c;
    width  = static_cast<uint16_t>(w);
    height = static_cast<uint16_t>(h);
    return true;
}

bool UmfulaVideoSource::Start(const char * ring, Sink sink, bool play, const char * kind)
{
    Stop();
    std::string info, stream = StreamFor(ring);
    mFd = Open(stream, info, kind);
    if (mFd < 0)
    {
        ChipLogError(Camera, "umfula: cannot open %s (%s%s%s)", ring, stream.c_str(), kind ? " " : "", kind ? kind : "");
        return false;
    }
    const char * want = kind ? "codec=opus" : "codec=h264";
    if (info.rfind(want, 0) != 0)
    {
        ChipLogError(Camera, "umfula: %s is not %s (%s)", stream.c_str(), kind ? "Opus sound" : "H.264 (Matter live view needs H.264)",
                     info.c_str());
        close(mFd);
        mFd = -1;
        return false;
    }
    mStream  = kind ? stream + " (" + kind + ")" : stream;
    mPlaying = false;
    if (play && !SendLine(mFd, "PLAY\n"))
    {
        close(mFd);
        mFd = -1;
        return false;
    }
    mPlaying = play;
    ChipLogProgress(Camera, "umfula: %s %s (%s)", play ? "playing" : "opened, paused until watched:", stream.c_str(),
                    info.c_str());
    mStop   = false;
    mThread = std::thread(&UmfulaVideoSource::Run, this, std::move(sink));
    return true;
}

void UmfulaVideoSource::SetPlaying(bool play)
{
    std::lock_guard<std::mutex> lock(mSendMutex);
    if (mFd < 0 || play == mPlaying)
        return;
    if (SendLine(mFd, play ? "PLAY\n" : "STOP\n"))
    {
        if (play)
            mReanchor = true;
        mPlaying = play;
        ChipLogProgress(Camera, "umfula: %s %s", play ? "playing" : "paused (nobody watching)", mStream.c_str());
    }
}

void UmfulaVideoSource::Stop()
{
    mStop = true;
    if (mFd >= 0)
        shutdown(mFd, SHUT_RDWR);
    if (mThread.joinable())
        mThread.join();
    if (mFd >= 0)
        close(mFd);
    mFd = -1;
}

void UmfulaVideoSource::Run(Sink sink)
{
    std::vector<uint8_t> body;
    // umfula stamps frames on CLOCK_MONOTONIC_RAW; map them onto steady_clock milliseconds, which the
    // camera-app's own pipeline uses. On PLAY umfula first sends its cache (everything since the last key frame,
    // up to a few seconds old), then live frames. The offset follows the freshest frame seen since PLAY
    // (smallest arrival delay): the cached key frame is stamped with its arrival time, so the pre-roll buffer
    // does not drop it as older than the viewer, the cache plays out quickly and live frames keep the camera's
    // spacing. Stamps never exceed arrival time and never go backwards.
    int64_t offsetMs = 0;
    while (!mStop)
    {
        uint8_t type = 0, flags = 0;
        int64_t tsUs = 0;
        if (!ReadMessage(mFd, type, flags, tsUs, body))
            break;
        if (type == kEnd)
        {
            ChipLogError(Camera, "umfula: stream ended: %.*s", static_cast<int>(body.size()),
                         reinterpret_cast<const char *>(body.data()));
            break;
        }
        if (type != kFrame)
            continue;
        int64_t now = std::chrono::duration_cast<std::chrono::milliseconds>(std::chrono::steady_clock::now().time_since_epoch()).count();
        int64_t candidate = now - tsUs / 1000;
        if (mReanchor.exchange(false) || candidate < offsetMs)
            offsetMs = candidate;
        sink(body.data(), body.size(), offsetMs + tsUs / 1000, (flags & 1) != 0);
    }
}

} // namespace Camera
