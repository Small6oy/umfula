# Matter connector

umfula's Matter output runs one `chip-camera-app` per Matter client. It is the Matter SDK's camera example
([connectedhomeip](https://github.com/project-chip/connectedhomeip) `examples/camera-app/linux`, Apache-2.0)
with the changes in this folder:

| File | What |
|---|---|
| `umfula-source.h`, `umfula-source.cpp` | Video from umfula's media socket (the protocol rhkd uses) instead of capture + encoding. Frames flow only while a controller watches. |
| `apply.py` | Adds the source to the camera app: pass-through video streams (a small allocation uses the sub stream), no audio yet, snapshots decoded from a key frame on request, the sensor size from the real stream, and the SDK's state files in the working directory (one folder per client) instead of `/tmp`. |
| `build.sh` | Applies the changes and builds `chip-camera-app` for x86_64 in the SDK build image (`chip-build:222`, Ubuntu 24.04), then copies it to `connectors/bin/`. |

Pinned SDK commit: `485596b9` (2026-12-01).

The app needs GStreamer (appsrc, h264parse, avdec_h264, jpegenc for snapshots), FFmpeg's libraries and libcurl at
run time; the umfula image installs them.

Commissioning uses the SDK's test vendor ID and test device attestation certificates. Development controllers and
Home Assistant accept them; certified commercial controllers may warn or refuse.
