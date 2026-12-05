#!/usr/bin/env python3
"""Test controller for umfula's HomeKit output, built on aiohomekit.

  hapctl.py pair   <name> <pin>      pair with the accessory advertised as <name>, save state/<name>.json
  hapctl.py dump   <name>            print /accessories as JSON
  hapctl.py get    <name> aid.iid..  read characteristics
  hapctl.py put    <name> aid.iid=value ..
  hapctl.py events <name> <seconds> aid.iid..   subscribe and print the notifications that arrive
  hapctl.py pairings <name>          list pairings
  hapctl.py unpair <name>            remove our pairing
  hapctl.py hksv3 <name> <seconds> [own ip]   HKSV3: read the new characteristics, provision the camera with a test CA
                                     (certificate, Camera Key, a local HTTP/2 publishing point), pull a recording,
                                     command an upload as a hub does, then decrypt and probe the clip
  hapctl.py stream3 <name> <tier> <seconds> [own ip]   HKSV3 multi-tier live view: H.265 + Opus under the camera's own keys
  hapctl.py record <name> <seconds>  recording (HomeKit Secure Video): switch it on, open a data stream, ask for a
                                     recording, check what arrives with ffprobe, close
  hapctl.py stream <name> <service iid> <width> <height> <kbit/s> <seconds> [own ip]
                                     live view: set up, start, let FFmpeg receive and decode the SRTP, end;
                                     with HAPCTL_TALK=1 it also talks (Opus silence to the accessory)

State is kept in /work/state so a pairing survives between runs.
"""
import asyncio, json, os, socket, sys
from zeroconf.asyncio import AsyncZeroconf, AsyncServiceBrowser
from aiohomekit.controller import Controller

STATE = os.environ.get("HAPCTL_STATE", "/work/state")


def my_address():
    """This machine's LAN address (HAPCTL_ADDR wins): where the accessory sends media."""
    if os.environ.get("HAPCTL_ADDR"):
        return os.environ["HAPCTL_ADDR"]
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as s:
        s.connect(("192.0.2.1", 9))  # no packet is sent; picks the outgoing interface
        return s.getsockname()[0]


# The data stream derives its keys from the secret of the accessory connection, which aiohomekit does not keep.
import aiohomekit.protocol as _proto
CAPTURED = []
_hkdf = _proto.hkdf_derive


def _capture(key, salt, info, length=32):
    if salt == b"Control-Salt" and key not in CAPTURED:
        CAPTURED.append(key)
    return _hkdf(key, salt, info, length=length)


_proto.hkdf_derive = _capture


def tlv(*items):
    out = b""
    for t, v in items:
        if isinstance(v, int):
            v = bytes([v])
        if not v:
            out += bytes([t, 0])
        for i in range(0, len(v), 255):
            out += bytes([t, len(v[i:i + 255])]) + v[i:i + 255]
    return out


def untlv(b):
    out, i = [], 0
    while i < len(b):
        t, l = b[i], b[i + 1]
        v = b[i + 2:i + 2 + l]
        if out and out[-1][0] == t and len(out[-1][1]) % 255 == 0 and out[-1][1]:
            out[-1] = (t, out[-1][1] + v)
        else:
            out.append((t, v))
        i += 2 + l
    return out


def first(items, t):
    return next((v for k, v in items if k == t), None)


# ---- OPACK (the message encoding of HomeKit Data Stream), written from the format, independent of umfula's.
def op_enc(v):
    import struct
    if v is None:
        return b"\x04"
    if v is True:
        return b"\x01"
    if v is False:
        return b"\x02"
    if isinstance(v, int):
        if 0 <= v <= 39:
            return bytes([8 + v])
        return b"\x33" + struct.pack("<q", v)
    if isinstance(v, str):
        b = v.encode()
        return (bytes([0x40 + len(b)]) if len(b) <= 32 else b"\x61" + bytes([len(b)])) + b
    if isinstance(v, bytes):
        return (bytes([0x70 + len(v)]) if len(v) <= 32 else b"\x93" + struct.pack("<I", len(v))) + v
    if isinstance(v, list):
        return bytes([0xD0 + len(v)]) + b"".join(op_enc(x) for x in v)
    if isinstance(v, dict):
        return bytes([0xE0 + len(v)]) + b"".join(op_enc(k) + op_enc(x) for k, x in v.items())
    raise TypeError(v)


def op_dec(b, pos=0, seen=None):
    import struct
    seen = [] if seen is None else seen
    t = b[pos]
    pos += 1

    def track(v, pos):
        seen.append(v)
        return v, pos
    if t == 1:
        return True, pos
    if t == 2:
        return False, pos
    if t == 4:
        return None, pos
    if t == 7:
        return -1, pos
    if 8 <= t <= 0x2F:
        return t - 8, pos
    if 0x30 <= t <= 0x33:
        n = 1 << (t - 0x30)
        return track(int.from_bytes(b[pos:pos + n], "little", signed=True), pos + n)
    if t == 0x35:
        return track(struct.unpack("<f", b[pos:pos + 4])[0], pos + 4)
    if t in (0x36, 0x06):
        return track(struct.unpack("<d", b[pos:pos + 8])[0], pos + 8)
    if t == 0x40:
        return "", pos
    if 0x41 <= t <= 0x60:
        return track(b[pos:pos + t - 0x40].decode(), pos + t - 0x40)
    if 0x61 <= t <= 0x64:
        n = 1 << (t - 0x61)
        l = int.from_bytes(b[pos:pos + n], "little")
        return track(b[pos + n:pos + n + l].decode(), pos + n + l)
    if t == 0x70:
        return b"", pos
    if 0x71 <= t <= 0x90:
        return track(bytes(b[pos:pos + t - 0x70]), pos + t - 0x70)
    if 0x91 <= t <= 0x94:
        n = 1 << (t - 0x91)
        l = int.from_bytes(b[pos:pos + n], "little")
        return track(bytes(b[pos + n:pos + n + l]), pos + n + l)
    if 0xA0 <= t <= 0xC0:
        return seen[t - 0xA0], pos
    if 0xD0 <= t <= 0xDF:
        out = []
        while (t == 0xDF and b[pos] != 3) or (t != 0xDF and len(out) < t - 0xD0):
            v, pos = op_dec(b, pos, seen)
            out.append(v)
        return out, pos + (t == 0xDF)
    if 0xE0 <= t <= 0xEF:
        out = {}
        while (t == 0xEF and b[pos] != 3) or (t != 0xEF and len(out) < t - 0xE0):
            k, pos = op_dec(b, pos, seen)
            v, pos = op_dec(b, pos, seen)
            out[k] = v
        return out, pos + (t == 0xEF)
    raise ValueError(f"OPACK tag {t:#x}")


class DataStream:
    """The controller's end of a HomeKit Data Stream."""

    def __init__(self, reader, writer, send_key, recv_key):
        from cryptography.hazmat.primitives.ciphers.aead import ChaCha20Poly1305
        self.r, self.w = reader, writer
        self.out, self.inp = ChaCha20Poly1305(send_key), ChaCha20Poly1305(recv_key)
        self.nout = self.nin = 0

    async def send(self, header, message=None):
        h = op_enc(header)
        payload = bytes([len(h)]) + h + op_enc({} if message is None else message)
        head = bytes([1]) + len(payload).to_bytes(3, "big")
        self.w.write(head + self.out.encrypt(bytes(4) + self.nout.to_bytes(8, "little"), payload, head))
        self.nout += 1
        await self.w.drain()

    async def recv(self):
        head = await self.r.readexactly(4)
        sealed = await self.r.readexactly(int.from_bytes(head[1:], "big") + 16)
        plain = self.inp.decrypt(bytes(4) + self.nin.to_bytes(8, "little"), sealed, head)
        self.nin += 1
        header, used = op_dec(plain, 1)
        assert used == 1 + plain[0], "header length"
        message = op_dec(plain, used)[0] if used < len(plain) else {}
        return header, message


async def record(p, secs, host):
    import base64, struct, subprocess, time
    from cryptography.hazmat.primitives import hashes
    from cryptography.hazmat.primitives.kdf.hkdf import HKDF
    b64 = lambda b: base64.b64encode(b).decode()
    await p._ensure_connected()
    conn = p.connection
    assert CAPTURED, "the session secret was not captured"
    shared = CAPTURED[-1]
    pid = [int(time.time()) & 0xFFFF]

    async def timed(iid, value):
        pid[0] += 1
        r = await conn.put_json("/prepare", {"ttl": 5000, "pid": pid[0]})
        assert r.get("status") == 0, f"prepare: {r}"
        r = await conn.put_json("/characteristics", {"characteristics": [{"aid": 1, "iid": iid, "value": value}], "pid": pid[0]})
        assert not r, f"timed write {iid}: {r}"

    # A write without prepare must be refused.
    r = await conn.put_json("/characteristics", {"characteristics": [{"aid": 1, "iid": 129, "value": 1}]})
    print("recording switch without a timed write:", (r.get("characteristics") or [{}])[0].get("status"))
    u32 = lambda v: struct.pack("<I", v)
    u16 = lambda v: struct.pack("<H", v)
    general = tlv((1, u32(4000)), (2, struct.pack("<Q", 1)), (3, tlv((1, 0), (2, tlv((1, u32(4000)))))))
    video = tlv((1, 0), (2, tlv((1, 1), (2, 2), (3, u32(2000)), (4, u32(4000)))), (3, tlv((1, u16(1920)), (2, u16(1080)), (3, 30))))
    audio = tlv((1, 0), (2, tlv((1, 1), (2, 0), (3, 1), (4, u32(24)))))
    r = await p.put_characteristics([(1, 133, b64(tlv((1, general), (2, video), (3, audio))))])
    assert not r, f"selected recording configuration: {r}"
    await timed(134, 1)
    await timed(129, 1)
    got = await p.get_characteristics([(1, 129), (1, 134), (1, 133), (1, 82)])
    print("recording on:", got[(1, 129)]["value"], "audio:", got[(1, 134)]["value"], "configuration kept:", len(base64.b64decode(got[(1, 133)]["value"])), "bytes; motion sensor active:", got[(1, 82)]["value"])
    print("waiting 7 s for the prebuffer")
    await asyncio.sleep(7)
    salt = os.urandom(32)
    r = await conn.put_json("/characteristics", {"characteristics": [{"aid": 1, "iid": 114, "value": b64(tlv((1, 0), (2, 0), (3, salt))), "r": True}]})
    c = r["characteristics"][0]
    resp = untlv(base64.b64decode(c["value"]))
    assert first(resp, 1) == b"\0", f"setup data stream: {resp}"
    port = struct.unpack("<H", first(untlv(first(resp, 2)), 1))[0]
    both = salt + first(resp, 3)
    key = lambda info: HKDF(hashes.SHA512(), 32, both, info).derive(shared)
    reader, writer = await asyncio.open_connection(host, port)
    ds = DataStream(reader, writer, key(b"HDS-Write-Encryption-Key"), key(b"HDS-Read-Encryption-Key"))
    await ds.send({"protocol": "control", "request": "hello", "id": 1})
    h, m = await asyncio.wait_for(ds.recv(), 5)
    print("data stream on port", port, "hello ->", h)
    t0 = time.time()
    await ds.send({"protocol": "dataSend", "request": "open", "id": 2}, {"target": "controller", "type": "ipcamera.recording", "streamId": 1})
    out = open("/work/state/recording.mp4", "wb")
    segments, pieces, first_at, sizes, part = [], 0, None, [], b""
    while time.time() - t0 < secs:
        try:
            h, m = await asyncio.wait_for(ds.recv(), 1)
        except asyncio.TimeoutError:
            continue
        if h.get("response") == "open":
            print("open ->", h.get("status"), m)
            if h.get("status") != 0:
                break
            continue
        if h.get("event") == "close":
            print("the accessory closed the stream:", m)
            break
        if h.get("event") != "data":
            print("other message:", h, m)
            continue
        for pkt in m["packets"]:
            md = pkt["metadata"]
            pieces += 1
            first_at = first_at or time.time() - t0
            if md["dataChunkSequenceNumber"] == 1:
                part, total = b"", md["dataTotalSize"]
            part += pkt["data"]
            if md["isLastDataChunk"]:
                assert len(part) == total, (len(part), total)
                segments.append((md["dataType"], md["dataSequenceNumber"], len(part), round(time.time() - t0, 2)))
                out.write(part)
    out.close()
    await ds.send({"protocol": "dataSend", "event": "close"}, {"streamId": 1, "reason": 0})
    await asyncio.sleep(0.5)
    writer.close()
    print(f"segments: {len(segments)} in {pieces} pieces, first after {first_at or -1:.2f} s")
    for s in segments[:8]:
        print("  ", s)
    kinds = [s[0] for s in segments]
    print("starts with the initialization segment:", kinds[:1] == ["mediaInitialization"], "| sequence numbers in order:", [s[1] for s in segments] == list(range(1, len(segments) + 1)))
    probe = subprocess.run(["ffprobe", "-v", "error", "-count_frames", "-show_entries", "stream=codec_name,profile,width,height,sample_rate,nb_read_frames,duration:format=duration", "-of", "compact", "/work/state/recording.mp4"], capture_output=True, text=True)
    print("ffprobe:", probe.stdout.strip().replace("\n", " ; "), "| errors:", probe.stderr.strip()[:300] or "none")
    await timed(129, 0)
    print("recording switched off again")


def ogg_opus(packets):
    """Opus packets as an Ogg Opus file (RFC 7845), one packet per page."""
    import struct, zlib

    def crc(data):
        c = 0
        for b in data:
            c ^= b << 24
            for _ in range(8):
                c = ((c << 1) ^ 0x04C11DB7) & 0xFFFFFFFF if c & 0x80000000 else (c << 1) & 0xFFFFFFFF
        return c

    def page(payload, granule, seq, flags):
        segs = [255] * (len(payload) // 255) + [len(payload) % 255]
        head = b"OggS" + bytes([0, flags]) + struct.pack("<qIII", granule, 1, seq, 0) + bytes([len(segs)]) + bytes(segs)
        c = crc(head + payload)
        return head[:22] + struct.pack("<I", c) + head[26:] + payload

    out = page(b"OpusHead" + bytes([1, 1]) + struct.pack("<HIh", 312, 48000, 0) + b"\0", 0, 0, 2)
    out += page(b"OpusTags" + struct.pack("<I", 6) + b"umfula" + struct.pack("<I", 0), 0, 1, 0)
    granule = 0
    for i, pkt in enumerate(packets):
        toc = pkt[0]
        cfg = toc >> 3
        one = [480, 960, 1920, 2880][cfg & 3] if cfg < 12 else ([480, 960][cfg & 1] if cfg < 16 else [120, 240, 480, 960][cfg & 3])
        n = 1 if toc & 3 == 0 else 2 if toc & 3 in (1, 2) else pkt[1] & 0x3F
        granule += one * n
        out += page(pkt, granule, i + 2, 4 if i + 1 == len(packets) else 0)
    return out


class SrtpCheck:
    """AES_CM_128_HMAC_SHA1_80 receiver, enough to check tags and read payloads (RFC 3711)."""

    def __init__(self, key, salt):
        from cryptography.hazmat.primitives.ciphers import Cipher, algorithms, modes
        self.C, self.A, self.M = Cipher, algorithms, modes

        def derive(label, n):
            iv = bytearray(salt + b"\0\0")
            iv[7] ^= label
            return self.C(self.A.AES(key), self.M.CTR(bytes(iv))).encryptor().update(bytes(n))
        self.k, self.a, self.s = derive(0, 16), derive(1, 20), derive(2, 14)
        self.ck, self.ca, self.cs = derive(3, 16), derive(4, 20), derive(5, 14)
        self.roc, self.last = 0, None

    def tag(self, key, data):
        import hmac, hashlib
        return hmac.new(key, data, hashlib.sha1).digest()[:10]

    def rtp(self, pkt):
        import struct
        seq = struct.unpack(">H", pkt[2:4])[0]
        if self.last is not None and seq < self.last and self.last - seq > 0x8000:
            self.roc += 1
        self.last = seq
        body, tag = pkt[:-10], pkt[-10:]
        if self.tag(self.a, body + struct.pack(">I", self.roc)) != tag:
            return None
        iv = bytearray(self.s + b"\0\0")
        for i in range(4):
            iv[4 + i] ^= pkt[8 + i]
        for i, b in enumerate(((self.roc << 16) | seq).to_bytes(6, "big")):
            iv[8 + i] ^= b
        return self.C(self.A.AES(self.k), self.M.CTR(bytes(iv))).decryptor().update(body[12:])

    def protect(self, pkt):
        """Sender side (talk): encrypt an RTP packet with a 12-byte header and append the tag."""
        import struct
        seq = struct.unpack(">H", pkt[2:4])[0]
        if self.last is not None and seq < self.last and self.last - seq > 0x8000:
            self.roc += 1
        self.last = seq
        iv = bytearray(self.s + b"\0\0")
        for i in range(4):
            iv[4 + i] ^= pkt[8 + i]
        for i, b in enumerate(((self.roc << 16) | seq).to_bytes(6, "big")):
            iv[8 + i] ^= b
        body = pkt[:12] + self.C(self.A.AES(self.k), self.M.CTR(bytes(iv))).encryptor().update(pkt[12:])
        return body + self.tag(self.a, body + struct.pack(">I", self.roc))

    def rtcp_ok(self, pkt):
        return self.tag(self.ca, pkt[:-10]) == pkt[-10:]


async def stream(p, svc, width, height, kbps, secs, my_ip):
    import base64, socket, struct, subprocess, re
    b64 = lambda b: base64.b64encode(b).decode()
    status_iid, selected_iid, setup_iid = svc + 1, svc + 5, svc + 6
    # Two free UDP ports; FFmpeg binds the video one.
    socks = [socket.socket(socket.AF_INET, socket.SOCK_DGRAM) for _ in range(2)]
    for s in socks:
        s.bind(("0.0.0.0", 0))
    vport, aport = [s.getsockname()[1] for s in socks]
    socks[0].close()
    arx = socks[1]
    arx.setblocking(False)
    sid, key, salt = os.urandom(16), os.urandom(16), os.urandom(14)
    akey, asalt = os.urandom(16), os.urandom(14)
    srtp = tlv((1, 0), (2, key), (3, salt))
    req = tlv((1, sid), (3, tlv((1, 0), (2, my_ip.encode()), (3, struct.pack("<H", vport)), (4, struct.pack("<H", aport)))), (4, srtp), (5, tlv((1, 0), (2, akey), (3, asalt))))
    r = await p.put_characteristics([(1, setup_iid, b64(req))])
    assert not r, f"SetupEndpoints write: {r}"
    got = await p.get_characteristics([(1, setup_iid), (1, status_iid)])
    resp = untlv(base64.b64decode(got[(1, setup_iid)]["value"]))
    st = first(resp, 2)[0]
    addr = untlv(first(resp, 3) or b"")
    print("setup status", st, "session echoed", first(resp, 1) == sid, "accessory", (first(addr, 2) or b"").decode(), struct.unpack("<H", first(addr, 3) or b"\0\0")[0],
          "key echoed", first(untlv(first(resp, 4) or b""), 2) == key, "ssrc", (first(resp, 6) or b"").hex(), "streaming status", base64.b64decode(got[(1, status_iid)]["value"]).hex())
    assert st == 0
    # We receive the packets ourselves (and answer now and then, so the accessory sees a live controller);
    # each one is checked and decrypted here, and also passed on untouched to FFmpeg, whose own SRTP code
    # decrypts and decodes it.
    rx = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    rx.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 8 << 20)
    rx.bind(("0.0.0.0", vport))
    rx.setblocking(False)
    relay = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    relay.bind(("127.0.0.1", 0))
    fport = relay.getsockname()[1] + 1 if relay.getsockname()[1] % 2 else relay.getsockname()[1] + 2
    sdp = f"v=0\no=- 0 0 IN IP4 127.0.0.1\ns=hap\nc=IN IP4 127.0.0.1\nt=0 0\nm=video {fport} RTP/SAVP 99\na=rtpmap:99 H264/90000\na=fmtp:99 packetization-mode=1\na=crypto:1 AES_CM_128_HMAC_SHA1_80 inline:{b64(key + salt)}\n"
    open("/tmp/s.sdp", "w").write(sdp)
    ff = subprocess.Popen(["ffmpeg", "-hide_banner", "-loglevel", "info", "-protocol_whitelist", "file,udp,rtp,srtp", "-analyzeduration", "3000000", "-i", "/tmp/s.sdp",
                           "-an", "-map", "0:v", "-f", "null", "-", "-map", "0:v", "-vf", "fps=1", "-update", "1", "-q:v", "4", "-y", "/work/state/last.jpg"],
                          stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    await asyncio.sleep(0.7)
    ssrc4 = os.urandom(4)
    vtlv = lambda w, h, k: tlv((1, 0), (2, tlv((1, 1), (2, 2), (3, 0))), (3, tlv((1, struct.pack("<H", w)), (2, struct.pack("<H", h)), (3, 30))),
                               (4, tlv((1, 99), (2, ssrc4), (3, struct.pack("<H", k)), (4, struct.pack("<f", 0.5)), (5, struct.pack("<H", 1378)))))
    video = vtlv(width, height, kbps)
    # HAPCTL_RECONF="6:640:360:132,14:1280:720:299": Reconfigure at 6 s to 640x360 at 132 kbit/s, and so on (as Home does).
    reconf = sorted((float(t), int(w), int(h), int(k)) for t, w, h, k in (x.split(":") for x in os.environ.get("HAPCTL_RECONF", "").split(",") if x))
    audio = tlv((1, 3), (2, tlv((1, 1), (2, 0), (3, 1), (4, 20))), (3, tlv((1, 110), (2, os.urandom(4)), (3, struct.pack("<H", 24)), (4, struct.pack("<f", 5.0)), (6, 13))), (4, 0))
    loop = asyncio.get_event_loop()
    t0 = loop.time()
    r = await p.put_characteristics([(1, selected_iid, b64(tlv((1, tlv((1, sid), (2, 1))), (2, video), (3, audio))))])
    assert not r, f"Start: {r}"
    check = SrtpCheck(key, salt)
    acheck = SrtpCheck(akey, asalt)
    # Talk (HAPCTL_TALK=1): Opus silence to the accessory's audio port, 20 ms per packet, with our audio key.
    talk = os.environ.get("HAPCTL_TALK") == "1"
    # To our own address (the accessory's port), so the packets come from the address we gave it: the
    # accessory takes sound only from there, and the address it names may be a Docker bridge on this host.
    talk_to = (my_ip, struct.unpack("<H", first(addr, 4) or b"\0\0")[0])
    talk_srtp, talk_seq, talk_ts, talk_ssrc, talk_next, talk_sent = SrtpCheck(akey, asalt), 1000, 0, os.urandom(4), 0.0, 0
    au = dict(rtp=0, rtcp=0, bad_tag=0, steps={}, tocs={}, sizes=[], last_ts=None, first=None, pt=set())
    opus_out = []
    stats = dict(rtp=0, rtcp=0, bad_tag=0, bytes=0, first=None, lost=0, frames=0, key=0, nal_types=set())
    last_seq, src, last_keepalive, h264 = None, None, 0, open("/work/state/last.h264", "wb")
    # Receive first, look later: checking each packet as it comes is slow enough in Python to lose some.
    got_video, got_audio = [], []
    while loop.time() - t0 < secs:
        idle = True
        try:
            while True:
                got_audio.append((loop.time() - t0, arx.recvfrom(2048)[0]))
                idle = False
        except BlockingIOError:
            pass
        try:
            for _ in range(64):
                pkt, src = rx.recvfrom(2048)
                got_video.append((loop.time() - t0, pkt))
                relay.sendto(pkt, ("127.0.0.1", fport))
                idle = False
        except BlockingIOError:
            pass
        if talk and loop.time() - t0 >= talk_next and loop.time() - t0 > 1.0:
            pkt = bytes([0x80, 110]) + struct.pack(">HI", talk_seq & 0xFFFF, talk_ts & 0xFFFFFFFF) + talk_ssrc + bytes([0xF8, 0xFF, 0xFE])
            arx.sendto(talk_srtp.protect(pkt), talk_to)
            talk_seq, talk_ts, talk_next, talk_sent = talk_seq + 1, talk_ts + 320, (talk_next or loop.time() - t0) + 0.02, talk_sent + 1
            idle = False
        if reconf and loop.time() - t0 >= reconf[0][0]:
            _, rw, rh, rk = reconf.pop(0)
            r = await p.put_characteristics([(1, selected_iid, b64(tlv((1, tlv((1, sid), (2, 4))), (2, vtlv(rw, rh, rk)))))])
            print(f"reconfigure at {loop.time() - t0:.1f} s: {rw}x{rh} at {rk} kbit/s:", r or "ok")
        if src and loop.time() - last_keepalive > 2:
            rx.sendto(bytes([0x80, 201, 0, 1, 0, 0, 0, 1]) + bytes(14), src)
            last_keepalive = loop.time()
        if idle:
            await asyncio.sleep(0.001)
    for at, apkt in got_audio:
        if 200 <= apkt[1] <= 204:
            au["rtcp"] += 1
            au["bad_tag"] += not acheck.rtcp_ok(apkt)
            continue
        au["rtp"] += 1
        au["first"] = au["first"] if au["first"] is not None else at
        au["pt"].add(apkt[1] & 0x7F)
        body = acheck.rtp(apkt)
        if body is None:
            au["bad_tag"] += 1
            continue
        ts = struct.unpack(">I", apkt[4:8])[0]
        if au["last_ts"] is not None:
            step = (ts - au["last_ts"]) & 0xFFFFFFFF
            au["steps"][step] = au["steps"].get(step, 0) + 1
        au["last_ts"] = ts
        au["tocs"][body[0]] = au["tocs"].get(body[0], 0) + 1
        au["sizes"].append(len(body))
        opus_out.append(body)
    for at, pkt in got_video:
        if 200 <= pkt[1] <= 204:
            stats["rtcp"] += 1
            stats["bad_tag"] += not check.rtcp_ok(pkt)
            continue
        stats["rtp"] += 1
        stats["bytes"] += len(pkt)
        if stats["first"] is None:
            stats["first"] = at
        plain = check.rtp(pkt)
        if plain is None:
            stats["bad_tag"] += 1
            continue
        seq = struct.unpack(">H", pkt[2:4])[0]
        if last_seq is not None and seq != (last_seq + 1) & 0xFFFF:
            stats["lost"] += 1
        last_seq = seq
        nal = plain[0] & 0x1F
        if nal == 28:
            if plain[1] & 0x80:
                h264.write(b"\0\0\0\1" + bytes([plain[0] & 0xE0 | plain[1] & 0x1F]))
                stats["nal_types"].add(plain[1] & 0x1F)
                stats["key"] += (plain[1] & 0x1F) == 5
            h264.write(plain[2:])
        else:
            h264.write(b"\0\0\0\1" + plain)
            stats["nal_types"].add(nal)
            stats["key"] += nal == 5
        stats["frames"] += pkt[1] >> 7
    h264.close()
    took = loop.time() - t0
    # Received video per second (payload bytes, RTP only).
    per_s = {}
    for at, pkt in got_video:
        if not 200 <= pkt[1] <= 204:
            per_s[int(at)] = per_s.get(int(at), 0) + len(pkt) - 22
    print("video kbit/s per second:", " ".join(f"{per_s.get(s, 0) * 8 // 1000}" for s in range(int(took) + 1)))
    print(f"received {stats['rtp']} RTP + {stats['rtcp']} RTCP packets from {src}, {stats['bytes'] * 8 / took / 1000:.0f} kbit/s, first after {stats['first'] or -1:.2f} s, "
          f"{stats['frames']} frames ({stats['key']} key), gaps {stats['lost']}, failed tags {stats['bad_tag']}, NAL types {sorted(stats['nal_types'])}")
    if au["rtp"]:
        # The Opus packets, put in an Ogg file so FFmpeg (libopus) can decode them.
        ogg = ogg_opus(opus_out)
        open("/work/state/last.opus", "wb").write(ogg)
        probe = subprocess.run(["ffmpeg", "-v", "error", "-i", "/work/state/last.opus", "-f", "null", "-"], capture_output=True, text=True)
        dur = subprocess.run(["ffprobe", "-v", "error", "-show_entries", "format=duration:stream=codec_name,sample_rate,channels", "-of", "compact", "/work/state/last.opus"], capture_output=True, text=True)
        print(f"sound: {au['rtp']} RTP + {au['rtcp']} RTCP packets, payload type {sorted(au['pt'])}, first after {au['first']:.2f} s, failed tags {au['bad_tag']}, "
              f"timestamp steps {au['steps']}, first bytes {{{', '.join(f'{k:#x}: {v}' for k, v in au['tocs'].items())}}}, {sum(au['sizes']) * 8 / took / 1000:.0f} kbit/s")
        print("sound decodes:", dur.stdout.strip().replace("\n", " ; "), "| decode errors:", len(probe.stderr.strip().splitlines()), probe.stderr.strip()[:160])
    else:
        print("sound: no packets")
    await asyncio.sleep(0.5)
    ff.terminate()
    text = (await loop.run_in_executor(None, ff.communicate))[0]
    m = re.findall(r"Stream #0:0.*", text)
    frames = re.findall(r"frame=\s*(\d+)", text)
    errs = [l for l in text.splitlines() if re.search(r"error|corrupt|missed|invalid|concealing|auth", l, re.I)]
    if talk:
        print("talk: sent", talk_sent, "Opus packets to", talk_to)
    print("ffmpeg (its own SRTP):", m[0].strip() if m else "no stream found", "| frames decoded:", frames[-1] if frames else 0, "| complaints:", len(errs), [e[-60:] for e in errs[:2]])
    probe = subprocess.run(["ffprobe", "-v", "error", "-count_frames", "-select_streams", "v", "-show_entries", "stream=codec_name,profile,width,height,nb_read_frames", "-of", "csv=p=0", "/work/state/last.h264"], capture_output=True, text=True)
    print("our decrypt -> ffprobe:", probe.stdout.strip(), "| decode errors:", len(probe.stderr.strip().splitlines()))
    sizes = subprocess.run(["ffprobe", "-v", "error", "-select_streams", "v", "-show_entries", "frame=width,height", "-of", "csv=p=0", "/work/state/last.h264"], capture_output=True, text=True).stdout.split()
    runs = []
    for s in sizes:
        if runs and runs[-1][0] == s:
            runs[-1][1] += 1
        else:
            runs.append([s, 1])
    print("picture sizes in order (size x frames):", ", ".join(f"{s.replace(',', 'x')} x{n}" for s, n in runs))
    got = await p.get_characteristics([(1, status_iid)])
    print("streaming status while running:", base64.b64decode(got[(1, status_iid)]["value"]).hex())
    r = await p.put_characteristics([(1, selected_iid, b64(tlv((1, tlv((1, sid), (2, 0))))))])
    got = await p.get_characteristics([(1, status_iid)])
    print("end:", r or "ok", "streaming status after end:", base64.b64decode(got[(1, status_iid)]["value"]).hex())


def ingest_server(port, certfile, keyfile, cafile, files):
    """An HTTP/2 server with mutual TLS that keeps every PUT, as an HKSV3 publishing point takes them (201)."""
    import socket, ssl, threading
    import h2.config, h2.connection, h2.events
    ctx = ssl.create_default_context(ssl.Purpose.CLIENT_AUTH)
    ctx.load_cert_chain(certfile, keyfile)
    ctx.load_verify_locations(cafile)
    ctx.verify_mode = ssl.CERT_REQUIRED
    ctx.set_alpn_protocols(["h2"])
    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    srv.bind(("0.0.0.0", port))
    srv.listen(8)

    def handle(sock):
        conn = h2.connection.H2Connection(config=h2.config.H2Configuration(client_side=False, header_encoding="utf-8"))
        conn.initiate_connection()
        sock.sendall(conn.data_to_send())
        heads, bodies = {}, {}
        try:
            while True:
                data = sock.recv(65536)
                if not data:
                    break
                for ev in conn.receive_data(data):
                    if isinstance(ev, h2.events.RequestReceived):
                        heads[ev.stream_id] = dict(ev.headers)
                        bodies[ev.stream_id] = b""
                    elif isinstance(ev, h2.events.DataReceived):
                        bodies[ev.stream_id] += ev.data
                        conn.acknowledge_received_data(ev.flow_controlled_length, ev.stream_id)
                    elif isinstance(ev, h2.events.StreamEnded):
                        h = heads.get(ev.stream_id, {})
                        files.append((h.get(":method"), h.get(":path"), h.get("user-agent"), h.get("content-type"), h.get("x-extinf-duration"),
                                      bodies.get(ev.stream_id, b""), sock.getpeercert() is not None))
                        conn.send_headers(ev.stream_id, [(":status", "201")], end_stream=True)
                sock.sendall(conn.data_to_send())
        except Exception as e:
            files.append(("error", str(e), None, None, None, b"", False))

    def serve():
        while True:
            s, _ = srv.accept()
            try:
                tls = ctx.wrap_socket(s, server_side=True)
            except Exception as e:
                files.append(("tls-error", str(e), None, None, None, b"", False))
                continue
            threading.Thread(target=handle, args=(tls,), daemon=True).start()

    threading.Thread(target=serve, daemon=True).start()


async def hksv3_check(p, secs, host, my_ip):
    import base64, datetime, ipaddress, json as _json, struct, subprocess, time
    from cryptography import x509
    from cryptography.x509.oid import ExtendedKeyUsageOID, NameOID
    from cryptography.hazmat.primitives import hashes, serialization
    from cryptography.hazmat.primitives.asymmetric import ec
    from cryptography.hazmat.primitives.asymmetric.utils import encode_dss_signature
    from cryptography.hazmat.primitives.ciphers.aead import AESGCM
    from cryptography.hazmat.primitives.kdf.hkdf import HKDF
    b64 = lambda b: base64.b64encode(b).decode()
    await p._ensure_connected()
    conn = p.connection
    shared = CAPTURED[-1]
    pid = [int(time.time()) & 0xFFFF]

    async def timed(iid, value):
        pid[0] += 1
        r = await conn.put_json("/prepare", {"ttl": 5000, "pid": pid[0]})
        assert r.get("status") == 0, f"prepare: {r}"
        r = await conn.put_json("/characteristics", {"characteristics": [{"aid": 1, "iid": iid, "value": value}], "pid": pid[0]})
        assert not r, f"timed write {iid}: {r}"

    async def wr(iid, value):
        r = await conn.put_json("/characteristics", {"characteristics": [{"aid": 1, "iid": iid, "value": value, "r": True}]})
        c = r["characteristics"][0]
        assert c.get("status", 0) == 0, f"write {iid}: {c}"
        return base64.b64decode(c.get("value", ""))

    got = await p.get_characteristics([(1, 33), (1, 34), (1, 50), (1, 51), (1, 52), (1, 146), (1, 155)])
    val = lambda i: got[(1, i)].get("value")
    print("Camera Capabilities version", val(33), "| multi-tier Status Active", val(50))
    caps = untlv(base64.b64decode(val(34)))
    sensor = untlv(first(untlv(first(caps, 2)), 1))
    dims = untlv(first(sensor, 1))
    print("capabilities data version", first(caps, 1)[0], "| sensor", struct.unpack("<H", first(dims, 1))[0], "x", struct.unpack("<H", first(dims, 2))[0],
          "| tiers in capabilities", sum(1 for k, _ in sensor if k == 5))
    vt = untlv(base64.b64decode(val(51)))
    print("video tiers: codec", first(vt, 1)[0], "(2 = H.265), payload type", first(vt, 2)[0])
    for k, v in vt:
        if k == 3:
            t = untlv(v)
            print("   tier", struct.unpack("<I", first(t, 1))[0], "quality", first(t, 2)[0], struct.unpack("<I", first(t, 3))[0], "kbit/s",
                  struct.unpack("<H", first(t, 4))[0], "x", struct.unpack("<H", first(t, 5))[0], "@", first(t, 6)[0])
    at = untlv(base64.b64decode(val(52)))
    print("audio tier: codec", first(at, 1)[0], "(3 = Opus), payload type", first(at, 2)[0], "| certificate status", untlv(base64.b64decode(val(155))),
          "| key id", repr(val(146)))

    nonce = os.urandom(32)
    resp = untlv(await wr(153, b64(tlv((1, nonce)))))
    csr = x509.load_der_x509_csr(first(resp, 1))
    sig = first(resp, 2)
    csr.public_key().verify(encode_dss_signature(int.from_bytes(sig[:32], "big"), int.from_bytes(sig[32:], "big")), nonce, ec.ECDSA(hashes.SHA256()))
    print("CSR:", csr.subject.rfc4514_string(), "| request signature valid:", csr.is_signature_valid, "| nonce signature (64 bytes, raw r and s) valid")

    now = datetime.datetime.now(datetime.timezone.utc)
    day = datetime.timedelta(days=1)
    ca_key = ec.generate_private_key(ec.SECP256R1())
    ca_name = x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, "hapctl test CA")])
    ca = (x509.CertificateBuilder().subject_name(ca_name).issuer_name(ca_name).public_key(ca_key.public_key()).serial_number(1)
          .not_valid_before(now - day).not_valid_after(now + 60 * day).add_extension(x509.BasicConstraints(ca=True, path_length=None), True)
          .add_extension(x509.KeyUsage(False, False, False, False, False, True, True, False, False), True).sign(ca_key, hashes.SHA256()))
    client = (x509.CertificateBuilder().subject_name(csr.subject).issuer_name(ca_name).public_key(csr.public_key()).serial_number(2)
              .not_valid_before(now - day).not_valid_after(now + 60 * day).add_extension(x509.BasicConstraints(ca=False, path_length=None), True)
              .add_extension(x509.ExtendedKeyUsage([ExtendedKeyUsageOID.CLIENT_AUTH]), False).sign(ca_key, hashes.SHA256()))
    srv_key = ec.generate_private_key(ec.SECP256R1())
    srv = (x509.CertificateBuilder().subject_name(x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, my_ip)])).issuer_name(ca_name)
           .public_key(srv_key.public_key()).serial_number(3).not_valid_before(now - day).not_valid_after(now + 60 * day)
           .add_extension(x509.SubjectAlternativeName([x509.IPAddress(ipaddress.ip_address(my_ip))]), False)
           .add_extension(x509.ExtendedKeyUsage([ExtendedKeyUsageOID.SERVER_AUTH]), False).sign(ca_key, hashes.SHA256()))
    der = lambda c: c.public_bytes(serialization.Encoding.DER)
    os.makedirs("/tmp/ingest", exist_ok=True)
    open("/tmp/ingest/srv.pem", "wb").write(srv.public_bytes(serialization.Encoding.PEM))
    open("/tmp/ingest/srv.key", "wb").write(srv_key.private_bytes(serialization.Encoding.PEM, serialization.PrivateFormat.PKCS8, serialization.NoEncryption()))
    open("/tmp/ingest/ca.pem", "wb").write(ca.public_bytes(serialization.Encoding.PEM))
    files = []
    port = 8679
    ingest_server(port, "/tmp/ingest/srv.pem", "/tmp/ingest/srv.key", "/tmp/ingest/ca.pem", files)

    await timed(154, b64(tlv((1, der(client)), (2, der(ca)))))
    camera_key, key_number = os.urandom(32), int.from_bytes(os.urandom(6), "big")
    await timed(145, b64(tlv((1, camera_key), (2, key_number.to_bytes(8, "little")))))
    url = f"https://{my_ip}:{port}/hapctl/point/"
    r = await conn.put_json("/characteristics", {"characteristics": [{"aid": 1, "iid": 141, "value": b64(tlv((1, url.encode()), (2, tlv((1, der(ca))))))}]})
    assert not r, f"publishing point: {r}"
    got = await p.get_characteristics([(1, 146), (1, 155)])
    print("provisioned: key id", untlv(base64.b64decode(got[(1, 146)]["value"])), "| certificate status", untlv(base64.b64decode(got[(1, 155)]["value"])))

    await timed(134, 1)
    await timed(129, 1)
    print("recording on; waiting 7 s for the prebuffer")
    await asyncio.sleep(7)
    salt = os.urandom(32)
    r = await conn.put_json("/characteristics", {"characteristics": [{"aid": 1, "iid": 114, "value": b64(tlv((1, 0), (2, 0), (3, salt))), "r": True}]})
    resp = untlv(base64.b64decode(r["characteristics"][0]["value"]))
    dport = struct.unpack("<H", first(untlv(first(resp, 2)), 1))[0]
    both = salt + first(resp, 3)
    key = lambda info: HKDF(hashes.SHA512(), 32, both, info).derive(shared)
    reader, writer = await asyncio.open_connection(host, dport)
    ds = DataStream(reader, writer, key(b"HDS-Write-Encryption-Key"), key(b"HDS-Read-Encryption-Key"))
    await ds.send({"protocol": "control", "request": "hello", "id": 1})
    await asyncio.wait_for(ds.recv(), 5)
    t_snap = time.time()
    await ds.send({"protocol": "dataSend", "request": "open", "id": 3}, {"target": "controller", "type": "ipcamera.snapshot", "streamId": 9, "reason": "snapshot",
                                                                         "metadata": {"imageWidth": 640, "imageHeight": 360, "reason": 0}})
    while True:
        h, m = await asyncio.wait_for(ds.recv(), 10)
        if h.get("response") == "open":
            print("snapshot open ->", h.get("status"), m)
            continue
        if h.get("event") == "data":
            pkt = m["packets"][0]
            jpeg = pkt["data"]
            print("snapshot over the data stream:", len(jpeg), "bytes, JPEG:", jpeg[:2] == b"\xff\xd8", "| end of stream:", m.get("endOfStream"),
                  "| metadata", pkt["metadata"], "|", round(time.time() - t_snap, 2), "s")
            open("/work/state/hksv3-snapshot.jpg", "wb").write(jpeg)
            break
    await ds.send({"protocol": "dataSend", "request": "open", "id": 2}, {"target": "controller", "type": "ipcamera.recording", "streamId": 1, "reason": "record"})
    t0 = time.time()
    fragments, part, session = [], b"", 4242
    started = False
    while time.time() - t0 < secs:
        try:
            h, m = await asyncio.wait_for(ds.recv(), 1)
        except asyncio.TimeoutError:
            continue
        if h.get("response") == "open":
            print("open ->", h.get("status"), m)
            continue
        if h.get("event") == "close":
            print("the accessory closed the stream:", m)
            break
        if h.get("event") != "data":
            continue
        for pkt in m["packets"]:
            md = pkt["metadata"]
            if md["dataChunkSequenceNumber"] == 1:
                part = b""
            part += pkt["data"]
            if md["isLastDataChunk"] and md["dataType"] == "mediaInitialization":
                open("/work/state/hksv3-pulled.mp4", "wb").write(part)
            if md["isLastDataChunk"] and md["dataType"] == "mediaFragment":
                assert part[4:8] == b"prft", "a fragment without prft"
                ntp = struct.unpack(">Q", part[16:24])[0]
                fragments.append((ntp, len(part), round(time.time() - t0, 2)))
                with open("/work/state/hksv3-pulled.mp4", "ab") as f:
                    f.write(part)
                if len(fragments) == 2 and not started:
                    clip = await wr(137, b64(tlv((1, session.to_bytes(8, "little")), (2, 1), (3, fragments[0][0].to_bytes(8, "little")))))
                    print("Buffer Upload Command Start at the first fragment -> clip id", untlv(clip))
                    started = True
    print("fragments pulled:", len(fragments), "| prft times (s since 1900):", [round(f[0] / 2**32, 3) for f in fragments][:6])
    stop = fragments[-1][0] if fragments else 0
    await wr(137, b64(tlv((1, session.to_bytes(8, "little")), (2, 3), (4, stop.to_bytes(8, "little")), (5, 2))))
    print("Buffer Upload Command Stop at the last fragment's start (Finalize)")
    await ds.send({"protocol": "dataSend", "event": "close"}, {"streamId": 1, "reason": 0})
    await asyncio.sleep(8)
    writer.close()
    await timed(129, 0)
    probe = subprocess.run(["ffprobe", "-v", "error", "-count_frames", "-show_entries", "stream=codec_name,codec_tag_string,profile,width,height,sample_rate,nb_read_frames:format=duration",
                            "-of", "compact", "/work/state/hksv3-pulled.mp4"], capture_output=True, text=True)
    print("pulled recording, ffprobe:", probe.stdout.strip().replace("\n", " ; "), "| errors:", probe.stderr.strip()[:300] or "none")

    print("uploaded objects:", len(files))
    for f in files:
        print("  ", f[0], f[1], f[3], f"{len(f[5])} bytes", "extinf", f[4], "| client certificate:", f[6])
    if files:
        print("User-Agent:", files[0][2])
    content = HKDF(hashes.SHA256(), 32, None, b"HomeKit 1.0 CMAF Content").derive(camera_key)
    kid = format((key_number << 16) | 0x4000, "x")
    plain = b""
    for f in files:
        if f[1] and (f[1].endswith(".init") or f[1].endswith(".m4s")):
            b = f[5]
            plain += AESGCM(content).decrypt(b[:16], b[16:], None)
    for f in files:
        if f[1] and f[1].endswith(".m3u8"):
            print("---", f[1])
            print(f[5].decode())
    multi = next((f[5].decode() for f in files if f[1] and f[1].endswith("/index.m3u8") and "/high/" not in f[1]), "")
    if 'VALUE="' in multi:
        v = multi.split('com.apple.encrypted-datetime.timestamp",VALUE="')[1].split('"')[0]
        j = _json.loads(base64.b64decode(v))
        when = AESGCM(content).decrypt(base64.b64decode(j["iv"]), base64.b64decode(j["ciphertext"]) + base64.b64decode(j["tag"]), None)
        print("sealed start time:", when.decode(), "| kid", j["kid"], "matches:", j["kid"] == kid)
    open("/work/state/hksv3-clip.mp4", "wb").write(plain)
    probe = subprocess.run(["ffprobe", "-v", "error", "-count_frames", "-show_entries", "stream=codec_name,codec_tag_string,profile,width,height,sample_rate,nb_read_frames:format=duration",
                            "-of", "compact", "/work/state/hksv3-clip.mp4"], capture_output=True, text=True)
    print("decrypted clip, ffprobe:", probe.stdout.strip().replace("\n", " ; "), "| errors:", probe.stderr.strip()[:300] or "none")


async def stream3(p, tier, secs, my_ip):
    """HKSV3 live view: Setup Endpoints (iid 54) and RTP Streaming Control (iid 55) on the multi-tier service. The
    camera answers with its own SRTP keys, which open what it sends: H.265 (decoded by FFmpeg) and Opus."""
    import base64, socket, struct, subprocess, time
    b64 = lambda b: base64.b64encode(b).decode()
    await p._ensure_connected()
    conn = p.connection
    socks = [socket.socket(socket.AF_INET, socket.SOCK_DGRAM) for _ in range(2)]
    for x in socks:
        x.bind(("0.0.0.0", 0))
    vport, aport = [x.getsockname()[1] for x in socks]
    socks[0].close()
    arx = socks[1]
    arx.setblocking(False)
    sid, key, salt, akey, asalt = os.urandom(16), os.urandom(16), os.urandom(14), os.urandom(16), os.urandom(14)
    req = tlv((1, sid), (3, tlv((1, 0), (2, my_ip.encode()), (3, struct.pack("<H", vport)), (4, struct.pack("<H", aport)))),
              (4, tlv((1, 0), (2, key), (3, salt))), (5, tlv((1, 0), (2, akey), (3, asalt))))
    r = await p.put_characteristics([(1, 54, b64(req))])
    assert not r, f"Setup Endpoints: {r}"
    got = await p.get_characteristics([(1, 54)])
    resp = untlv(base64.b64decode(got[(1, 54)]["value"]))
    assert first(resp, 2)[0] == 0, f"setup status {first(resp, 2)}"
    addr = untlv(first(resp, 3))
    vs, aus = untlv(first(resp, 4)), untlv(first(resp, 5))
    ckey, csalt, cakey, casalt = first(vs, 2), first(vs, 3), first(aus, 2), first(aus, 3)
    print("setup: camera", first(addr, 2).decode(), struct.unpack("<H", first(addr, 3))[0], "| its own video key:", ckey != key, "| own audio key:", cakey != akey,
          "| SSRCs", first(resp, 6).hex(), first(resp, 7).hex())
    rx = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    rx.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 8 << 20)
    rx.bind(("0.0.0.0", vport))
    rx.setblocking(False)
    relay = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    relay.bind(("127.0.0.1", 0))
    fport = relay.getsockname()[1] + (1 if relay.getsockname()[1] % 2 else 2)
    sdp = (f"v=0\no=- 0 0 IN IP4 127.0.0.1\ns=hap\nc=IN IP4 127.0.0.1\nt=0 0\nm=video {fport} RTP/SAVP 99\na=rtpmap:99 H265/90000\n"
           f"a=crypto:1 AES_CM_128_HMAC_SHA1_80 inline:{b64(ckey + csalt)}\n")
    open("/tmp/s3.sdp", "w").write(sdp)
    ff = subprocess.Popen(["ffmpeg", "-hide_banner", "-loglevel", "info", "-protocol_whitelist", "file,udp,rtp,srtp", "-analyzeduration", "3000000", "-i", "/tmp/s3.sdp",
                           "-an", "-f", "null", "-"], stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    await asyncio.sleep(0.7)
    loop = asyncio.get_event_loop()
    t0 = loop.time()
    vssrc, assrc = os.urandom(4), os.urandom(4)
    ctl = tlv((1, sid), (2, 2), (3, struct.pack("<I", tier)), (4, vssrc), (5, struct.pack("<I", 1)), (6, assrc))
    r = await conn.put_json("/characteristics", {"characteristics": [{"aid": 1, "iid": 55, "value": b64(ctl), "r": True}]})
    ans = untlv(base64.b64decode(r["characteristics"][0].get("value", "")))
    print("RTP Streaming Control Start, tier", tier, "->", "status", first(ans, 2)[0] if first(ans, 2) else ans, "(0 = success)")
    vcheck, acheck = SrtpCheck(ckey, csalt), SrtpCheck(cakey, casalt)
    video, audio, src, last_ka = [], [], None, 0
    while loop.time() - t0 < secs:
        idle = True
        try:
            while True:
                audio.append(arx.recvfrom(2048)[0])
                idle = False
        except BlockingIOError:
            pass
        try:
            for _ in range(64):
                pkt, src = rx.recvfrom(2048)
                video.append((loop.time() - t0, pkt))
                relay.sendto(pkt, ("127.0.0.1", fport))
                idle = False
        except BlockingIOError:
            pass
        if src and loop.time() - last_ka > 2:
            rx.sendto(bytes([0x80, 201, 0, 1, 0, 0, 0, 1]) + bytes(14), src)
            last_ka = loop.time()
        if idle:
            await asyncio.sleep(0.001)
    r = await conn.put_json("/characteristics", {"characteristics": [{"aid": 1, "iid": 55, "value": b64(tlv((1, sid), (2, 1))), "r": True}]})
    ans = untlv(base64.b64decode(r["characteristics"][0].get("value", "")))
    print("End ->", first(ans, 2)[0] if first(ans, 2) else ans)
    await asyncio.sleep(1)
    ff.terminate()
    out = ff.communicate(timeout=10)[0]
    rtp = [p for _, p in video if not 192 <= p[1] <= 223]
    bad = sum(1 for p in rtp if vcheck.rtp(p) is None)
    types = {}
    vcheck2 = SrtpCheck(ckey, csalt)
    for p in rtp:
        body = vcheck2.rtp(p)
        if body:
            t = (body[0] >> 1) & 0x3F
            types[t] = types.get(t, 0) + 1
    tss = sorted({struct.unpack(">I", p[4:8])[0] for p in rtp})
    print("video:", len(rtp), "RTP packets, failed tags", bad, "| NAL/packet types", dict(sorted(types.items())), "(48 = aggregation of VPS/SPS/PPS, 49 = fragment)",
          "| first after", round(video[0][0], 2) if video else None, "s | frames (distinct times)", len(tss))
    arpt = [p for p in audio if not 192 <= p[1] <= 223]
    steps = {}
    prev = None
    for p in arpt:
        ts = struct.unpack(">I", p[4:8])[0]
        if prev is not None:
            steps[ts - prev] = steps.get(ts - prev, 0) + 1
        prev = ts
    abad = sum(1 for p in arpt if acheck.rtp(p) is None)
    print("sound:", len(arpt), "RTP packets, payload types", sorted({p[1] & 0x7F for p in arpt}), "| failed tags", abad, "| timestamp steps", dict(sorted(steps.items())[:4]))
    import re
    m = re.findall(r"Stream #0:0: Video: [^\n]+", out)
    frames = re.findall(r"frame=\s*(\d+)", out)
    print("ffmpeg (its own SRTP):", m[0].strip() if m else "no stream found", "| frames decoded:", frames[-1] if frames else 0,
          "| complaints:", len([l for l in out.splitlines() if "error" in l.lower() or "corrupt" in l.lower()]))


async def controller():
    azc = AsyncZeroconf()
    # aiohomekit expects a browser for _hap._tcp to exist on the zeroconf instance.
    browser = AsyncServiceBrowser(azc.zeroconf, ["_hap._tcp.local.", "_hap._udp.local."], handlers=[lambda **kw: None])
    c = Controller(async_zeroconf_instance=azc)
    await c.async_start()
    return azc, browser, c


async def find(c, name, tries=40, device_id=None):
    """By device ID when we know it (a name can get a " (2)" after a restart), else by name."""
    seen = []
    for _ in range(tries):
        seen = []
        async for d in c.async_discover():
            seen.append(d.description.name)
            if (device_id and d.description.id.lower() == device_id.lower()) or (not device_id and d.description.name == name):
                if d.description.name != name:
                    print(f"note: advertised as {d.description.name!r}", file=sys.stderr)
                return d
        await asyncio.sleep(0.5)
    raise SystemExit(f"no accessory named {name!r} found; saw {seen}")


async def load(c, name):
    with open(f"{STATE}/{name}.json") as f:
        data = json.load(f)
    p = c.load_pairing(name, data)
    await find(c, name, device_id=data.get("AccessoryPairingID"))
    return p


def parse_ids(args):
    return [(int(a.split(".")[0]), int(a.split(".")[1])) for a in args]


async def main():
    cmd, name, rest = sys.argv[1], sys.argv[2], sys.argv[3:]
    os.makedirs(STATE, exist_ok=True)
    azc, browser, c = await controller()
    try:
        if cmd == "pair":
            d = await find(c, name)
            print("found", d.description.name, d.description.address, d.description.port, "sf", d.description.status_flags, "c#", d.description.config_num, file=sys.stderr)
            finish = await d.async_start_pairing(name)
            p = await finish(rest[0])
            with open(f"{STATE}/{name}.json", "w") as f:
                json.dump(p.pairing_data, f)
            print("paired")
            return
        p = await load(c, name)
        if cmd == "dump":
            print(json.dumps(await p.list_accessories_and_characteristics(), indent=1, sort_keys=True))
        elif cmd == "get":
            r = await p.get_characteristics(parse_ids(rest))
            print(json.dumps({f"{k[0]}.{k[1]}": v for k, v in r.items()}, indent=1))
        elif cmd == "put":
            items = []
            for a in rest:
                k, v = a.split("=", 1)
                aid, iid = k.split(".")
                try:
                    v = json.loads(v)
                except ValueError:
                    pass
                items.append((int(aid), int(iid), v))
            print(await p.put_characteristics(items))
        elif cmd == "stream":
            svc, w, h, kbps, secs = (int(x) for x in rest[:5])
            await stream(p, svc, w, h, kbps, secs, rest[5] if len(rest) > 5 else my_address())
        elif cmd == "hksv3":
            d = await find(c, name, device_id=p.pairing_data.get("AccessoryPairingID"))
            await hksv3_check(p, int(rest[0]), d.description.address, rest[1] if len(rest) > 1 else my_address())
        elif cmd == "stream3":
            await stream3(p, int(rest[0]), int(rest[1]), rest[2] if len(rest) > 2 else my_address())
        elif cmd == "record":
            d = await find(c, name, device_id=p.pairing_data.get("AccessoryPairingID"))
            await record(p, int(rest[0]), d.description.address)
        elif cmd == "events":
            ids = parse_ids(rest[1:])
            p.dispatcher_connect(lambda data: print("event:", {f"{k[0]}.{k[1]}": v.get("value") for k, v in data.items()}, flush=True))
            await p.subscribe(ids)
            print("subscribed to", rest[1:], flush=True)
            await asyncio.sleep(int(rest[0]))
        elif cmd == "pairings":
            print(json.dumps(await p.list_pairings(), indent=1))
        elif cmd == "unpair":
            await p.remove_pairing(p.pairing_data["iOSPairingId"])
            os.remove(f"{STATE}/{name}.json")
            print("unpaired")
        else:
            raise SystemExit(__doc__)
        await p.close()
    finally:
        await c.async_stop()
        await azc.async_close()


asyncio.run(main())
