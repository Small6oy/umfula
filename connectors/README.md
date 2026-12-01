# Connector programs

Programs umfula starts for some client outputs, one process per added client. They go to `/usr/local/libexec/umfula/` in the image. Nothing here runs unless a client of that kind is added.

| File | Output | Source |
|---|---|---|
| `bin/rhkd`, `bin/hap-setupgen` | Apple HomeKit | [thingino-homekit](https://github.com/Small6oy/thingino-homekit), built with `PLATFORM=umfula` (`build/build-umfula.sh`) |
| `umfula-snap` | Snapshots (`/snapshot/<stream>.jpg`, ONVIF snapshots, HLS poster) | `snap/` here: Rust (scaling and JPEG in Rust, decoding with FFmpeg's libavcodec via ffmpeg-next), built by the Dockerfile. Runs once per snapshot request. |

`bin/` is not in git. `tools/fetch-connectors.sh <rhkd checkout>` copies the built files here before `docker compose build`. Without them the image still builds, and the page shows HomeKit as not installed.
