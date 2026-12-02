#!/bin/sh
# Builds the small, static FFmpeg that umfula's helpers link (connectors/snap: umfula-snap, connectors/matter:
# chip-camera-app), so the image carries no FFmpeg packages. Distribution FFmpeg brings every codec, encoder and
# their libraries (about 150 MB on Ubuntu 24.04); this has only what the two programs use:
#
#   umfula-snap      H.264 / H.265 decoders
#   chip-camera-app  Matter push-AV clip recorder: DASH/CMAF muxer with MP4 segments, a file to write to, the
#                    H.264 demuxer, parser and decoder to read the first frames' parameters, the Opus encoder
#                    for audio clips
#
# FFmpeg 6.1 (libavcodec 60): the Matter SDK's camera example still uses API that FFmpeg 7 removed.
#
#   build-ffmpeg.sh <prefix>     needs curl, xz, make, a C compiler and nasm
#
# Static libraries built with -fPIC, no shared ones, nothing found automatically on the build machine
# (--disable-autodetect), so the result depends on libc and libm only. A prefix that already has this version
# is left as it is.
set -eu
prefix=${1:?usage: $0 <prefix>}
version=6.1.3
sha256=bc5f1e4a4d283a6492354684ee1124129c52293bcfc6a9169193539fbece3487
stamp="$prefix/.umfula-ffmpeg-$version-1"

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
	--disable-avdevice --disable-avfilter --disable-swscale --disable-swresample --disable-postproc \
	--enable-decoder=h264,hevc --enable-parser=h264,hevc --enable-demuxer=h264,hevc \
	--enable-bsf=extract_extradata,h264_mp4toannexb,hevc_mp4toannexb \
	--enable-encoder=opus --enable-muxer=dash,mp4 --enable-protocol=file \
	>"$work/configure.log" || { tail -30 "$work/configure.log"; exit 1; }
make -j"$(nproc)" >"$work/make.log" 2>&1 || { tail -40 "$work/make.log"; exit 1; }
rm -rf "$prefix/lib" "$prefix/include" "$prefix/share" # an older version
make install >/dev/null
touch "$stamp"
echo "FFmpeg $version installed in $prefix ($(du -sh "$prefix/lib" | cut -f1) of static libraries)"
