<p align="center"><img src="assets/logo.svg" width="120" alt="umfula logo"></p>

# umfula

A small RTSP restreamer written in Rust. It connects to each camera once and serves that stream to any number of RTSP clients, so an NVR, a home hub and a viewer don't each open their own connection to the camera.

*umfula* is isiNdebele for "river": one source, many channels.

> **Status: early (0.1).** It relays H.264, H.265 and common audio over RTSP and has been tested with ffmpeg clients. It does no WebRTC, HLS, recording or transcoding yet. See [Limits](#limits) and [Roadmap](#roadmap).

## What it does

- **Pulls RTSP** from cameras with [retina](https://github.com/scottlamb/retina), including basic and digest authentication.
- **Serves RTSP** to clients over TCP (interleaved).
- **Connects on demand**: a camera is only contacted while a client is watching, and released a few seconds after the last one leaves. This can be turned off per stream.
- **Protects the source from slow clients**: every client has its own bounded queue. A client that falls behind loses frames and resumes at the next key frame. A client that stops reading is dropped after `write_timeout_secs`.
- **Survives camera drops**: the source is reconnected with backoff, and connected clients stay connected. Timestamps continue across the gap.
- **Shows its state** on a status page and a JSON API.

Supported codecs, all passed through without re-encoding:

| Kind | Codecs |
|---|---|
| Video | H.264, H.265 |
| Audio | AAC, Opus, G.711 (PCMA/PCMU), G.722, G.726, L16 |

## Run with Docker

```sh
git clone https://github.com/Small6oy/umfula && cd umfula
cp umfula.example.toml umfula.toml      # then edit: add your cameras
docker compose up -d --build
```

Then play `rtsp://<host>:8554/<stream name>` and open `http://<host>:8555/` for the status page.

To use other host ports, set `UMFULA_RTSP_PORT` and `UMFULA_HTTP_PORT` before `docker compose up`.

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

Stream names may use letters, digits, `-`, `_` and `.`.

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
      "tracks": ["H265/90000", "MPEG4-GENERIC/16000"],
      "frames": 18211,
      "bytes": 96450312,
      "connects": 1,
      "dropped": 0
    }
  ]
}
```

`state` is `idle`, `connecting`, `live` or `retrying`. `GET /healthz` answers `ok`.

## Limits

- **No authentication on the server side.** Anyone who can reach the RTSP port can play every stream. Run it on a trusted network only.
- **TCP only towards clients.** A client that asks for UDP gets `461 Unsupported Transport`; ffmpeg and most players then retry over TCP if allowed to.
- **RTSP only.** No WebRTC, HLS, RTMP or SRT.
- **No back channel** (two-way audio) and no ONVIF metadata tracks.
- A new client waits for the next key frame before video starts.

## Roadmap

1. Key-frame cache, so new clients start at once.
2. Server-side authentication.
3. UDP towards clients.
4. Recording to fragmented MP4.
5. Browser live view (WebRTC or MSE).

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

Tests: `cargo test`. `tests/tools/mock_source.py` is a tiny RTSP source that serves an H.264 or H.265 file, for end-to-end checks without a camera.

## Credits and licence

MIT, see [LICENSE](LICENSE).

The RTP packetisers are adapted from [xiu](https://github.com/harlanc/xiu) (MIT, © HarlanC), and the RTSP client is [retina](https://github.com/scottlamb/retina). Details are in [NOTICE](NOTICE).
