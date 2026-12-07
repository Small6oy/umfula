# Setting up umfula

This guide takes you from nothing to a running umfula with your cameras in it. The [README](../README.md) is the full reference (every setting, output and API call); this page is the shortest path through it.

umfula runs in one of two ways:

| | Docker | Plain binary |
|---|---|---|
| What you get | One image with umfula and all its helper programs, GPU driver included | `umfula` plus whichever helpers you build |
| Good for | Most people; a home server or NAS | A host without Docker, a systemd service, a small box, development |
| Platforms | Linux x86-64 and arm64 (host networking needs Linux; GPU conversion is x86-64 only) | Linux; macOS works for RTSP (see [macOS](#macos)) |

Both run the same program. Docker is only packaging.

## 1. Before you start

- **Your cameras' RTSP URLs**, for example `rtsp://user:password@192.0.2.10:554/ch0`. Thingino cameras use `/ch0` (main stream) and `/ch1` (sub stream). With discovery on, you can skip this and adopt Thingino and ONVIF cameras from the page instead.
- **Two free ports**: RTSP (default 8554) and HTTP for the status page (default 8555). If something else already uses them, pick others (see [Ports](#ports)).
- **A trusted network.** umfula has no login yet: anyone who can reach it can watch every stream and change the setup. Keep it on your LAN or behind a VPN, and don't forward its ports to the internet.

## 2. Write the config

```sh
git clone https://github.com/Small6oy/umfula && cd umfula
cp umfula.example.toml umfula.toml
```

Edit `umfula.toml`. A minimal setup with one camera:

```toml
data_dir = "/data"            # where adopted cameras and client pairings are saved (relative: beside this file)

[discovery]
enabled = true                # find Thingino (mDNS) and ONVIF cameras on the LAN

[rtsp]
listen = "0.0.0.0:8554"

[http]
listen = "0.0.0.0:8555"

[streams.front-door]
source = "rtsp://user:password@192.0.2.10:554/ch0"

[streams.front-door-sub]
source = "rtsp://user:password@192.0.2.10:554/ch1"
```

Each `[streams.<name>]` becomes `rtsp://<umfula host>:8554/<name>`. Names may use letters, digits, `-`, `_` and `.`. By default a stream connects to the camera only while someone watches it. The other per-stream settings are in the [README](../README.md#configuration).

`umfula.toml` holds camera passwords: keep it readable by you only (`chmod 600 umfula.toml`), and don't commit it (it is in `.gitignore`).

## 3a. Run with Docker

Prebuilt images for x86-64 and arm64 are published to `ghcr.io/small6oy/umfula`, so you can pull one instead of building. The tags: a version such as `1.2.3` is that release; `1.2` follows the newest patch of that release line (pin this one for automatic patch updates); `latest` is the newest release; `edge` is every commit on `main`. To use an image, delete `build: .` from the compose file, set its `image:` line to `ghcr.io/small6oy/umfula:<tag>`, and run `docker compose pull && docker compose up -d` (and the same again to update).

**With host networking (recommended, Linux only).** This setup is needed for camera discovery, HomeKit and ONVIF cameras, and it is the easy way to get WebRTC:

```sh
docker compose -f compose.host.yml up -d --build
```

`compose.host.yml` also passes the Intel or AMD GPU (`/dev/dri/renderD128`) through for video conversion. Set `group_add` to your host's render group: `getent group render` prints its number (the file says `992`). If the host has neither (this includes most arm64 boards, where the image has no GPU driver), remove the `devices` and `group_add` lines. Everything still works except video conversion (see [GPU conversion](#gpu-conversion)). The file also mounts the host's CA bundle, which only matters if you point `[motion] frigate` at an https address signed by your own CA. Remove that mount and the `SSL_CERT_FILE` line if you don't.

**With Docker's normal bridged network.** Use this when you only need RTSP, the page, HLS and snapshots. `compose.yml` has no GPU, so video conversion is off: HLS in its default H.265 needs the GPU for an H.264 camera; `/hls/<stream>@h264` passes the camera's video through and works without one. To convert, uncomment the `devices`, `group_add` and `UMFULA_VAAPI_DEVICE` lines in `compose.yml`, as in `compose.host.yml`:

```sh
docker compose up -d --build
```

Discovery, HomeKit and ONVIF cameras don't work through a bridged network, because they need multicast. To use other host ports, set `UMFULA_RTSP_PORT` / `UMFULA_HTTP_PORT` before `up`, and set `public_port` under `[rtsp]` so the page shows the right play URLs. For WebRTC in bridged mode, set `UMFULA_WEBRTC_IP` to the host's LAN address. Each viewer also needs a random UDP port, so host networking is simpler.

The first build takes a few minutes (it compiles umfula and three helpers). Saved state lives in the `umfula-data` volume.

Update later with:

```sh
git pull && docker compose -f compose.host.yml up -d --build
```

A restart drops connected clients for a few seconds. NVRs reconnect by themselves, and HomeKit and Matter pairings are kept.

## 3b. Run as a plain binary

### Download

Each [release](https://github.com/Small6oy/umfula/releases) has an archive per platform with `umfula` and its helpers in one folder:

| Archive | Runs on | Helpers |
|---|---|---|
| `umfula-<version>-linux-x86_64.tar.gz` | any 64-bit Linux on Intel/AMD | snap, matter (static); conv (needs glibc 2.35+, `libva2`, a VA-API driver) |
| `umfula-<version>-linux-arm64.tar.gz` | any 64-bit ARM Linux (Raspberry Pi 4/5 with a 64-bit OS) | snap, matter (static); conv (no GPU drivers tested on ARM) |
| `umfula-<version>-macos-arm64.tar.gz` | Apple silicon Macs | snap, matter |
| `umfula-<version>-macos-x86_64.tar.gz` | Intel Macs | snap, matter |
| `umfula-<version>-windows-x86_64.zip` | 64-bit Windows 10/11 | snap, matter |

Each archive has a `.sha256` file next to it. Unpack it, then:

```sh
cd umfula-<version>-<platform>
cp umfula.example.toml umfula.toml     # add your cameras; data_dir = "data", the folder beside umfula.toml
./umfula                               # Windows: umfula.exe
```

umfula looks for its helpers next to itself, so keep them in the same folder (or see [Install](#install) for the Linux layout). To run it as a service on Linux, install the files as below and use the [systemd unit](#run-it-as-a-systemd-service).

### Build

You need Rust 1.88 or newer ([rustup.rs](https://rustup.rs)). umfula itself needs no C libraries.

```sh
cargo build --release --locked                       # umfula
(cd connectors/snap && cargo build --release --locked)       # snapshots (optional)
(cd connectors/matter-rs && cargo build --release --locked)  # Matter cameras (optional)
(cd connectors/conv && cargo build --release --locked)       # conversion (optional, Linux + libva-dev)
```

| Program | What needs it | Without it |
|---|---|---|
| `umfula` | everything | — |
| `umfula-snap` | `/snapshot/<stream>.jpg`, ONVIF snapshots, the HLS poster, HomeKit snapshots | snapshot requests fail; streaming is unaffected |
| `umfula-matter` | Matter clients | Matter clients can't start |
| `umfula-conv` | converting video or sound for a client that can't take what the camera sends (HLS H.265 from an H.264 camera, HomeKit live sound, AAC for HKSV recordings) | those clients get no converted stream; everything sent as-is still works |

HomeKit, WebRTC, HLS and ONVIF are built into `umfula`, so they need no helper.

`umfula-conv` links libva. On Debian/Ubuntu, install `libva-dev` to build it, and `libva2 libva-drm2` plus a VA-API driver to run it (`intel-media-va-driver-non-free` for Intel, the free `intel-media-va-driver` has no H.265 encoder; `mesa-va-drivers` for AMD).

### Install

```sh
sudo install -m 755 target/release/umfula /usr/local/bin/
sudo install -d /usr/local/libexec/umfula/bin
sudo install -m 755 connectors/snap/target/release/umfula-snap \
                    connectors/matter-rs/target/release/umfula-matter \
                    connectors/conv/target/release/umfula-conv \
                    /usr/local/libexec/umfula/bin/
```

umfula looks for its helpers in `$UMFULA_CONNECTORS` when set, else next to the `umfula` program, else in `/usr/local/libexec/umfula/bin`. `UMFULA_SNAP=<file>` points at the snapshot helper alone.

Set `data_dir` in `umfula.toml` to a folder the service user can write, for example `/var/lib/umfula`. Then try it in the foreground:

```sh
umfula --config /etc/umfula/umfula.toml
```

Without `--config`, umfula reads `$UMFULA_CONFIG`, then `./umfula.toml`, then `/config/umfula.toml`.

### Run it as a systemd service

```ini
# /etc/systemd/system/umfula.service
[Unit]
Description=umfula RTSP restreamer
Wants=network-online.target
After=network-online.target

[Service]
User=umfula
Group=umfula
SupplementaryGroups=render
ExecStart=/usr/local/bin/umfula --config /etc/umfula/umfula.toml
Environment=UMFULA_LOG=info
StateDirectory=umfula
Restart=on-failure
RestartSec=5

[Install]
WantedBy=multi-user.target
```

```sh
sudo useradd --system --no-create-home umfula
sudo install -d -o umfula -m 750 /etc/umfula
sudo install -o umfula -m 600 umfula.toml /etc/umfula/
# in umfula.toml: data_dir = "/var/lib/umfula"   (StateDirectory creates it)
sudo systemctl daemon-reload && sudo systemctl enable --now umfula
journalctl -u umfula -f
```

`SupplementaryGroups=render` gives the conversion helper the GPU. Drop that line on a host without one.

### macOS

Use the macOS archive from [Download](#download), or build with the same `cargo build` commands (`umfula-conv` does not build on macOS). Without Gatekeeper approval, macOS refuses programs from a download: clear the quarantine flag once after unpacking:

```sh
xattr -dr com.apple.quarantine umfula-<version>-macos-arm64
cd umfula-<version>-macos-arm64
UMFULA_MDNS_INTERFACES=en0 ./umfula
```

Set `UMFULA_MDNS_INTERFACES` to your network interface (`en0` or `en1`; `route get default | grep interface` shows which one). Otherwise mDNS also opens the Mac's VPN and AirDrop interfaces (`utun*`, `awdl0`). The first start asks whether umfula may accept incoming network connections: allow it.

Run natively rather than in Docker Desktop on a Mac: Docker Desktop has no host networking, so discovery, HomeKit and Matter (multicast) would not work.

Not available on macOS: video conversion (`umfula-conv` needs VA-API, which is Linux only). Tested on macOS: restreaming RTSP, snapshots, Thingino/ONVIF discovery. HomeKit, WebRTC, HLS, ONVIF and Matter outputs have not been tested there.

### Windows

Use the Windows archive from [Download](#download) and run `umfula.exe` from its folder (it reads `umfula.toml` there). Windows Defender Firewall asks on the first start whether umfula may accept connections: allow it on private networks.

On Windows, umfula talks to the Matter helper over a TCP port on `127.0.0.1` with a secret token per client (Linux and macOS use a Unix socket). If Apple's Bonjour service is installed, it shares UDP port 5353 with umfula's mDNS.

Not available on Windows: video conversion. Windows builds are compiled and tested in CI. Under Wine, restreaming, snapshots and the Matter helper's connection to umfula work; Matter then stops because Wine cannot list the network interfaces for mDNS (a Wine limit, as far as we know). Nothing has been tried on a real Windows PC yet. To run it in the background, register `umfula.exe` as a service with a service wrapper such as [WinSW](https://github.com/winsw/winsw) or NSSM, with the archive folder as the working folder.

## 4. Check it works

1. Open `http://<host>:8555/`. The map shows your streams, and with discovery on, the cameras it found.
2. Play a stream: `ffplay -rtsp_transport tcp rtsp://<host>:8554/front-door`, or open it in VLC.
3. Take a snapshot: `http://<host>:8555/snapshot/front-door.jpg`.
4. `umfula --healthcheck` exits 0 when the running server answers (the Docker image uses it as its health check).

For more logging, set `UMFULA_LOG=debug` (or e.g. `UMFULA_LOG=info,umfula::hub=debug`).

## 5. Add cameras and clients

- **Adopt a discovered camera:** click it on the map, enter its RTSP login, pick the streams and names. Adopted cameras are saved in `data_dir/adopted.json` (passwords included, readable by the service user only). A camera you already have in `umfula.toml` or from another restreamer can be adopted with **Replace**, so clients keep their URLs. See [Camera discovery and adopting](../README.md#camera-discovery-and-adopting).
- **Add a source by hand:** **Add source** on the page, or a `[streams.*]` table in the config.
- **Point clients at it:** NVRs and players use `rtsp://<host>:8554/<stream>`. Every stream also has a WebRTC page, an HLS playlist and a snapshot URL under **Ways to watch**.
- **Apple Home, Matter or an ONVIF NVR:** **Add client**, pick the kind and the stream. The page shows the HomeKit setup code, the Matter QR code, or the ONVIF login. See [Clients](../README.md#clients).

## Ports

| Port | What | When |
|---|---|---|
| TCP 8554 | RTSP (`[rtsp] listen`) | always |
| TCP 8555 | status page, API, WebRTC signalling, HLS, snapshots (`[http] listen`) | always (unless `listen = ""`) |
| UDP 5353 | mDNS: Thingino discovery and HomeKit advertising | discovery on / HomeKit client added |
| UDP 3702 | WS-Discovery: finding ONVIF cameras, and being found as one | discovery with `onvif = true` / ONVIF client added |
| TCP random | one per HomeKit client | while it exists |
| TCP 8600 and up | one per ONVIF client | while it exists |
| UDP 5560 and up | one per Matter client | while it exists |
| UDP random | one per WebRTC viewer | while watching |
| UDP random | one per talk through Frigate | while talking |

**Talk:** it goes where the video comes from. With `[motion] frigate` set, a stream whose source is Frigate's go2rtc (`rtsp://<frigate host>:8554/<name>`, the name being the end of the URL) talks through go2rtc's WebRTC port (8555 by default, which must be reachable from umfula). umfula opens a UDP socket towards the Frigate host and sends first, so nothing needs to be published for it. It was tried with umfula run from a build on the same LAN as Frigate and the cameras; neither compose file has been tried, and `UMFULA_WEBRTC_IP` is not used for talk. The source needs no `?backchannel=1` (go2rtc's RTSP side offers only G.711 on it, and umfula sends Opus). A stream whose source is the camera itself talks to the camera's own backchannel, which must offer Opus. If go2rtc cannot be asked, talk uses the stream's own backchannel, which for a go2rtc source does not work; the log says why.

If 8554/8555 are taken (go2rtc and MediaMTX use 8554 too), change both `listen` lines, for example to 8594/8595. With bridged Docker, also set `public_port`.

mDNS picks the host's real interfaces and skips virtual ones (Docker bridges, veth). If it picks the wrong ones, name them: `UMFULA_MDNS_INTERFACES=eth0`.

## GPU conversion

umfula only converts when a client asks for something the camera doesn't send, and only while that client watches. It uses VA-API on an Intel or AMD GPU (`/dev/dri/renderD128`; for another device, for example `renderD129` when a host has an integrated and a discrete GPU, set `UMFULA_GPU=/dev/dri/renderD129` for `compose.host.yml` (in your shell or a `.env` file next to it: it maps that node in and passes it to umfula), or `UMFULA_VAAPI_DEVICE=/dev/dri/renderD129` for the plain binary, in the systemd unit's `Environment=`, or in your own container setup). AMD needs the `amdgpu` kernel driver (not the old `radeon`) and its firmware on the host; `vainfo --display drm --device /dev/dri/renderD128` should list H.264 and HEVC with `VAEntrypointEncSlice`. The image has both drivers (x86-64 only). Conversion works on both. On Intel, H.265 *input* currently fails (only key frames decode); H.264 input, which cameras normally send, is fine. On AMD, the H.264 encoder cannot go below a floor set by its highest quantiser: about 0.85 Mbit/s for simple pictures and 1.4 Mbit/s for very busy ones at 1280x720, 30 fps, however low the bitrate asked for (FFmpeg's `h264_vaapi` gives the same on this driver). H.265 meets low targets; so choose H.265, or a smaller picture (`720p`, `360p` in the stream's format), where such bitrates are wanted. To check a GPU without cameras, run `tests/tools/conv_check.py -- <umfula-conv command>` (the binary, or a `podman run`/`docker run` of the image with the GPU passed through; see its header): it converts test clips both ways, scaled and with a bitrate change, and fails if any output does not decode or looks wrong. Without a GPU, video conversion fails with "no VA-API hardware encoder", while sound conversion (pure Rust) still works. Most setups never need video conversion if the cameras send H.264.

## Back up

Everything umfula learns at run time is in `data_dir`: adopted cameras, client names, HomeKit and Matter pairings, ONVIF logins. Back up that folder (or the `umfula-data` volume) together with `umfula.toml`. If you lose it, HomeKit and Matter clients have to be paired again.

## Troubleshooting

| Symptom | Likely cause |
|---|---|
| `cannot listen on 0.0.0.0:8554: Address already in use` | another restreamer has the port; change `listen` |
| No cameras found | bridged Docker (use `compose.host.yml`), discovery off, or the camera is on another VLAN (mDNS doesn't cross VLANs) |
| Apple Home can't find the camera | same as above: HomeKit needs mDNS, so host networking |
| WebRTC page stays black | the browser can't reach umfula over UDP (bridged Docker without `UMFULA_WEBRTC_IP`, or from outside the LAN); use the HLS page instead |
| Snapshot returns 502 | `umfula-snap` is missing (plain binary: install it or set `UMFULA_SNAP`), or the stream has no picture yet |
| A client gets no converted stream | `umfula-conv` missing, no GPU in the container, or no access to the render group |
| A stream keeps reconnecting | wrong URL or login (the page shows the camera's error), or `transport = "udp"` through a firewall |
