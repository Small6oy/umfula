# Connector programs

Programs umfula starts for some client outputs, one process per added client. They go to `/usr/local/libexec/umfula/` in the image. Nothing here runs unless a client of that kind is added.

| File | Output | Source |
|---|---|---|
| `umfula-snap` | Snapshots (`/snapshot/<stream>.jpg`, ONVIF snapshots, HLS poster) | `snap/` here: Rust (pure-Rust H.264 and H.265 decoders, scaling and JPEG in Rust), built by the Dockerfile. Runs once per snapshot request. |
| `umfula-conv` | Conversion of a stream (another video or audio codec, a smaller size) for clients that need it | `conv/` here: Rust. Video on the GPU through VA-API: decoding with cros-codecs, scaling with VA-API video processing, H.264 encoding with cros-codecs and H.265 encoding with our own encoder (`conv/src/hevc.rs`); libva is the only C (cros-codecs and cros-libva are vendored with small patches, `conv/vendor/PATCHES.md`). Audio all in Rust (AAC-LC with syom, Opus with rusty-opus, G.711 by table, rubato for the sample rate). Built by the Dockerfile. One process per converted stream, only while a client of it is receiving. Needs a VA-API GPU (Intel or AMD): `/dev/dri/renderD128` and the render group in the container (see compose); without them video conversion fails with "no VA-API hardware encoder", audio conversion still works. |
| `umfula-matter` | Matter camera (one process per Matter client) | `matter-rs/` here: Rust. Matter from rs-matter 0.5.1 (project-chip, Apache-2.0; `rs-matter-dm` vendored with snapshot support, `matter-rs/vendor/PATCHES.md`), WebRTC from str0m. Video, sound (Opus) and snapshots come from umfula's media socket. Its state is in `data_dir/clients/<id>/kvs.d`. `matter-rs/cmaf/` is the CMAF/DASH writer for push-AV clips (Rust, from the earlier SDK-based connector). Built by the Dockerfile. |

`bin/` is not in git and is empty now (it held the Matter SDK's `chip-camera-app`, the Matter connector before `umfula-matter`); anything put there is copied into the image. HomeKit needs no program here: it is part of umfula (`src/homekit`).

## umfula-conv protocol

All integers little-endian. stdin: one JSON line, then frames `[u8 id][u8 flags][u64 pts][u32 len][data]` (flags bit 0 = key frame). Video data is Annex-B with parameter sets on key frames, pts at 90 kHz; audio is one raw frame (AAC access unit without ADTS, G.711 bytes or one Opus packet), pts in the input clock. Only converted tracks are listed.

```json
{"device":"/dev/dri/renderD128","tracks":[
 {"id":0,"kind":"video","in":{"codec":"h264"},"out":{"codec":"h265","bitrate_kbps":1750,"max_height":null,"max_fps":null}},
 {"id":1,"kind":"audio","in":{"codec":"aac","rate":16000,"channels":1,"config":"1408"},"out":{"codec":"opus","channels":1,"bitrate_kbps":32}}]}
```

stdout: `[u8 type]` then 1 = packet `[u8 id][u8 flags][u64 pts][u32 len][data]`, 2 = config `[u8 id][u32 len][data]` (AAC AudioSpecificConfig, once before that track's first packet), 3 = note `[u32 len][text]`. On a fatal error a note comes first, then the process exits 2 (no VA-API) or 1 (anything else).

- Video: key frames follow the input (an input key frame becomes an IDR, the encoder adds none), timestamps pass through, no B-frames, VPS/SPS/PPS in-band on every key frame, the camera's colour range and space kept. The encoder opens on the second picture, because it needs the frame rate.
- Video `out.max_fps` (optional): at most that many pictures a second. Pictures in between are dropped after decoding (input key frames are always kept, so every output P-frame still has its reference), and the encoder is opened at the lower rate. Used by cronos-hub vidfetch for 25 fps screens and to cap 60 fps sources at 30.
- Audio: output pts in the output clock (Opus 48000, G.711 8000, AAC its rate), from the input pts less the encoder's delay (AAC 1024, Opus 312 samples), so sound stays in step with the picture. A gap or jump over 200 ms starts again from the new timestamp.
- EOF on stdin flushes every encoder and exits 0.
