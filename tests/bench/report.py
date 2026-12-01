import sys, json, glob
name, n, u0, u1, g0, g1, t0, t1, um, gm, ua, ga = sys.argv[1:]
wall = float(t1) - float(t0)
def agg(p):
    r = []
    for f in sorted(glob.glob(f"out/{p}-{name}-*.json")):
        try: r.append(json.load(open(f)))
        except Exception: r.append({"err": open(f).read().strip()[:80]})
    ok = [x for x in r if "video" in x]
    if not ok: return f"clients ok 0/{len(r)} {r[:1]}"
    fr = sum(x["video"]["frames"] for x in ok) // len(ok)
    mb = sum(x["video"]["bytes"] for x in ok) * 8 / len(ok) / ok[0]["secs"] / 1e6
    lost = sum(x["video"]["lost"] + x["audio"]["lost"] for x in ok)
    fv = [x["first_video_s"] or 99 for x in ok]
    return f"ok {len(ok)}/{len(r)}  frames/client {fr}  Mbit/s/client {mb:.2f}  lost {lost}  first video {min(fv):.2f}-{max(fv):.2f} s"
print(f"## {name} ({n} clients, {wall:.0f} s)")
print(f"umfula  cpu {(int(u1)-int(u0))/wall/1e4:6.2f}%  mem {um} MiB (anon {ua})  " + (agg("u") if int(n) else ""))
print(f"go2rtc  cpu {(int(g1)-int(g0))/wall/1e4:6.2f}%  mem {gm} MiB (anon {ga})  " + (agg("g") if int(n) else ""))
