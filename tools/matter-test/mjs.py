#!/usr/bin/env python3
"""A small client for a matter.js Matter Server (WebSocket API), for tests.

  mjs.py <ws url> commission <setup code>      commission a device on the network (manual or QR code)
  mjs.py <ws url> nodes                        list nodes: id, available, device types per endpoint
  mjs.py <ws url> read <node> <path>..         read attributes, path = endpoint/cluster/attribute (decimal, * allowed)
  mjs.py <ws url> invoke <node> <ep> <cluster> <command> <json payload>
  mjs.py <ws url> remove <node>
"""
import asyncio, json, sys
import websockets


async def call(ws, command, **args):
    mid = str(id(args))
    await ws.send(json.dumps({"message_id": mid, "command": command, "args": args}))
    while True:
        m = json.loads(await asyncio.wait_for(ws.recv(), 180))
        if m.get("message_id") == mid:
            if "error_code" in m:
                raise SystemExit(f"{command}: error {m.get('error_code')}: {m.get('details')}")
            return m.get("result")


async def main():
    url, cmd, rest = sys.argv[1], sys.argv[2], sys.argv[3:]
    async with websockets.connect(url, max_size=None) as ws:
        info = json.loads(await ws.recv())
        if cmd == "commission":
            r = await call(ws, "commission_with_code", code=rest[0], network_only=True)
            print(json.dumps({"node_id": r.get("node_id"), "available": r.get("available")}, indent=1))
        elif cmd == "nodes":
            for n in await call(ws, "get_nodes"):
                attrs = n.get("attributes", {})
                eps = {}
                for k, v in attrs.items():
                    ep, cl, at = k.split("/")
                    if cl == "29" and at == "0":
                        eps[ep] = [d.get("0", d) if isinstance(d, dict) else d for d in v]
                print(n["node_id"], "available" if n.get("available") else "unavailable", "endpoints/device types:", eps, "vendor/product:", attrs.get("0/40/2"), attrs.get("0/40/4"), attrs.get("0/40/3"))
        elif cmd == "read":
            print(json.dumps(await call(ws, "read_attribute", node_id=int(rest[0]), attribute_path=rest[1:] if len(rest) > 2 else rest[1]), indent=1)[:4000])
        elif cmd == "invoke":
            node, ep, cluster, command = int(rest[0]), int(rest[1]), int(rest[2]), rest[3]
            payload = json.loads(rest[4]) if len(rest) > 4 else {}
            r = await call(ws, "device_command", node_id=node, endpoint_id=ep, cluster_id=cluster, command_name=command, payload=payload)
            print(json.dumps(r, indent=1)[:4000])
        elif cmd == "remove":
            print(await call(ws, "remove_node", node_id=int(rest[0])))


asyncio.run(main())
