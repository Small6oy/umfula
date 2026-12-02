#!/bin/sh
# Builds the small, static FFmpeg that umfula-conv (connectors/conv) links for VIDEO only: VA-API hardware
# decode (h264, hevc) -> scale_vaapi -> h264_vaapi / hevc_vaapi. Audio is converted in Rust (no FFmpeg).
#
#   build-ffmpeg.sh <prefix>     needs curl, xz, make, a C compiler, nasm, pkg-config,
#                                and libva-dev (Ubuntu 24.04)
#
# Static libraries built with -fPIC, nothing found automatically on the build machine (--disable-autodetect).
# libva and libva-drm stay shared libraries: they load the GPU driver at run time.
# A prefix that already has this version is left as it is.
set -eu
prefix=${1:?usage: $0 <prefix>}
version=7.1.6
sha256=d1406dea139dba8b99409d78222272fe25fe30cc5dad7e11c70874f45e4ed17f
stamp="$prefix/.umfula-conv-ffmpeg-$version-2"

if [ -f "$stamp" ]; then
	echo "FFmpeg $version already in $prefix"
	exit 0
fi
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
curl -sSfL -o "$work/ffmpeg.tar.xz" "https://ffmpeg.org/releases/ffmpeg-$version.tar.xz"
echo "$sha256  $work/ffmpeg.tar.xz" | sha256sum -c -
tar -C "$work" -xJf "$work/ffmpeg.tar.xz"
cd "$work/ffmpeg-$version"
./configure --prefix="$prefix" \
	--disable-everything --disable-autodetect --disable-programs --disable-doc --disable-network \
	--disable-shared --enable-static --enable-pic \
	--disable-avdevice --disable-avformat --disable-swscale --disable-swresample --disable-postproc \
	--enable-avfilter --enable-vaapi \
	--enable-hwaccel=h264_vaapi,hevc_vaapi \
	--enable-decoder=h264,hevc --enable-encoder=h264_vaapi,hevc_vaapi --enable-parser=h264,hevc \
	--enable-filter=buffer,buffersink,scale_vaapi,null,format \
	>"$work/configure.log" || { tail -30 "$work/configure.log"; exit 1; }
grep -q '^CONFIG_VAAPI=yes' ffbuild/config.mak || { echo "configure did not enable VA-API"; exit 1; }
make -j"$(nproc)" >"$work/make.log" 2>&1 || { tail -40 "$work/make.log"; exit 1; }
rm -rf "$prefix/lib" "$prefix/include" "$prefix/share" # an older version
make install >/dev/null
touch "$stamp"
echo "FFmpeg $version installed in $prefix ($(du -sh "$prefix/lib" | cut -f1) of static libraries)"
