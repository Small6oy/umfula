#!/usr/bin/env python3
"""A minimal RTSP source for testing umfula without a camera.

Serves one Annex B H.264 or H.265 file in a loop over TCP interleaved RTP, to
one client at a time. Its packetiser is written independently of umfula's, so
a stream that survives  mock_source -> umfula -> ffmpeg  checks umfula's
depacketise/repacketise path end to end.

    ffmpeg -f lavfi -i testsrc2=size=640x360:rate=25 -t 4 -c:v libx265 \
        -x265-params keyint=25:bframes=0 -f hevc sample.h265
    mock_source.py sample.h265 h265 18600      # rtsp://127.0.0.1:18600/test
"""
import socket
import struct
import sys
import time

MTU = 1200


def nal_units(data):
    """Splits an Annex B byte string into NAL units."""
    out, i, start = [], 0, None
    while True:
        j = data.find(b"\x00\x00\x01", i)
        if j < 0:
            break
        if start is not None:
            out.append(data[start:j].rstrip(b"\x00"))
        start = i = j + 3
    if start is not None:
        out.append(data[start:])
    return [n for n in out if n]


def access_units(nals, codec):
    """Groups NAL units into frames: each frame ends at its slice NAL."""
    frames, cur = [], []
    for n in nals:
        cur.append(n)
        vcl = (n[0] >> 1) & 0x3F < 32 if codec == "h265" else (n[0] & 0x1F) in (1, 5)
        if vcl:
            frames.append(cur)
            cur = []
    return frames


def packets(nal, codec):
    """RTP payloads for one NAL unit (whole, or FU fragments)."""
    if len(nal) <= MTU:
        return [nal]
    out = []
    if codec == "h265":
        head, body, typ = bytes([(nal[0] & 0x81) | (49 << 1), nal[1]]), nal[2:], (nal[0] >> 1) & 0x3F
    else:
        head, body, typ = bytes([(nal[0] & 0xE0) | 28]), nal[1:], nal[0] & 0x1F
    chunks = [body[i:i + MTU] for i in range(0, len(body), MTU)]
    for i, c in enumerate(chunks):
        flags = (0x80 if i == 0 else 0) | (0x40 if i == len(chunks) - 1 else 0)
        out.append(head + bytes([flags | typ]) + c)
    return out


def serve(path, codec, port, fps=25):
    frames = access_units(nal_units(open(path, "rb").read()), codec)
    srv = socket.socket()
    srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    srv.bind(("127.0.0.1", port))
    srv.listen(1)
    print(f"{len(frames)} frames, rtsp://127.0.0.1:{port}/test", flush=True)
    while True:
        conn, _ = srv.accept()
        try:
            session(conn, frames, codec, fps)
        except OSError:
            pass
        conn.close()


def session(conn, frames, codec, fps):
    buf = b""
    while True:
        while b"\r\n\r\n" not in buf:
            d = conn.recv(4096)
            if not d:
                return
            buf += d
        head, buf = buf.split(b"\r\n\r\n", 1)
        lines = head.decode().split("\r\n")
        method = lines[0].split()[0]
        cseq = next(l.split(":", 1)[1].strip() for l in lines if l.lower().startswith("cseq"))
        extra, body = "", ""
        if method == "OPTIONS":
            extra = "Public: OPTIONS, DESCRIBE, SETUP, PLAY, TEARDOWN\r\n"
        elif method == "DESCRIBE":
            body = ("v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=mock\r\nt=0 0\r\n"
                    f"m=video 0 RTP/AVP 96\r\na=rtpmap:96 {codec.upper()}/90000\r\n"
                    + ("a=fmtp:96 packetization-mode=1\r\n" if codec == "h264" else "")
                    + "a=control:track0\r\n")
            extra = f"Content-Type: application/sdp\r\nContent-Length: {len(body)}\r\n"
        elif method == "SETUP":
            extra = "Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\nSession: 1234\r\n"
        elif method == "PLAY":
            extra = "Session: 1234\r\n"
        conn.sendall(f"RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n{extra}\r\n{body}".encode())
        if method == "PLAY":
            break
        if method == "TEARDOWN":
            return
    conn.setblocking(False)
    seq, ts, start, n = 0, 12345, time.time(), 0
    while True:
        for frame in frames:
            payloads = [p for nal in frame for p in packets(nal, codec)]
            out = b""
            for i, p in enumerate(payloads):
                marker = 0x80 if i == len(payloads) - 1 else 0
                rtp = struct.pack(">BBHII", 0x80, marker | 96, seq & 0xFFFF, ts & 0xFFFFFFFF, 0xABCD) + p
                out += b"$\x00" + struct.pack(">H", len(rtp)) + rtp
                seq += 1
            conn.setblocking(True)
            conn.sendall(out)
            conn.setblocking(False)
            try:
                if conn.recv(65536) == b"":
                    return
            except BlockingIOError:
                pass
            n += 1
            ts += 90000 // fps
            time.sleep(max(0, start + n / fps - time.time()))


if __name__ == "__main__":
    serve(sys.argv[1], sys.argv[2], int(sys.argv[3]))
