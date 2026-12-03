#!/bin/bash
# End-to-end push-AV test of umfula's Matter connector: TC_PAVSTI_1_1 (CMAF Interface-2 DASH ingest, manual trigger)
# with the SDK push server, the connector fed by fake_media.py over its umfula media socket. Runs in chip-build:222
# on Docker's default network (nothing reaches the LAN).
#   pavst_run.sh <camera-app binary> <label>
set -u
app=$1
label=$2
out=/w/pavst-$label
rm -rf "$out" /tmp/pavstest /tmp/kvs1 /tmp/admin_storage.json /tmp/pavsti_1_1_fifo
mkdir -p "$out"
cd /chip
export PATH=/chip/out/pyenv/bin:$PATH
apt-get update -qq >/dev/null 2>&1
apt-get install -y -qq --no-install-recommends ffmpeg >/dev/null 2>&1
pip install -q -r src/tools/push_av_server/requirements.txt >/dev/null 2>&1
patch -s -N -d "$(pip show hypercorn | grep 'Location: ' | sed 's/Location: //')" < src/tools/push_av_server/hypercorn.patch >/dev/null 2>&1

python3 /w/fake_media.py /tmp/umfula.sock /w/frames/entrance-cam.bin 2560 1440 20 >"$out/fake_media.log" 2>&1 &
sleep 1
(cd /tmp && UMFULA_SOCK=/tmp/umfula.sock UMFULA_RINGS=main=cam "$app" --discriminator 1234 --passcode 20202021 \
	--KVS /tmp/kvs1 --app-pipe /tmp/pavsti_1_1_fifo >"$out/app.log" 2>&1) &
sleep 4
mkfifo /tmp/pavsti_1_1_fifo 2>/dev/null

# Keep what the server received (it deletes its folder when the test ends).
(while sleep 2; do [ -d /tmp/pavstest ] && cp -r /tmp/pavstest/. "$out/server/" 2>/dev/null; done) &
watcher=$!

test=${TEST_PATH:-src/python_testing/${TEST:-TC_PAVSTI_1_1}.py}
if [ "${HOLD:-0}" -gt 0 ]; then
	# Copy of the test that records for HOLD seconds after the trigger (the playback prompts are skipped when run
	# unattended, which would stop the recording 10 ms after it starts).
	sed -e "1a import asyncio" -e "s/^        self.step(20)$/        self.step(20)\n        await asyncio.sleep(${HOLD})  # umfula: let the recorder write and upload segments/" \
		src/python_testing/TC_PAVSTI_1_1.py > /tmp/TC_PAVSTI_1_1_hold.py
	grep -c "umfula: let the recorder" /tmp/TC_PAVSTI_1_1_hold.py
	test=/tmp/TC_PAVSTI_1_1_hold.py
	export PYTHONPATH=/chip/src/python_testing
fi
timeout 600 python3 $test \
	--storage-path /tmp/admin_storage.json \
	--string-arg th_server_app_path:/chip/src/tools/push_av_server/src/server.py \
	--string-arg host_ip:127.0.0.1 \
	--commissioning-method on-network --discriminator 1234 --passcode 20202021 \
	--PICS src/app/tests/suites/certification/ci-pics-values \
	--app-pipe /tmp/pavsti_1_1_fifo ${TEST_ARGS:-} >"$out/test.log" 2>&1
echo "test exit: $?" | tee -a "$out/test.log"
sleep 3
kill $watcher 2>/dev/null
pkill -f umfula-matter
pkill -f fake_media.py
grep -E "Final result|PASS|FAIL|Step|step [0-9]+|Error|error" "$out/test.log" | grep -v "^\s*$" | tail -40
echo "--- uploads"
find "$out/server" -type f \( -name "*.init" -o -name "*.m4s" -o -name "*.mpd" \) 2>/dev/null | sort | head -40
