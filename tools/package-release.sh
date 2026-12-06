#!/usr/bin/env bash
# Packs the already built programs for one platform into a release archive:
#   umfula-<version>-<name>.tar.gz (Linux, macOS) or .zip (Windows), with a .sha256 file next to it.
#
#   tools/package-release.sh <version> <name> <out-dir> <program-file>...
#
# Example (after the cargo builds):
#   tools/package-release.sh 0.23.0 linux-x86_64 dist \
#     target/x86_64-unknown-linux-musl/release/umfula \
#     connectors/snap/target/x86_64-unknown-linux-musl/release/umfula-snap ...
#
# All programs go into one folder: umfula finds its helpers next to itself (src/connectors.rs). The archive also
# has LICENSE, NOTICE, an example config whose data_dir is the folder "data" beside it, and a short README.
set -euo pipefail

[ $# -ge 4 ] || { sed -n '2,13p' "$0" | sed 's/^# \{0,1\}//'; exit 2; }
version=$1 name=$2 out=$3
shift 3
root=$(cd "$(dirname "$0")/.." && pwd)
base="umfula-$version-$name"
mkdir -p "$out"
out=$(cd "$out" && pwd)
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
dir="$stage/$base"
mkdir -p "$dir"

for f in "$@"; do
    [ -f "$f" ] || { echo "missing $f" >&2; exit 1; }
    cp "$f" "$dir/"
    chmod 755 "$dir/$(basename "$f")"
done
cp "$root/LICENSE" "$root/NOTICE" "$dir/"
# The Docker example keeps its data in /data; a plain install keeps it beside the programs.
sed 's|^data_dir = "/data"|data_dir = "data"|' "$root/umfula.example.toml" > "$dir/umfula.example.toml"
grep -q '^data_dir = "data"' "$dir/umfula.example.toml" || { echo "umfula.example.toml: data_dir line not found" >&2; exit 1; }

case $name in
    windows-*) run='umfula.exe' ;;
    *)         run='./umfula' ;;
esac
cat > "$dir/README.txt" <<EOF
umfula $version ($name)

1. Copy umfula.example.toml to umfula.toml and add your cameras under [streams].
2. Run $run from this folder. It reads umfula.toml here and keeps its data in the
   folder data beside it.
3. Open http://localhost:8555/ for the status page; RTSP is on port 8554.

The helper programs next to umfula are optional:
  umfula-snap    snapshots (/snapshot/<stream>.jpg, HomeKit and ONVIF snapshots)
  umfula-matter  Matter cameras
  umfula-conv    video and sound conversion (Linux only; needs libva2 and a VA-API driver)

Full guide, including running it as a service:
https://github.com/Small6oy/umfula/blob/main/docs/setup.md
EOF

cd "$stage"
case $name in
    windows-*)
        archive="$base.zip"
        rm -f "$out/$archive"
        if command -v 7z >/dev/null; then 7z a -tzip -bso0 "$out/$archive" "$base" ; else zip -qr "$out/$archive" "$base"; fi
        ;;
    *)
        archive="$base.tar.gz"
        tar -czf "$out/$archive" "$base"
        ;;
esac
cd "$out"
if command -v sha256sum >/dev/null; then sha256sum "$archive" > "$archive.sha256"; else shasum -a 256 "$archive" > "$archive.sha256"; fi
echo "$out/$archive"
