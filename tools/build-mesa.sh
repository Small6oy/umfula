#!/bin/sh
# Builds the AMD VA-API driver for umfula-conv into <out>: Mesa's radeonsi with only the VA-API frontend, no LLVM
# (shaders go through Mesa's own ACO compiler), no OpenGL, Vulkan, EGL, GBM or X11. Ubuntu's mesa-va-drivers
# brings LLVM along (~225 MB in the image); this is ~20 MB. Mesa needs a newer libdrm than Ubuntu 24.04 has, so
# libdrm (core + amdgpu only) is built too and replaces Ubuntu's libdrm.so.2 in the image (same ABI, newer).
#   build-mesa.sh <out>        (runs in ubuntu:24.04; x86-64 only, on other architectures it leaves <out> empty)
# The files go to <out> at their final paths (/usr/lib/<arch>/dri, /usr/share/...), with their licence texts in
# /usr/share/doc/umfula/ and the list of built libraries in /usr/share/doc/umfula/source-built.txt (read by
# runtime-rootfs.sh, which takes licences from Ubuntu's packages for everything else).
set -eu
out=$1
# The doc directory always exists, so the Dockerfile can copy it on every architecture.
mkdir -p "$out/usr/share/doc/umfula"
[ "$(uname -m)" = x86_64 ] || { echo "build-mesa.sh: not x86-64, no AMD driver built"; exit 0; }

MESA=26.3.1
MESA_SHA256=4e4e438eac7b840a9383988cbb7c08dad8041da544b9319fc26d319fa7348961
LIBDRM=2.4.134
LIBDRM_SHA256=ac5e74d157830eb8bee44c6a6bf3ad49774ef0dd2a72bdad74a8f20308b52a95

export DEBIAN_FRONTEND=noninteractive
apt-get update
apt-get install -y --no-install-recommends ca-certificates curl xz-utils gcc g++ pkg-config ninja-build bison flex \
	python3-pip python3-mako python3-yaml python3-packaging libva-dev libexpat1-dev zlib1g-dev libzstd-dev libelf-dev
# Mesa 26 needs a newer meson than Ubuntu 24.04's.
pip3 install --break-system-packages "meson==1.12.1"

src=/tmp/mesa-src
mkdir -p "$src" && cd "$src"
curl -sSfLo libdrm.tar.xz "https://dri.freedesktop.org/libdrm/libdrm-$LIBDRM.tar.xz"
curl -sSfLo mesa.tar.xz "https://archive.mesa3d.org/mesa-$MESA.tar.xz"
printf '%s  libdrm.tar.xz\n%s  mesa.tar.xz\n' "$LIBDRM_SHA256" "$MESA_SHA256" | sha256sum -c -
tar -xJf libdrm.tar.xz && tar -xJf mesa.tar.xz

arch=x86_64-linux-gnu
stage=/tmp/mesa-stage
# libdrm: installed into the build system too, so Mesa's meson finds it.
cd "$src/libdrm-$LIBDRM"
meson setup b --prefix=/usr --libdir="lib/$arch" --buildtype=release -Dstrip=true \
	-Damdgpu=enabled -Dintel=disabled -Dradeon=disabled -Dnouveau=disabled -Dvmwgfx=disabled -Dfreedreno=disabled \
	-Dvc4=disabled -Detnaviv=disabled -Dexynos=disabled -Domap=disabled -Dtegra=disabled -Dcairo-tests=disabled \
	-Dman-pages=disabled -Dvalgrind=disabled -Dtests=false -Dinstall-test-programs=false
ninja -C b
ninja -C b install
DESTDIR="$stage" ninja -C b install

cd "$src/mesa-$MESA"
meson setup b --prefix=/usr --libdir="lib/$arch" --buildtype=release -Db_ndebug=true -Dstrip=true \
	-Dgallium-drivers=radeonsi -Dvulkan-drivers= -Dllvm=disabled -Dgallium-va=enabled -Dvideo-codecs=all \
	-Dplatforms= -Dglx=disabled -Degl=disabled -Dgbm=disabled -Dopengl=false -Dgles1=disabled -Dgles2=disabled \
	-Dgallium-extra-hud=false -Dlmsensors=disabled -Dvalgrind=disabled -Dlibunwind=disabled -Dzstd=enabled
ninja -C b
DESTDIR="$stage" ninja -C b install

# Only what runs: the libraries (symlinks kept), Mesa's driver config and libdrm's AMD GPU name table.
cd "$stage"
mkdir -p "$out/usr/lib/$arch/dri" "$out/usr/share/doc/umfula"
cp -a usr/lib/$arch/libdrm.so.2* usr/lib/$arch/libdrm_amdgpu.so.1* "$out/usr/lib/$arch/"
cp -a usr/lib/$arch/dri/. "$out/usr/lib/$arch/dri/"
cp -a --parents usr/share/drirc.d usr/share/libdrm/amdgpu.ids "$out/"
[ -e "$out/usr/lib/$arch/dri/radeonsi_drv_video.so" ] || { echo "build-mesa.sh: no radeonsi_drv_video.so" >&2; exit 1; }

# Licences: Mesa's (docs/license.rst says which applies to what; texts in licenses/), and libdrm's MIT licence,
# which it has only in its source headers.
doc="$out/usr/share/doc/umfula"
cp "$src/mesa-$MESA/docs/license.rst" "$doc/LICENSE.mesa.rst"
mkdir -p "$doc/mesa-licenses" && cp -r "$src/mesa-$MESA/licenses/." "$doc/mesa-licenses/"
# (the first comment block with the licence text in libdrm.so.2's and libdrm_amdgpu.so.1's main sources).
for f in xf86drm.c amdgpu/amdgpu_device.c; do
	echo "libdrm $LIBDRM, $f:"
	awk '/\/\*/ { c = "" ; inc = 1 } inc { c = c $0 "\n" } /\*\// && inc { inc = 0; if (c ~ /Permission is hereby granted/) { printf "%s\n", c; exit } }' \
		"$src/libdrm-$LIBDRM/$f"
done > "$doc/LICENSE.libdrm"
grep -q 'Permission is hereby granted' "$doc/LICENSE.libdrm" || { echo "build-mesa.sh: no libdrm licence text" >&2; exit 1; }
cat > "$doc/SOURCES.mesa" <<EOF
Mesa $MESA (https://archive.mesa3d.org/mesa-$MESA.tar.xz, sha256 $MESA_SHA256) and
libdrm $LIBDRM (https://dri.freedesktop.org/libdrm/libdrm-$LIBDRM.tar.xz, sha256 $LIBDRM_SHA256),
unmodified, built by tools/build-mesa.sh (radeonsi VA-API driver only, without LLVM).
EOF
(cd "$out" && find usr/lib -type f -o -type l) | sed 's|^|/|' | sort > "$doc/source-built.txt"
ls -la "$out/usr/lib/$arch" "$out/usr/lib/$arch/dri"
