# HomeKit test controller

`hapctl.py` plays the part of an Apple Home controller against a HomeKit client of umfula, so the HomeKit output (`src/homekit`) can be tested without an iPhone. It is built on [aiohomekit](https://github.com/Jc2k/aiohomekit), the HomeKit controller Home Assistant uses, so pairing and the encrypted protocol are checked against an implementation that is not ours. Media is checked with FFmpeg.

```sh
docker build -t hap-test tools/hap-test
run() { docker run --rm --network host -v "$PWD/hap-state":/work/state hap-test "$@"; }   # host network: mDNS

run pair   "Front door" 123-45-678      # the client's name and setup code from the page
run dump   "Front door"                 # /accessories as JSON
run get    "Front door" 1.5 1.49        # read characteristics (aid.iid)
run put    "Front door" 1.55=0
run stream "Front door" 48 1280 720 2000 10   # live view on service 48 for 10 s; an optional last argument is this machine's address (default: found, or HAPCTL_ADDR)
HAPCTL_TALK=1 run stream "Front door" 48 1280 720 2000 10   # the same, talking (Opus silence; pass -e HAPCTL_TALK=1 to docker)
run record "Front door" 25              # HomeKit Secure Video: switch recording on, fetch a recording for 25 s
run pairings "Front door"
run unpair "Front door"
```

What the two media tests check:

- **stream** writes Setup Endpoints and Selected RTP Stream Configuration as Home does, then receives the SRTP itself. Every packet's authentication tag is checked and the payload decrypted (the script's own RFC 3711 code); the H.264 is rebuilt and counted with FFprobe. The same packets are passed on untouched to FFmpeg, which decrypts them with its own SRTP code and decodes the video. Sound (Opus) is checked the same way: tags, the RTP time step (320 per 20 ms: HomeKit counts Opus time at 16 kHz), and a decode of the packets with FFmpeg. It answers with a packet every 2 s so the camera sees a live controller.
- **record** switches recording on with timed writes, selects a recording configuration, sets up a HomeKit Data Stream (its own key derivation, framing and OPACK code), asks for a recording and writes what arrives to `recording.mp4`. It checks the order of the segments and reads the file with FFprobe. Motion is not needed: the script asks for the recording itself, as Home does when it sees motion.

The pairing is kept in the state folder, so later commands reuse it. The script finds the camera by its device ID once paired, so a changed name does not matter.

The script was first run against the earlier HomeKit connector (rhkd, built on Apple's HomeKit ADK), which is known to work with Apple devices, and gives the same results there.
