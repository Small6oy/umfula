# A stand-in for umfula's media socket (src/media.rs) for testing the Matter connector on its own: OPEN <stream> ->
# INFO; PLAY/STOP start and stop frames (the captured frames on a loop, at the given fps); SNAP -> NOPICTURE.
#
#   python3 fake_media.py <socket path> <frames.bin> <width> <height> [fps]
import os, socket, struct, sys, threading, time

path, frames_path, width, height = sys.argv[1], sys.argv[2], int(sys.argv[3]), int(sys.argv[4])
fps = int(sys.argv[5]) if len(sys.argv) > 5 else 20
b = open(frames_path, "rb").read()
frames, i = [], 0
while i + 4 <= len(b):
    n = struct.unpack(">I", b[i:i + 4])[0]
    au = b[i + 4:i + 4 + n]
    key = any(au[k:k + 3] == b"\x00\x00\x01" and au[k + 3] & 0x1F == 5 for k in range(min(len(au) - 3, 400)))
    frames.append((au, key))
    i += 4 + n


def send(c, kind, flags, ts, body):
    c.sendall(struct.pack(">BBHIq", kind, flags, 0, len(body), ts) + body)


def serve(c):
    f = c.makefile("rb")
    first = f.readline().decode().strip()
    if first.startswith("MOTION "):
        # umfula: the stream's motion. Here: on for 3 s every 15 s, starting 5 s after the request.
        send(c, 7, 0, 0, b"off")
        t0 = time.monotonic()
        state = b"off"
        try:
            while True:
                phase = (time.monotonic() - t0 - 5) % 15
                want = b"on" if time.monotonic() - t0 >= 5 and phase < 3 else b"off"
                if want != state:
                    send(c, 7, 0, 0, want)
                    print(f"{first}: motion {want.decode()}", flush=True)
                    state = want
                time.sleep(0.2)
        except OSError:
            return
    if not first.startswith("OPEN "):
        send(c, 3, 0, 0, b"expected OPEN")
        return
    opus = first.endswith(" opus")
    if opus:
        # The camera's sound as Opus: 20 ms packets of silence (TOC 0xf8 = CELT fullband 20 ms mono).
        send(c, 1, 0, 0, b"codec=opus rate=48000 channels=1\n")
    else:
        send(c, 1, 0, 0, f"codec=h264 width={width} height={height}\n".encode())
    playing = threading.Event()
    stop = threading.Event()

    def pump():
        n = 0
        while not stop.is_set():
            if not playing.wait(0.2):
                continue
            au, key = (b"\xf8\xff\xfe", False) if opus else frames[n % len(frames)]
            try:
                send(c, 2, 1 if key else 0, time.monotonic_ns() // 1000, au)
            except OSError:
                return
            n += 1
            if opus and n % 250 == 0:
                print(f"{first}: {n} Opus packets sent", flush=True)
            time.sleep(0.02 if opus else 1 / fps)

    t = threading.Thread(target=pump, daemon=True)
    t.start()
    for line in f:
        cmd = line.decode().strip()
        if cmd == "PLAY":
            print(f"{first}: PLAY", flush=True)
            playing.set()
        elif cmd == "STOP":
            print(f"{first}: STOP", flush=True)
            playing.clear()
        elif cmd.startswith("SNAP"):
            send(c, 5, 0, 0, b"no snapshots in the fake server")
    stop.set()
    c.close()


if os.path.exists(path):
    os.unlink(path)
srv = socket.socket(socket.AF_UNIX)
srv.bind(path)
srv.listen(8)
print(f"fake umfula media socket on {path}, {len(frames)} frames, {sum(k for _, k in frames)} key", flush=True)
while True:
    c, _ = srv.accept()
    threading.Thread(target=serve, args=(c,), daemon=True).start()
