#!/usr/bin/env python3
"""Checks umfula-conv's video conversion on the GPU it runs on, with no camera and no umfula.

It makes its own test clips (ffmpeg), feeds them to umfula-conv the way umfula does, and for every case checks that
the output decodes without errors, has every frame, the size asked for, and a PSNR against the source of at least
35 dB. A bitrate change in the middle of the stream is one of the cases (it must only keep decoding, with no
picture collapse). Exit status 0 = all passed.

Needs ffmpeg and ffprobe (with libx264 and libx265) on the machine that runs this. The umfula-conv command is
whatever follows `--`; it must read stdin and write stdout. For example:

    # the binary, built with `cd connectors/conv && cargo build --release --locked`
    tests/tools/conv_check.py -- connectors/conv/target/release/umfula-conv

    # the image (the GPU passed through; --group-add keep-groups for rootless podman, or --group-add <render gid>)
    tests/tools/conv_check.py -- podman run --rm -i --device /dev/dri/renderD128 --group-add keep-groups \\
        --entrypoint /usr/local/libexec/umfula/bin/umfula-conv ghcr.io/<owner>/umfula:edge

The GPU node is /dev/dri/renderD128 (what umfula uses unless UMFULA_VAAPI_DEVICE says otherwise); with several
GPUs, map the one to test to that path.
"""
import argparse
import json
import os
import re
import struct
import subprocess
import sys
import tempfile
import threading

MIN_PSNR = 35.0       # a good conversion at 2 Mbit/s is about 40 dB; a quantiser mismatch gave 19 dB
MIN_PSNR_CHANGE = 25  # the bitrate-change case drops to a quarter of the rate: only a collapse should fail
SECONDS = 3
FPS = 30


def run(cmd, **kw):
    return subprocess.run(cmd, check=True, capture_output=True, **kw)


def make_clip(path, codec, seconds=SECONDS):
    """An Annex B elementary stream of the ffmpeg test picture, 1280x720, a key frame every second."""
    enc = ["-c:v", "libx264", "-profile:v", "high"] if codec == "h264" else ["-c:v", "libx265", "-x265-params", "log-level=none"]
    run(["ffmpeg", "-v", "error", "-y", "-f", "lavfi", "-i", f"testsrc2=size=1280x720:rate={FPS}", "-t", str(seconds),
         *enc, "-g", str(FPS), "-bf", "0", "-pix_fmt", "yuv420p", "-f", codec if codec == "h264" else "hevc", path])


def access_units(path):
    """(bytes, is_key) per frame of an Annex B stream, split where ffprobe says the packets are."""
    data = open(path, "rb").read()
    out = run(["ffprobe", "-v", "error", "-show_entries", "packet=pos,size,flags", "-of", "csv=p=0", path]).stdout.decode()
    units = []
    for line in out.split():
        size, pos, flags = line.split(",")[:3]
        units.append((data[int(pos):int(pos) + int(size)], "K" in flags))
    return units


def convert(cmd, clip, in_codec, out_codec, out_path, kbps=2000, max_height=None, change_to=None):
    """Runs umfula-conv on `clip`; writes the Annex B output to out_path. Returns (exit status, its notes)."""
    side = {"codec": out_codec, "bitrate_kbps": kbps}
    if max_height:
        side["max_height"] = max_height
    header = {"device": "/dev/dri/renderD128", "tracks": [{"id": 0, "kind": "video", "in": {"codec": in_codec}, "out": side}]}
    p = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
    out, notes = bytearray(), []

    def reader():
        f = p.stdout
        while True:
            t = f.read(1)
            if not t:
                return
            if t[0] == 1:  # packet: [id][flags][u64 pts][u32 len][data]
                h = f.read(14)
                out.extend(f.read(struct.unpack("<I", h[10:14])[0]))
            elif t[0] == 2:  # config: [id][u32 len][data]
                f.read(struct.unpack("<I", f.read(5)[1:5])[0])
            else:  # note: [u32 len][text]
                notes.append(f.read(struct.unpack("<I", f.read(4))[0]).decode(errors="replace"))

    th = threading.Thread(target=reader)
    th.start()
    try:
        p.stdin.write((json.dumps(header) + "\n").encode())
        pts = 0
        units = access_units(clip)
        for i, (au, key) in enumerate(units):
            if change_to and i == len(units) // 2:
                # a control frame: flags bit 1, the data is the video track's new bitrate in kbit/s
                p.stdin.write(struct.pack("<BBQI", 0, 2, pts, 4) + struct.pack("<I", change_to))
            p.stdin.write(struct.pack("<BBQI", 0, 1 if key else 0, pts, len(au)) + au)
            pts += 90000 // FPS
        p.stdin.close()
    except BrokenPipeError:
        pass
    th.join()
    status = p.wait()
    open(out_path, "wb").write(out)
    return status, notes


def probe(path):
    r = run(["ffprobe", "-v", "error", "-count_frames", "-select_streams", "v", "-show_entries",
             "stream=codec_name,width,height,nb_read_frames", "-of", "json", path]).stdout
    s = json.loads(r).get("streams") or [{}]
    return s[0]


def psnr(out_path, ref_path, width, height):
    """(average, minimum) PSNR of the output against the source scaled to the output's size."""
    r = subprocess.run(["ffmpeg", "-v", "info", "-i", out_path, "-i", ref_path, "-lavfi",
                        f"[1:v]scale={width}:{height}:flags=bicubic[r];[0:v][r]psnr", "-f", "null", "-"],
                       capture_output=True)
    m = re.search(r"PSNR y:\S+ u:\S+ v:\S+ average:(\S+) min:(\S+)", r.stderr.decode())
    if not m:
        return 0.0, 0.0
    f = lambda x: 999.0 if x == "inf" else float(x)
    return f(m.group(1)), f(m.group(2))


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--keep", metavar="DIR", help="keep the clips and outputs in DIR (default: a temporary folder)")
    ap.add_argument("cmd", nargs=argparse.REMAINDER, help="-- and the umfula-conv command")
    args = ap.parse_args()
    cmd = args.cmd[1:] if args.cmd[:1] == ["--"] else args.cmd
    if not cmd:
        ap.error("give the umfula-conv command after --")

    tmp = None
    if args.keep:
        os.makedirs(args.keep, exist_ok=True)
        work = args.keep
    else:
        tmp = tempfile.TemporaryDirectory()
        work = tmp.name
    clips = {}
    for codec in ("h264", "h265"):
        clips[codec] = os.path.join(work, f"in.{codec}")
        make_clip(clips[codec], codec)
    frames_in = int(probe(clips["h264"])["nb_read_frames"])

    # (name, input, output, max_height, bitrate change, minimum PSNR)
    cases = [(f"{i}->{o}", i, o, None, None, MIN_PSNR) for i in ("h264", "h265") for o in ("h264", "h265")]
    cases += [(f"h264->{o} 360p", "h264", o, 360, None, MIN_PSNR) for o in ("h264", "h265")]
    cases += [(f"h264->{o} bitrate change", "h264", o, None, 500, MIN_PSNR_CHANGE) for o in ("h264", "h265")]

    failed = 0
    for name, i, o, h, change, floor in cases:
        out_path = os.path.join(work, f"out.{name.replace(' ', '_').replace('->', '-')}.{o}")
        status, notes = convert(cmd, clips[i], i, o, out_path, kbps=4000 if change else 2000, max_height=h, change_to=change)
        problems = []
        avg = 0.0
        if status != 0:
            problems.append(f"umfula-conv exited {status}: {' | '.join(notes)[:200]}")
        info = probe(out_path) if os.path.getsize(out_path) else {}
        if not info:
            problems.append("no video came out")
        else:
            if int(info.get("nb_read_frames") or 0) != frames_in:
                problems.append(f"{info.get('nb_read_frames')} frames, expected {frames_in}")
            want_h = h or 720
            if int(info.get("height") or 0) != want_h:
                problems.append(f"height {info.get('height')}, expected {want_h}")
            dec = subprocess.run(["ffmpeg", "-v", "error", "-i", out_path, "-f", "null", "-"], capture_output=True)
            if dec.stderr.strip():
                problems.append("decode errors: " + dec.stderr.decode().strip().splitlines()[0][:150])
            avg, low = psnr(out_path, clips["h264"], int(info["width"]), int(info["height"]))
            if avg < floor:
                problems.append(f"PSNR {avg:.1f} dB (min {low:.1f}), needs {floor:.0f}")
        detail = "" if problems else f"  ({info.get('width')}x{info.get('height')}, {info.get('nb_read_frames')} frames, PSNR {avg:.1f} dB)"
        print(f"{'FAIL' if problems else 'ok  '} {name}{detail}")
        for pr in problems:
            print(f"       - {pr}")
        failed += bool(problems)

    print(f"\n{len(cases) - failed} of {len(cases)} passed")
    if tmp:
        tmp.cleanup()
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
