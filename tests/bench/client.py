#!/usr/bin/env python3
"""Minimal RTSP/TCP client: plays all tracks for N seconds, counts packets, bytes, lost packets and time to first video packet."""
import re, socket, struct, sys, time, json
url, secs = sys.argv[1], float(sys.argv[2])
m = re.match(r"rtsp://([^:/]+):(\d+)(/.*)", url); host, port = m.group(1), int(m.group(2))
t0 = time.time(); s = socket.create_connection((host, port)); buf = b""; cseq = 0
def req(method, u, hdr=""):
    global cseq, buf
    cseq += 1
    s.sendall(f"{method} {u} RTSP/1.0\r\nCSeq: {cseq}\r\nUser-Agent: bench\r\n{hdr}\r\n".encode())
    while True:
        while buf[:1] == b"$":            # skip early media
            if len(buf) < 4 or len(buf) < 4 + struct.unpack(">H", buf[2:4])[0]: break
            buf = buf[4 + struct.unpack(">H", buf[2:4])[0]:]
        if buf[:1] != b"$" and b"\r\n\r\n" in buf: break
        d = s.recv(65536)
        if not d: raise SystemExit("closed")
        buf += d
    head, buf = buf.split(b"\r\n\r\n", 1); head = head.decode()
    n = int((re.search(r"(?i)content-length:\s*(\d+)", head) or [0, 0])[1])
    while len(buf) < n: buf += s.recv(65536)
    body, buf = buf[:n].decode(), buf[n:]
    if " 200 " not in head.split("\r\n")[0]: raise SystemExit(head.split("\r\n")[0])
    return head, body
head, sdp = req("DESCRIBE", url, "Accept: application/sdp\r\n")
base = (re.search(r"(?i)content-base:\s*(\S+)", head) or [0, url + "/"])[1]
medias = re.findall(r"m=(\w+).*?a=control:(\S+)", sdp, re.S)
sess = ""; kinds = {}
for i, (kind, ctl) in enumerate(medias):
    u = ctl if ctl.startswith("rtsp://") else base.rstrip("/") + "/" + ctl
    h, _ = req("SETUP", u, f"Transport: RTP/AVP/TCP;unicast;interleaved={2*i}-{2*i+1}\r\n" + (f"Session: {sess}\r\n" if sess else ""))
    sess = re.search(r"(?i)session:\s*([^;\r\n]+)", h)[1]; kinds[2 * i] = kind
req("PLAY", url, f"Session: {sess}\r\nRange: npt=0.000-\r\n")
st = {k: dict(pkts=0, bytes=0, lost=0, last=None, frames=0) for k in kinds.values()}
first = None; t_play = time.time(); end = t_play + secs
s.settimeout(5)
while time.time() < end:
    while len(buf) >= 4 and buf[:1] == b"$":
        n = struct.unpack(">H", buf[2:4])[0]
        if len(buf) < 4 + n: break
        ch, pkt, buf = buf[1], buf[4:4 + n], buf[4 + n:]
        if ch in kinds and n >= 12:
            k = st[kinds[ch]]; seq = struct.unpack(">H", pkt[2:4])[0]
            if k["last"] is not None: k["lost"] += (seq - k["last"] - 1) & 0xFFFF
            k["last"] = seq; k["pkts"] += 1; k["bytes"] += n - 12; k["frames"] += pkt[1] >> 7
            if kinds[ch] == "video" and first is None: first = time.time() - t0
    else:
        if buf[:1] not in (b"$", b""):          # an RTSP message in between: drop it
            i = buf.find(b"\r\n\r\n"); buf = buf[i + 4:] if i >= 0 else buf
            if i >= 0: continue
    try: d = s.recv(262144)
    except socket.timeout: break
    if not d: break
    buf += d
for k in st.values(): k.pop("last")
print(json.dumps({"first_video_s": first and round(first, 3), "secs": round(time.time() - t_play, 1), **st}))
