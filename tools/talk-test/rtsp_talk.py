#!/usr/bin/env python3
"""Talks through an RTSP server that offers the ONVIF backchannel (umfula, or a camera): DESCRIBE with
Require: www.onvif.org/ver20/backchannel, SETUP of the sendonly track alone, PLAY, then Opus silence
(f8 ff fe, 20 ms per packet) for <seconds>, then TEARDOWN. Nothing is heard: the packets carry silence.

  rtsp_talk.py rtsp://host:8594/entrance-cam [seconds]      (no credentials: umfula needs none)
"""
import os, re, socket, struct, sys, time

url = sys.argv[1]
secs = float(sys.argv[2]) if len(sys.argv) > 2 else 3
m = re.match(r"rtsp://([^/:]+)(?::(\d+))?(/.*)?", url)
host, port = m.group(1), int(m.group(2) or 554)
s = socket.create_connection((host, port), 5)
cseq = 0

def request(method, uri, *headers):
    global cseq
    cseq += 1
    s.sendall((f"{method} {uri} RTSP/1.0\r\nCSeq: {cseq}\r\n" + "".join(h + "\r\n" for h in headers) + "\r\n").encode())
    data = b""
    while b"\r\n\r\n" not in data:
        data += s.recv(4096)
    head, _, body = data.partition(b"\r\n\r\n")
    n = int((re.search(rb"Content-Length: *(\d+)", head, re.I) or [0, b"0"])[1])
    while len(body) < n:
        body += s.recv(4096)
    return head.decode(), body.decode()

REQ = "Require: www.onvif.org/ver20/backchannel"
head, sdp = request("DESCRIBE", url, "Accept: application/sdp", REQ)
print(head.split("\r\n")[0])
sections = re.split(r"\r?\n(?=m=)", sdp)
bc = [x for x in sections if x.startswith("m=audio") and "a=sendonly" in x]
if not bc:
    print("no backchannel offered; tracks:", [x.split("\n")[0].strip() for x in sections[1:]])
    sys.exit(1)
control = re.search(r"a=control:(\S+)", bc[0]).group(1)
codecs = re.findall(r"a=rtpmap:(\d+) (\S+)", bc[0])
print("backchannel", control, codecs)
pt = next(int(p) for p, c in codecs if c.lower().startswith("opus/48000"))
base = re.search(r"Content-Base: *(\S+)", head, re.I)
base = base.group(1) if base else url.rstrip("/") + "/"
head, _ = request("SETUP", control if control.startswith("rtsp") else base + control, "Transport: RTP/AVP/TCP;unicast;interleaved=10-11", REQ)
print(head.split("\r\n")[0])
session = re.search(r"Session: *([^;\r\n]+)", head).group(1)
head, _ = request("PLAY", base, f"Session: {session}", REQ)
print(head.split("\r\n")[0])
s.setblocking(False)
ssrc, seq, ts = os.urandom(4), 1000, 0
t0 = time.time()
n = 0
while time.time() - t0 < secs:
    pkt = bytes([0x80, (0x80 if n == 0 else 0) | pt]) + struct.pack(">HI", seq & 0xFFFF, ts) + ssrc + bytes([0xF8, 0xFF, 0xFE])
    s.sendall(b"$" + bytes([10]) + struct.pack(">H", len(pkt)) + pkt)
    try:
        while s.recv(65536):
            pass
    except BlockingIOError:
        pass
    seq, ts, n = seq + 1, ts + 960, n + 1
    time.sleep(0.02)
s.setblocking(True)
print("sent", n, "Opus packets with payload type", pt)
time.sleep(5)
cseq += 1
s.sendall(f"TEARDOWN {base} RTSP/1.0\r\nCSeq: {cseq}\r\nSession: {session}\r\n\r\n".encode())
s.close()
