#!/bin/sh
# Builds the runtime file tree of the umfula image in <out>: umfula and its helper programs are already in it, and
# this adds only what they load (ldd), the Intel and AMD VA-API drivers umfula-conv opens, CA certificates, a user for
# uid 65532 and a static busybox for `docker exec` debugging. The image is this tree on scratch: no apt, no perl,
# no coreutils.   runtime-rootfs.sh <out>      (runs in ubuntu:24.04 with the runtime packages installed)
set -eu
out=$1
arch=$(uname -m)-linux-gnu   # x86_64 or aarch64

# Merged /usr like Ubuntu, so the loader's paths (/lib64/ld-linux-x86-64.so.2, /lib/<arch>) are the same.
mkdir -p "$out/usr/lib/$arch" "$out/usr/lib64" "$out/usr/bin" "$out/etc" "$out/tmp"
ln -sfn usr/lib "$out/lib"; ln -sfn usr/lib64 "$out/lib64"; ln -sfn usr/bin "$out/bin"; ln -sfn usr/bin "$out/sbin"
chmod 1777 "$out/tmp"

# The GPU driver is opened by libva at run time, so ldd of the programs does not show it.
mkdir -p "$out/usr/lib/$arch/dri"
# (The image has them for x86-64 only; the directory stays so the lookup below always has something to search.)
# iHD is Intel's (Ubuntu package), radeonsi is Mesa's for AMD (built without LLVM by tools/build-mesa.sh).
for d in iHD radeonsi; do
	[ ! -e "/usr/lib/$arch/dri/${d}_drv_video.so" ] || cp -L "/usr/lib/$arch/dri/${d}_drv_video.so" "$out/usr/lib/$arch/dri/"
done

# libdrm's table of AMD GPU names, which Mesa reads at start (without it: a harmless error on stderr).
[ ! -e /usr/share/libdrm/amdgpu.ids ] || cp -a --parents /usr/share/libdrm/amdgpu.ids "$out"
# Mesa's per-driver defaults (drirc).
[ ! -d /usr/share/drirc.d ] || cp -a --parents /usr/share/drirc.d "$out"

# Everything the programs and the driver link, followed to the real files.
progs=$(find "$out/usr/local" "$out/usr/lib/$arch/dri" -type f -perm -u+x -o -type f -name '*.so*' | sort -u)
# A program built elsewhere may want a library the packages do not have: fail the build, not the camera. (The check
# runs outside any pipe or $(...): an exit in there would only end the subshell and the build would go on.)
missing=0
for f in $progs; do
	file -b "$f" 2>/dev/null | grep -q '^ELF' || continue
	if ldd "$f" | grep -q 'not found'; then echo "$f:" >&2; ldd "$f" | grep 'not found' >&2; missing=1; fi
done
[ "$missing" = 0 ] || { echo "runtime-rootfs.sh: libraries missing, install their packages in the rootfs stage" >&2; exit 1; }
libs=$(for f in $progs; do
	file -b "$f" 2>/dev/null | grep -q '^ELF' || continue
	ldd "$f" | awk '$2 == "=>" && $3 ~ /^\// { print $3 } $1 ~ /^\// { print $1 }'
done | sort -u)
for l in $libs; do
	dest="$out$(dirname "$l")/$(basename "$l")"
	mkdir -p "$(dirname "$dest")"
	cp -L "$l" "$dest"
done

# The licence texts of every package whose files are now in the image (and of busybox and the CA bundle, copied
# below; the bundle is generated, so ca-certificates is named by hand): /usr/share/doc/<package>/copyright, where
# Debian/Ubuntu keep them. A file that has no package or no copyright file is reported, not fatal. Libraries built
# from source (build-mesa.sh) bring their own licences in /usr/share/doc/umfula/ and are listed in
# source-built.txt, so they are skipped here. (dpkg -S also prints "diversion by <pkg> from: <path>" lines.)
built=/usr/share/doc/umfula/source-built.txt
[ -r "$built" ] || built=/dev/null
owner() { dpkg -S "$1" 2>/dev/null | grep -v '^diversion ' | head -n1 | cut -d: -f1; }
pkgs=$( { for l in $libs "/usr/lib/$arch/dri/iHD_drv_video.so" "/usr/lib/$arch/dri/radeonsi_drv_video.so" /bin/busybox; do
	[ -e "$l" ] || continue
	! grep -qxF -e "$l" -e "$(readlink -f "$l")" "$built" || continue
	p=$(owner "$l")
	[ -n "$p" ] || p=$(owner "$(readlink -f "$l")")
	[ -n "$p" ] || echo "runtime-rootfs.sh: no package owns $l (no licence file for it)" >&2
	echo "$p"
done; echo ca-certificates; } | sort -u | grep -v '^$' || true)
for p in $pkgs; do
	if [ -r "/usr/share/doc/$p/copyright" ]; then
		mkdir -p "$out/usr/share/doc/$p"
		cp -L "/usr/share/doc/$p/copyright" "$out/usr/share/doc/$p/copyright"
	else
		echo "runtime-rootfs.sh: no /usr/share/doc/$p/copyright" >&2
	fi
done

# CA certificates (curl and OpenSSL look in /etc/ssl/certs) and OpenSSL's own directory (cert.pem, openssl.cnf).
mkdir -p "$out/etc/ssl/certs"
cp -L /etc/ssl/certs/ca-certificates.crt "$out/etc/ssl/certs/"
cp -a --parents /usr/lib/ssl "$out"

# The users the image knows: root and the uid it runs as.
printf 'root:x:0:0:root:/root:/bin/sh\nnonroot:x:65532:65532:nonroot:/nonexistent:/usr/sbin/nologin\n' > "$out/etc/passwd"
printf 'root:x:0:\nnonroot:x:65532:\n' > "$out/etc/group"

# Busybox for looking around with docker exec (sh, ls, cat, ps ...). Nothing in umfula runs a shell.
cp /bin/busybox "$out/usr/bin/busybox"
for a in $("$out/usr/bin/busybox" --list); do [ -e "$out/usr/bin/$a" ] || ln -s busybox "$out/usr/bin/$a"; done

# A loader cache, so libraries are found without searching.
cp -a /etc/ld.so.conf /etc/ld.so.conf.d "$out/etc/"
ldconfig -r "$out"
du -sh "$out"
