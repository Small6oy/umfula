#!/bin/sh
# Builds umfula's Matter camera connector: the Matter SDK camera example with umfula's changes (apply.py),
# for x86_64, in the SDK's own build image, and copies chip-camera-app into connectors/bin/.
#
#   connectors/matter/build.sh <connectedhomeip checkout>
#
# Fresh checkout of the pinned SDK commit (about 2 GB with the Linux submodules):
#   git clone https://github.com/project-chip/connectedhomeip.git chip && cd chip
#   git checkout 485596b9 && python3 scripts/checkout_submodules.py --shallow --platform linux
set -eu
chip=$(cd "${1:?usage: $0 <connectedhomeip checkout>}" && pwd)
here=$(cd "$(dirname "$0")" && pwd)
python3 "$here/apply.py" "$chip" "$here"
# --cpus keeps the build from starving the cameras' services on a shared server.
# The push-AV clip writer (Rust, connectors/matter/cmaf), linked in as a static library.
cmaf_out="$chip/examples/camera-app/linux/third_party/umfula-cmaf"
mkdir -p "$cmaf_out/lib" "$cmaf_out/include"
docker run --rm --cpus "${BUILD_CPUS:-3}" -v "$here/cmaf:/cmaf:ro" -v umfula-cmaf-registry:/usr/local/cargo/registry \
	-v umfula-cmaf-target:/target -v "$cmaf_out/lib:/out" rust:1-slim-bookworm sh -c '
	set -e
	cargo build --release --locked --lib --manifest-path /cmaf/Cargo.toml --target-dir /target 2>&1 | tail -3
	cp /target/release/libumfula_cmaf.a /out/
	chown '"$(id -u):$(id -g)"' /out/libumfula_cmaf.a'
cp "$here/cmaf/include/umfula-cmaf.h" "$cmaf_out/include/"
docker run --rm --cpus "${BUILD_CPUS:-3}" -v "$chip:/chip" -v matter-pw-env:/chip/.environment -w /chip \
	ghcr.io/project-chip/chip-build:222 bash -c '
	set -e
	apt-get update -qq >/dev/null 2>&1
	apt-get install -y -qq --no-install-recommends libcurl4-openssl-dev >/dev/null 2>&1
	git config --global --add safe.directory "*"
	source scripts/activate.sh >/tmp/activate.log 2>&1 || source scripts/bootstrap.sh >/tmp/activate.log 2>&1
	./scripts/build/build_examples.py --target linux-x64-camera build 2>&1 | tail -20
	strip -o /chip/out/chip-camera-app.stripped out/linux-x64-camera/chip-camera-app
	chown '"$(id -u):$(id -g)"' /chip/out/chip-camera-app.stripped'
mkdir -p "$here/../bin"
install -m 0755 "$chip/out/chip-camera-app.stripped" "$here/../bin/chip-camera-app"
ls -l "$here/../bin/chip-camera-app"
