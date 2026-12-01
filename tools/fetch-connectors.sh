#!/bin/sh
# Copies the HomeKit connector (rhkd + hap-setupgen, built for umfula) into connectors/bin/ for the image.
#   tools/fetch-connectors.sh ~/rhkd-umfula
set -eu
src=${1:?usage: $0 <thingino-homekit checkout with build/out-umfula>}
cd "$(dirname "$0")/.."
mkdir -p connectors/bin
for f in rhkd hap-setupgen; do
	install -m 0755 "$src/build/out-umfula/$f" connectors/bin/$f
done
ls -l connectors/bin
