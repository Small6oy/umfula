#!/usr/bin/env python3
"""camera_snapshot through a matter.js Matter Server. usage: snap.py <ws url> <node> <endpoint> [interview]"""
import asyncio, base64, json, sys, time
import websockets

async def main():
    url, node, ep = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
    async with websockets.connect(url, max_size=None) as ws:
        await ws.recv()
        async def call(command, **args):
            mid = f"{command}-{time.time()}"
            await ws.send(json.dumps({"message_id": mid, "command": command, "args": args}))
            while True:
                m = json.loads(await asyncio.wait_for(ws.recv(), 120))
                if m.get("message_id") == mid:
                    return m
        if len(sys.argv) > 4:
            r = await call("interview_node", node_id=node)
            print("interview:", json.dumps(r)[:200])
        caps = await call("camera_get_capabilities", node_id=node, endpoint_id=ep)
        print("snapshot capabilities:", json.dumps((caps.get("result") or {}).get("snapshot"))[:300])
        for i in range(3):
            t0 = time.time()
            r = await call("camera_snapshot", node_id=node, endpoint_id=ep)
            res = r.get("result") or {}
            data = res.get("data") or res.get("image") or ""
            raw = base64.b64decode(data) if isinstance(data, str) and data else b""
            print(f"snapshot {i}: {time.time() - t0:.2f} s, keys {list(res)[:6]}, {len(raw)} bytes, jpeg {raw[:2] == bytes([0xff, 0xd8])}, error {r.get('details', '')[:200]}")
            if raw:
                open(f"/out/snap{i}.jpg", "wb").write(raw)

asyncio.run(main())
