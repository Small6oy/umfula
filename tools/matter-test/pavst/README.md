# Push-AV and TLS certification tests for umfula-matter

The connectedhomeip Python tests (src/python_testing in an SDK checkout, here `~/matter/chip` on .5) run against
`umfula-matter` in the SDK build image, with `fake_media.py` standing in for umfula's media socket (captured frames,
Opus silence, and `MOTION`: on for 3 s every 15 s). Nothing reaches the cameras or the LAN.

Setup (once): the SDK Python env `~/matter/chip/out/pyenv` (`scripts/build_python.sh -m minimal -b false -i out/pyenv`
in chip-build:222), an IPv6 Docker network (`docker network create --ipv6 --subnet fd5a:7e57:a7e5::/64 pavst-net`), this
folder copied to /tmp/snapwork (mounted as /w) with captured frames in `frames/entrance-cam.bin`, the connector binary in
`bins/`.

```sh
# one test; --endpoint 1 for Push AV, 0 for the TLS clusters
docker run --rm --network pavst-net -e TEST=TC_PAVSTI_1_1 -e "TEST_ARGS=--endpoint 1" -v ~/matter/chip:/chip \
  -v /tmp/snapwork:/w ghcr.io/project-chip/chip-build:222 bash /w/tc_run_rs.sh /w/bins/umfula-matter <label>
# a list, results in batch2-rs.txt
./batch2_rs.sh umfula-matter TC_PAVSTI_1_1 TC_PAVSTI_1_2 TC_UMFULA_MOTION TC_TLSCERT_2_1 ...
# TC_PAVSTI_1_1 recording 15 s after the trigger, uploads kept in pavst-<label>/server
HOLD=15 ... bash /w/pavst_run_rs.sh /w/bins/umfula-matter <label>
```

Zone tests (TC_PAVST_2_3, 2_11-2_13, 2_15, TC_ZONEMGMT_*) send motion in a zone through the app pipe
(`{"Name": "ZoneTriggered", "ZoneId": n}`), which the connector reads when started with `--app-pipe` (umfula never
gives it). `batch2_rs.sh` passes each test's own `--timeout` from its header (TC_PAVST_2_13 needs 300 s).

`TC_UMFULA_MOTION.py` is TC_PAVSTI_1_1 with a Motion trigger (time control 8/4/20/2 s) that waits for the fake motion
instead of a manual trigger and expects a Motion PushTransportBegin. Run only one test container at a time: two
devices with the same discriminator on one network confuse commissioning.
