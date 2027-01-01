<p align="center"><img src="assets/logo.svg" width="120" alt="umfula logo"></p>

# umfula

A small RTSP restreamer written in Rust. It connects to each camera once and serves that stream to any number of RTSP clients, so an NVR, a home hub and a viewer don't each open their own connection to the camera.

*umfula* is isiNdebele for "river": one source, many channels.

**Website: [small6oy.github.io/umfula](https://small6oy.github.io/umfula/)**: what it does and how it works, at a glance.

> **Status: early (0.12).** It relays H.264, H.265 and common audio over RTSP, and on to WebRTC, HLS, ONVIF, HomeKit and Matter clients; it takes JPEG snapshots of any stream, finds Thingino cameras on the network, and shows a live map of cameras and clients. It converts video and sound only for a client that asks for something the camera does not send, and only while that client watches. It does no recording. See [Limits](#limits) and [Roadmap](#roadmap).

## What it does

- **Pulls RTSP** from cameras with [retina](https://github.com/scottlamb/retina), including basic and digest authentication.
- **Serves RTSP** to clients over TCP (interleaved).
- **Connects on demand**: a camera is only contacted while a client is watching, and released a few seconds after the last one leaves. This can be turned off per stream.
- **Protects the source from slow clients**: every client has its own bounded queue. A client that falls behind loses frames and resumes at the next key frame. A client that stops reading is dropped after `write_timeout_secs`.
- **Survives camera drops**: the source is reconnected with backoff, and connected clients stay connected. Timestamps continue across the gap.
- **Finds Thingino cameras** on the local network and lets you adopt them from the status page.
- **Shows its state** on a live map (cameras → umfula → clients) with per-stream and per-client rates, and a JSON API.

Supported codecs, all passed through without re-encoding:

| Kind | Codecs |
|---|---|
| Video | H.264, H.265 |
| Audio | AAC, Opus, G.711 (PCMA/PCMU), G.722, G.726, L16 |

## Run with Docker

Step-by-step setup (Docker, a plain binary with systemd, macOS, Windows, ports, back-up, troubleshooting): **[docs/setup.md](docs/setup.md)**.

No Docker? Every [release](https://github.com/Small6oy/umfula/releases) also has ready-to-run archives for Linux (x86-64, ARM64), macOS (Apple silicon, Intel) and Windows: see [Download](docs/setup.md#download).

```sh
git clone https://github.com/Small6oy/umfula && cd umfula
cp umfula.example.toml umfula.toml      # then edit: add your cameras
docker compose up -d --build
```

Then play `rtsp://<host>:8554/<stream name>` and open `http://<host>:8555/` for the status page.

To use other host ports, set `UMFULA_RTSP_PORT` and `UMFULA_HTTP_PORT` before `docker compose up`, and set `public_port` under `[rtsp]` so the status page shows the right play URLs.

For camera discovery, run with host networking instead (Linux):

```sh
docker compose -f compose.host.yml up -d --build
```

Adopted cameras are kept in the `umfula-data` volume.

## Run from source

Needs Rust 1.88 or newer.

```sh
cargo run --release -- --config umfula.toml
```

Without `--config`, umfula reads `$UMFULA_CONFIG`, then `./umfula.toml`, then `/config/umfula.toml`. Set `UMFULA_LOG=debug` for more logging.

## Configuration

```toml
[rtsp]
listen = "0.0.0.0:8554"

[http]
listen = "0.0.0.0:8555"      # "" turns the status page off

[streams.front-door]
source = "rtsp://user:password@192.0.2.10:554/ch0"

[streams.driveway]
source = "rtsp://192.0.2.11:554/stream1"
on_demand = false            # keep this one connected all the time
```

Per-stream settings:

| Setting | Default | Meaning |
|---|---|---|
| `source` | required | The camera's RTSP URL. Credentials in the URL are used for authentication and never logged or shown. |
| `on_demand` | `true` | Connect only while a client is watching. |
| `idle_secs` | `15` | How long an on-demand source stays connected after the last client left. |
| `transport` | `"tcp"` | `"tcp"` or `"udp"` towards the camera. |
| `stall_secs` | `10` | Reconnect when the camera sends nothing for this long. |
| `queue_frames` | `256` | Frames buffered per client before a slow client starts losing frames. |
| `key_frame_cache` | `true` | Keep the video since the camera's last key frame and send it first to a new client, so the picture starts at once. See below. |
| `key_frame_cache_max_secs` | `4` | The oldest cached key frame a new client starts from. Past this it waits for the next key frame. `0` = no limit. |
| `request_key_frames` | `true` | When a new client would have to wait for the next key frame, ask the camera for one (see below). |

Stream names may use letters, digits, `-`, `_` and `.`.

**Key-frame cache.** Video can only start at a key frame, and cameras send one every one to several seconds. With the cache on, a client that joins a stream that is already running gets the frames since the last key frame straight away, then live video. The cost is memory for those frames (one key-frame interval per connected source, at most 8 MB) and a start that is behind live by up to one key-frame interval in players that do not catch up. To keep that delay small, a client is only given the cache while its key frame is at most `key_frame_cache_max_secs` old (4 s by default); later in a long key-frame interval it waits for the next key frame instead, so a live view starts at most 4 s behind. HLS always takes the whole cache: it becomes the first segment. Turn the cache off for a stream where the lowest delay matters more than a fast start. It does not help the first client of an on-demand stream, which still waits for the camera to connect.

**Asking the camera for a key frame.** When a new client cannot start from the cache (its key frame is too old, or the cache is off), umfula asks the camera for a key frame: it opens a short session of its own (DESCRIBE, SETUP of the video, PLAY, TEARDOWN). Thingino cameras answer every PLAY with a key frame on all their streams, so the video umfula already receives gets one within a fraction of a second. This happens at most once every 10 s per stream, only once the source has been live for 3 s, and stops for good (until a restart) after three asks in a row bring no key frame, which is what a camera or restreamer that does not do this looks like. `/api/streams` shows `key_frames` and `key_asks` per stream. Set `request_key_frames = false` to turn it off for a stream.

**WebRTC picture loss.** A browser that loses video packets first asks for them again (NACK; umfula resends from a buffer of the last 1024 packets, at most 3 s old). If the picture still breaks, it asks for a key frame (PLI or FIR). umfula then sends the frames since the last key frame again from the cache, at most once a second (counted as the viewer's `key_requests`), and asks the camera for a key frame when the cache has none.

## Status page

`http://<host>:8555/` shows a map: cameras and other sources on the left, umfula in the middle, clients on the right. Lines carry moving dots while data flows and are thicker for higher rates.

Click anything for details in a floating panel:

- **A stream:** rate coming in and going out, frame rate, a two-minute chart, each client with its rate, bytes sent and dropped frames, and the play URL.
- **A client:** its address and program (the RTSP `User-Agent`), and each stream it plays.
- **A camera:** model, firmware and address, and the adopt form if it is not adopted yet.
- **umfula:** totals and every stream.

**List view** shows the same as plain tables, and is the default on a phone.

## Camera discovery and adopting

umfula finds cameras two ways, and shows a camera found both ways once (matched by address):

- **Thingino:** it browses the mDNS service `_thingino._tcp`, which [Thingino](https://thingino.com) cameras announce (the same one the firmware's "Cameras on LAN" page uses).
- **ONVIF:** it sends a WS-Discovery probe for ONVIF video devices to 239.255.255.250:3702 at start, after 3 s and 15 s, then once a minute, twice to the group and once straight to every ONVIF camera it already knows (over Wi-Fi a probe or its answer is often lost). A camera that has not answered for 5 minutes is dropped. umfula's own ONVIF output (hardware scope `umfula`) is skipped.

Found cameras appear on the map with a dashed outline. Cameras that already feed a stream are shown as adopted.

A Thingino camera can be adopted when it answers RTSP on port 554. Click it, enter its RTSP user name and password, pick the main (`/ch0`) and sub (`/ch1`) streams and their names, and choose **Check and adopt**.

For an ONVIF camera, enter its login and choose **Find streams**: umfula logs in to the camera's ONVIF service (WS-Security password digest; the camera's clock is read first, so a camera with the wrong time still works), lists its media profiles with codec and size, and asks the RTSP address of each. Pick the streams and names, then **Check and adopt** as above. umfula always connects to the address the camera was found at, using only the port and path ONVIF gives, and it does not keep the login unless a stream is adopted. Not supported yet: cameras whose ONVIF service is HTTPS only, or that accept only HTTP digest login for ONVIF. umfula first connects with that login; if the camera refuses any chosen stream, nothing is added. Adopted streams work like configured ones, are saved in `data_dir`, and can be removed from their details panel.

### A camera that already comes in another way

You may already have the same camera as a stream, through a restreamer (go2rtc, MediaMTX, an NVR) or an RTSP URL in the config file. Its address gives no hint that it is the same camera, so before adopting, umfula watches the camera and each of your existing streams side by side for about six seconds and compares the pictures. A restreamer passes the camera's encoded frames through unchanged, so shared frames mean the same camera.

When it finds a match, it tells you and asks what to do:

- **Keep both** (the default): the camera's stream is added under its own name, and the existing stream is shown under the camera on the map, marked with the route it takes (`via <host>`).
- **Replace:** the existing stream's name now pulls straight from the camera. Clients keep their URL. If the stream came from the config file, that source is set aside, and comes back when you remove the adopted one.

Nothing is switched without that choice, because a restream can be deliberate (for example to keep a camera with weak Wi-Fi to one connection).

A restreamer that re-encodes the video cannot be recognised this way. For those, open the stream's details and use **This is one of the cameras found on the network** to link it by hand.

Things to know:

- **Discovery costs nothing while nobody is looking.** It serves only the status page and API, so it runs while they are in use and stops a minute after the last request: no mDNS thread, no ONVIF probes, no checks of the cameras' RTSP port. The cameras found so far are kept, so the page shows them at once when it is opened again. A browser tab in the background does not count as looking: the page stops asking while it is hidden.
- mDNS only reaches the local network segment, and in Docker it needs host networking.
- An adopted stream stores the camera's IP address. Give cameras a fixed address, or un-adopt and adopt again after it changes.
- **Un-adopt** (on the camera's panel) removes every stream adopted from the camera in one go; a config-file stream it replaced comes back, with its clients. Clients added for a stream that would go have to be removed first: then nothing changes. A single stream is removed from its own panel.
- `data_dir/adopted.json` holds camera passwords in plain text, readable by the service user only.
- Streams in the config file cannot be changed from the page.

Turn discovery off with `[discovery] enabled = false`, or only the ONVIF part with `onvif = false`. Remove `data_dir` to turn adopting off.

## Clients

Every stream always has these links, shown under **Ways to watch** in its details panel. Nothing has to be added, any number of clients can use the same link, and a link costs nothing until someone connects:

| Link | Address |
|---|---|
| RTSP | `rtsp://host:8554/<stream>` |
| WebRTC page and WHEP URL | `http://host:8555/play/<stream>`, `/whep/<stream>` |
| HLS page and playlist (H.265) | `http://host:8555/hls/<stream>`, `/hls/<stream>/index.m3u8` |
| HLS page and playlist (H.264) | `http://host:8555/hls/<stream>@h264`, `/hls/<stream>@h264/index.m3u8` |
| Snapshot | `http://host:8555/snapshot/<stream>.jpg` |

Whatever connects shows on the map by itself, by address and program, for as long as it is connected. Open it to give it a name; the name is saved for that address and program.

**Add client** (top right, or from a stream's details panel) asks how the client will connect. For a link (RTSP, WebRTC, HLS) it only shows the link for the chosen stream. For HomeKit, ONVIF and Matter, umfula sets up a camera for the client: pick the stream and a name. Added clients are saved in `data_dir/clients.json`. A stream with added clients cannot be removed until they are.

| Output | State |
|---|---|
| RTSP | Available. Gives the play URL; served by the built-in RTSP server. |
| Apple HomeKit | Available. The stream becomes a camera in Apple Home: the page shows a setup code to enter in the Home app. Live view with sound, snapshots, a motion sensor and recordings (HomeKit Secure Video). Video passes through as the camera sends it when that is H.264 and is converted otherwise; sound is converted to Opus for live view, and recordings carry the camera's AAC sound when it is 16 kHz mono. Optionally a smaller stream of the same camera for phones and remote viewing. |
| WebRTC (browser) | Available. A live view page (`/play/<id>`) for any browser, and a WHEP endpoint (`/whep/<id>`, RFC 9725) for WHEP players. Video as the camera sends it (H.264 everywhere; H.265 where the browser can decode it); sound only when the camera sends G.711 or Opus. |
| HLS (browser, iPhone, TV) | Available. A player page (`/hls/<id>`) and a Low-Latency HLS playlist (`/hls/<id>/index.m3u8`) over plain HTTP, for Safari, Apple TV, VLC, hls.js or any HLS player, and for browsers that cannot get UDP through to umfula. H.265 unless the client (or the `@h264` link) asks for H.264; AAC sound. A camera that sends the other codec is converted. |
| ONVIF camera | Available. The stream becomes an ONVIF Profile S camera with its own port and login, found by ONVIF discovery: for NVRs that add cameras over ONVIF (UniFi Protect, Home Assistant, Synology, Blue Iris). Optionally a smaller stream as the second profile. |
| Matter | Available. The stream becomes a Matter 1.5 camera: the page shows a QR code and a manual pairing code. Live view over WebRTC with sound, and snapshots; video passes through as the camera sends it (H.264), sound is the camera's audio as Opus (umfula converts AAC while someone watches). Controllers: Home Assistant 2026.11+ (with the matter.js Matter Server), SmartThings; Apple, Google and Alexa have no Matter camera support yet. |

**An output costs nothing until a client uses it.** RTSP starts nothing extra. HomeKit runs inside umfula (`src/homekit`, Rust): each HomeKit client is one listening port and its pairing in `data_dir/clients/<id>/`, opened when the client is added and closed when it is removed; with no HomeKit client there is no open port and no mDNS responder. Video is read only while Home is watching, with one exception: while recording (HomeKit Secure Video) is switched on in Home, the client's main stream is kept open so a recording can start a few seconds before the motion.

Each Matter client runs its own `umfula-matter` (Rust, `connectors/matter-rs/`, rs-matter + str0m; about 10 MB), with its own Matter port from 5560 up and its state in `data_dir/clients/<id>/kvs.d`. Removing the client removes the camera from every controller. It uses the SDK's test vendor ID and certificates: the controller has to accept development devices (the Matter Server's `--enable-test-net-dcl`).

WebRTC, HLS and ONVIF run inside umfula, under the same rule. A WebRTC client is only a page until someone opens it; each viewer then gets one task and one UDP socket, and the stream is subscribed only once the browser has connected. Both end when the page closes. An HLS client starts one muxer on the first request, shared by everyone watching it, and stops it 30 s after the last request. An ONVIF client opens its own HTTP port while it exists; ONVIF discovery answers (UDP 3702) only while at least one ONVIF client exists.

WebRTC details:

- umfula is an ICE-lite peer with a single host candidate: the local address the viewer's traffic arrives on. The browser must reach that address over UDP, so it works on the LAN or over a VPN, not from the internet (no STUN or TURN).
- With host networking that address is found by itself. In a bridged container, set `UMFULA_WEBRTC_IP` to the host's LAN address (and publish the UDP ports, which are random: host networking is the easy way).
- The page works over plain HTTP: browsers allow WebRTC playback without HTTPS. A viewer starts from the key-frame cache, so the picture comes at once.
- AAC and L16 sound is left out (browsers cannot play it over WebRTC); that needs re-encoding, which is not built yet.
- At most 8 viewers per WebRTC client.

HLS details:

- Segments are fragmented MP4 that start at the camera's key frames, so a segment is one group of pictures and the target duration follows the camera's key-frame interval (a camera that sends a key frame every 2 s gives 2 s segments; past 12 s a segment is cut without one). Each segment is split into parts of about half a second (LL-HLS, with blocking playlist reloads and preload hints).
- Players that support LL-HLS (hls.js, which the page uses, and Safari) stay one to three seconds behind live; others play whole segments and run further behind. The first playlist needs one whole segment: the first segment closes as soon as the key-frame cache has been muxed and it holds a second (the next one then starts without a key frame, once), so a new viewer gets the playlist in about a second on a running stream instead of waiting for the camera's next key frame.
- Video is H.265 (`hvc1`, the parameter sets in the init segment) by default and H.264 (`avc1`) on request: `/hls/<stream>@h264`, or an added HLS client's format. umfula converts when the camera sends the other one (on the GPU, only while someone watches). All Thingino cameras send H.264 today, so the default H.265 is a conversion; use `@h264` to pass the camera's video through. The page switches to `@h264` by itself in a browser that cannot play H.265 (Firefox; Chrome without hardware decoding). Sound is AAC (converted when the camera sends something else).
- The page shows a snapshot while the video loads, offers sound on/off, and jumps back to live when it falls behind.

Snapshots:

- `GET /snapshot/<stream>.jpg` returns a JPEG of the stream now; `?width=640` scales it down (the height follows), `?quality=1..100` (default 70). Any stream, no client needed. The stream's panel on the page has a **Take a snapshot** button.
- umfula does not decode video itself: each snapshot runs `umfula-snap` once (`connectors/snap/`, Rust, with pure-Rust H.264 and H.265 decoders). It decodes the frames since the last key frame from the key-frame cache and returns the newest picture, so it is current even with long key-frame intervals. About 0.1 to 0.3 s for a 640-wide picture, 0.4 s for a full 1440p one. A picture is reused for 2 s, and requests at the same time share one decode, so nothing runs between requests.
- ONVIF clients hand these out through GetSnapshotUri.

ONVIF details:

- Each ONVIF client gets its own port, starting at 8600 and kept across restarts, because NVRs only ask for a camera's address and port. The services are at the standard paths (`/onvif/device_service`, `/onvif/media_service`).
- The login (user `umfula`, a random password) is shown on the client's panel and checked with WS-UsernameToken. It is saved in `data_dir/clients/<id>/onvif.json` and deleted with the client.
- GetStreamUri gives umfula's RTSP play URL, so the NVR then plays RTSP like any other client (and shows on the map as one).
- Supported: device information, capabilities, services, scopes, network interfaces (a made-up but stable MAC, which some NVRs use as the camera's id), profiles, stream URIs, snapshot URIs (umfula's `/snapshot/<stream>.jpg` on its HTTP port). Not supported: PTZ, imaging, events, Media2.
- Every device has the scope `onvif://www.onvif.org/hardware/umfula`, so umfula's own ONVIF camera discovery skips it.

HomeKit details:

- Each HomeKit client keeps its pairing in `data_dir/clients/<id>/`. Removing the client deletes it; add it again and pair again.
- umfula advertises the camera on the network itself (mDNS), so HomeKit needs host networking in Docker, like camera discovery.
- HomeKit is part of umfula itself (`src/homekit`, Rust); nothing extra is needed in the image. Live sound needs the conversion helper (`umfula-conv`, in the image by default).
- **Recording** (HomeKit Secure Video) is switched on in the Home app. While it is on, umfula keeps the client's main stream open and holds its last seconds in memory, so a recording can start before the motion that caused it.
- **Privacy mode** (optional, per HomeKit client): give the client a camera privacy topic in **Edit** (`privacy_topic` in `clients.json`), the base of a Thingino camera's Home Assistant privacy topics, e.g. `cameras/ing-wyze-campan3-bd8d/privacy`, on the `[motion] mqtt` broker. Switching the camera off in the Home app (Camera Active) publishes `ON` to `<base>/set`, the camera covers its stream and parks its lens; switching it on publishes `OFF`. The other way, privacy switched on or off anywhere else (the camera's web UI, Home Assistant) arrives as `<base>/state` and switches the camera off or on in Home, with the same effects as doing it in Home (live views and recordings end). The camera is the truth: its retained state wins when umfula starts or reconnects, and if the camera does not confirm a command within 20 s, Home goes back to what the camera last said.
- **Talk** (two-way audio): the talk button of the Home app (or a Matter controller) sends your voice to the camera's speaker. Talk goes to the source's own ONVIF backchannel (`Require: www.onvif.org/ver20/backchannel`), which must offer Opus or G.711; the camera sees one short extra RTSP session while someone talks. RTSP clients of umfula that ask for the backchannel get the camera's own track, and their packets are forwarded as they are.
- **Motion** (the motion sensor, Person/Vehicle/Animal sensors and HKSV recording) comes from what already detects objects, not from umfula looking at the pictures. Set `[motion]` in the config: `mqtt` (`mqtt://user:password@host:1883`, login optional; a bare `host:1883` still works, TLS is not supported) for cameras that publish their detections (Thingino cameras with camdet-pub, `thingino/<camera>/detections`). Each stream's **Motion** section picks the source: automatic (the camera's detections under the stream's name), the camera, or off, with another camera name if it differs from the stream's. Only moving objects count: a parked car is not motion. Nothing connects until a HomeKit client asks, and the connections close a minute after the last one stops. While umfula listens to a camera it keeps `thingino/<camera>/consumer/umfula` = `online` (retained, `offline` as its MQTT will), so the camera publishes only while someone uses it.
- **Motion from other cameras and recorders:** anything that publishes on/off to MQTT works, such as Frigate, Scrypted, Neolink, onvif2mqtt or ESPHome. Name its topics; only the ones you need:

  ```toml
  [motion.sensors]
  motion = "frigate/{camera}/motion"          # enough for recording: Apple Home finds the people, pets, cars and packages
  person = "frigate/{camera}/person/active"   # adds a Person sensor; also vehicle and animal
  available = "frigate/available"             # optional: online/offline

  [motion.cameras.driveway]                   # only what is different for one camera
  vehicle = ["frigate/driveway/car/active", "frigate/driveway/bus/active"]
  ```

  `{camera}` is the stream's name, or the camera name set in its **Motion** section. Messages are `ON`/`OFF`, `true`/`false` or a count (JSON is not read), and a setting can be a list of topics (`[]` takes a shared one away from a camera). If nothing happens, the **Motion** section says why. Matter recordings limited to a motion zone need a camera that publishes boxes.

## Editing sources and clients

Sources and clients can be changed from their details panel. What a form offers depends on what it edits:

| Thing | Can change | Cannot change |
|---|---|---|
| RTSP source (added by URL or from the config file) | Stream name, RTSP URL, login, on-demand | |
| Stream of a discovered camera | Stream name, login, on-demand | Its address and path: they come from the camera |
| Discovered camera | | Its name and address: the camera announces them |
| RTSP source device on the map | The name shown for it | |
| Added client | Name, stream, address | Its output type: remove it and add it again |

- **Add source** (top right) adds an RTSP stream by URL. It is checked before it is added.
- A changed URL or login is checked against the source first. If it does not answer, nothing changes.
- **Renaming a stream changes its play URL.** Clients added on the page follow; anything else using the old URL has to be changed there.
- **Config-file streams are never rewritten.** An edited copy is saved in `data_dir` and used instead, and "Undo changes" on the stream brings the config-file one back.
- Passwords are never shown. Leave the password field empty to keep the current one.

## Status API

`GET /api/streams` returns one entry per stream:

```json
{
  "version": "0.1.0",
  "streams": [
    {
      "name": "front-door",
      "source": "rtsp://192.0.2.10:554/ch0",
      "on_demand": true,
      "state": "live",
      "live_secs": 412,
      "last_error": null,
      "clients": 2,
      "client_list": [
        { "id": 7, "ip": "192.0.2.50", "port": 51234, "user_agent": "Lavf61.7.100",
          "connected_secs": 380, "playing": true, "bytes": 48100200, "frames": 9100, "dropped": 0 }
      ],
      "tracks": ["H265/90000", "MPEG4-GENERIC/16000"],
      "frames": 18211,
      "bytes": 96450312,
      "connects": 1,
      "dropped": 0
    }
  ]
}
```

`state` is `idle`, `connecting`, `live` or `retrying`. Counters are totals since start; work out rates from two calls and the top-level `uptime_ms`. The reply also has a `cameras` list (discovered cameras with `instance`, `ip`, `product`, `version`, `streamer`, `rtsp` and the `streams` that use them), the `outputs` that can be chosen and the added `clients`.

| Call | Does |
|---|---|
| `GET /api/streams` | Everything the status page shows. |
| `POST /api/adopt/check` | Check a camera's login and find existing streams that show the same camera. Same body as adopt; adds nothing. |
| `POST /api/adopt` | Adopt a discovered camera. JSON body: `instance`, `username`, `password`, `streams: [{name, path}]`. A stream may carry `replace: "<existing name>"` or `same_as: "<existing name>"`. |
| `POST /api/sources` | Add an RTSP source: `{name, url, username?, password?, on_demand?}`. |
| `PATCH /api/streams/<name>` | Change a stream: any of `name`, `url` (RTSP sources only), `username`, `password`, `on_demand`. |
| `POST /api/labels` | Name an RTSP source on the map: `{host, label}`; `label: null` clears it. |
| `PATCH /api/clients/<id>` | Change an added client: any of `name`, `stream`, `address`. |
| `POST /api/link` | Record that a stream shows a discovered camera: `{stream, instance}`; `instance: null` forgets it. |
| `DELETE /api/streams/<name>` | Remove an adopted stream. |
| `DELETE /api/cameras/<instance>` | Un-adopt a camera: removes every stream adopted from it (config-file streams it replaced come back) and forgets links to it. All or nothing; refused while a stream that would go has added clients. |
| `POST /api/clients` | Add a client. JSON body: `name`, `stream`, `output` (`rtsp`), optional `address`. |
| `DELETE /api/clients/<id>` | Remove an added client. |
| `GET /healthz` | Answers `ok`. |

## Limits

- **No authentication on the server side.** Anyone who can reach the RTSP port can play every stream, and anyone who can reach the status page can adopt or remove cameras. Run it on a trusted network only.
- **TCP only towards clients.** A client that asks for UDP gets `461 Unsupported Transport`; ffmpeg and most players then retry over TCP if allowed to.
- **RTSP, WebRTC (LAN), HLS, ONVIF, HomeKit and Matter out.** No RTMP or SRT. WebRTC has no STUN/TURN, so it needs UDP to umfula (LAN or VPN); HLS works without.
- **No ONVIF metadata tracks.** Two-way audio (talk) needs a camera speaker, and works from HomeKit, Matter and RTSP clients.

## Roadmap

umfula is a restreamer, not an NVR: it will not record or keep footage. Point an NVR at it for that.

1. Server-side authentication: a login for RTSP (and RTSPS), to come with moving the cameras onto their own network.
2. UDP towards clients.

## How it is built

```
camera --RTSP--> source task (retina) --> stream hub --> client task --RTSP--> client
                  one per stream          bounded queue    one per connection
                                          per client
```

- `src/hub.rs`: source tasks, reconnects, the per-client queues.
- `src/rtsp.rs`: the RTSP server.
- `src/rtp/`: RTP packetisers.
- `src/sdp.rs`: reading the camera's SDP and writing ours.
- `src/http.rs`: status page and API.
- `src/discovery.rs`: mDNS camera discovery.
- `src/store.rs`: saving adopted streams.
- `assets/index.html`: the status page (one file, no build step).

Tests: `cargo test`. `tests/tools/mock_source.rs` is a tiny RTSP source that serves an H.264 or H.265 file, for end-to-end checks without a camera: `cargo run --release --example mock_source -- sample.h265 h265 18600`.

## Credits and licence

MIT, see [LICENSE](LICENSE).

The RTP packetisers are adapted from [xiu](https://github.com/harlanc/xiu) (MIT, © HarlanC), and the RTSP client is [retina](https://github.com/scottlamb/retina). Details are in [NOTICE](NOTICE).
