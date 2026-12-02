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
docker run --rm --cpus "${BUILD_CPUS:-3}" -v "$chip:/chip" -v matter-pw-env:/chip/.environment \
	-v "$here/../ffmpeg:/umfula-ffmpeg:ro" -w /chip \
	ghcr.io/project-chip/chip-build:222 bash -c '
	set -e
	apt-get update -qq >/dev/null 2>&1
	apt-get install -y -qq --no-install-recommends libcurl4-openssl-dev nasm xz-utils >/dev/null 2>&1
	# The small static FFmpeg (connectors/ffmpeg), where apply.py points the build; kept between builds.
	sh /umfula-ffmpeg/build-ffmpeg.sh /chip/examples/camera-app/linux/third_party/ffmpeg-min
	chown -R '"$(id -u):$(id -g)"' /chip/examples/camera-app/linux/third_party/ffmpeg-min
	git config --global --add safe.directory "*"
	source scripts/activate.sh >/tmp/activate.log 2>&1 || source scripts/bootstrap.sh >/tmp/activate.log 2>&1
	./scripts/build/build_examples.py --target linux-x64-camera build 2>&1 | tail -20
	strip -o /chip/out/chip-camera-app.stripped out/linux-x64-camera/chip-camera-app
	chown '"$(id -u):$(id -g)"' /chip/out/chip-camera-app.stripped'
mkdir -p "$here/../bin"
install -m 0755 "$chip/out/chip-camera-app.stripped" "$here/../bin/chip-camera-app"
ls -l "$here/../bin/chip-camera-app"
