# Matter test tools

For testing umfula's Matter output (`connectors/matter-rs`) the way Home Assistant uses it, against a Matter Server
of its own: a separate fabric, so a test never touches the controller the household uses.

```sh
# A test Matter Server (matter.js, the one Home Assistant uses) on WebSocket port 5590, with its own storage
docker run -d --name matterjs-test --network host -v $PWD/mjs-data:/data -e STORAGE_PATH=/data \
  ghcr.io/matter-js/matterjs-server:stable --port 5590 --primary-interface eno1 --disable-dashboard --disable-ota

python mjs.py ws://127.0.0.1:5590/ws commission 34970112332   # the manual code from umfula's page, no dashes
python mjs.py ws://127.0.0.1:5590/ws nodes
python snap.py ws://127.0.0.1:5590/ws <node> 1 [interview]     # camera_get_capabilities + camera_snapshot x3, JPEGs to /out
node matterlive.js <path to Chrome> ws://<host>:5590/ws <node> 1 <seconds> [1 = with sound, 2 = sound + talk (a silent microphone, talkback: true)]
```

- `mjs.py` and `snap.py` need `pip install websockets`.
- `matterlive.js` needs `playwright-core` and a Chrome. It makes the browser's WebRTC offer, calls `camera_start_stream`
  as Home Assistant's frontend does, applies the camera's answer and ICE candidates from the `webrtc_callback` events,
  and prints the browser's statistics: frames decoded, size, packets lost, sound packets.
