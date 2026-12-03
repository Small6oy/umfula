// Live view of a Matter camera through a matter.js Matter Server, in headless Chrome (as Home Assistant's frontend does).
// node matterlive.js <chrome> <ws url> <node> <endpoint> <seconds> [audio 0|1|2]  (2 = also talk: a silent microphone track)
const { chromium } = require('playwright-core');
(async () => {
  const [exe, url, node, ep, secs, audio] = process.argv.slice(2);
  const b = await chromium.launch({ executablePath: exe, args: ['--autoplay-policy=no-user-gesture-required'] });
  const p = await b.newPage();
  p.on('console', m => console.log('page:', m.text()));
  const r = await p.evaluate(async ({ url, node, ep, secs, audio }) => {
    const log = [];
    const ws = new WebSocket(url);
    await new Promise((ok, no) => { ws.onopen = ok; ws.onerror = no; });
    const pending = new Map();
    const pc = new RTCPeerConnection();
    pc.addTransceiver('video', { direction: 'recvonly' });
    if (audio === '1') pc.addTransceiver('audio', { direction: 'recvonly' });
    if (audio === '2') {
      // Talk: a silent track from WebAudio (an oscillator at gain 0), sent and received on one audio m-line.
      const ac = new AudioContext(); const osc = ac.createOscillator(); const g = ac.createGain(); g.gain.value = 0;
      const dst = ac.createMediaStreamDestination(); osc.connect(g).connect(dst); osc.start();
      pc.addTransceiver(dst.stream.getAudioTracks()[0], { direction: 'sendrecv' });
    }
    ws.onmessage = async ev => {
      const m = JSON.parse(ev.data);
      if (m.event === 'webrtc_callback') {
        const d = m.data, inner = d.data || {};
        log.push('callback ' + d.event_type);
        if (d.event_type === 'answer') { window.__answer = inner.sdp; await pc.setRemoteDescription({ type: 'answer', sdp: inner.sdp }); }
        for (const c of inner.ice_candidates || []) await pc.addIceCandidate({ candidate: c.candidate, sdpMid: c.sdpMid ?? '0', sdpMLineIndex: c.sdpMLineIndex ?? 0 });
      } else if (m.message_id && pending.has(m.message_id)) { pending.get(m.message_id)(m); pending.delete(m.message_id); }
      else if (m.event && m.event.startsWith('camera')) log.push('event ' + m.event);
    };
    const call = (command, args) => new Promise(ok => { const id = command + Math.random(); pending.set(id, ok); ws.send(JSON.stringify({ message_id: id, command, args })); });
    await pc.setLocalDescription(await pc.createOffer());
    await new Promise(ok => { if (pc.iceGatheringState === 'complete') ok(); pc.onicegatheringstatechange = () => pc.iceGatheringState === 'complete' && ok(); setTimeout(ok, 3000); });
    const t0 = performance.now();
    const start = await call('camera_start_stream', { node_id: +node, endpoint_id: +ep, stream_usage: 'LiveView', sdp: pc.localDescription.sdp, ...(audio === '2' ? { talkback: true } : {}) });
    log.push('start ' + JSON.stringify(start.result || start).slice(0, 200));
    let first = null;
    const until = performance.now() + secs * 1000;
    while (performance.now() < until) {
      await new Promise(ok => setTimeout(ok, 250));
      const st = await pc.getStats();
      st.forEach(s => { if (s.type === 'inbound-rtp' && s.kind === 'video' && s.framesDecoded > 0 && first === null) first = ((performance.now() - t0) / 1000).toFixed(2); });
    }
    const out = { ice: pc.iceConnectionState, conn: pc.connectionState, first_frame_s: first };
    out.dirs = { offer: (pc.localDescription.sdp.match(/a=(sendrecv|recvonly|sendonly|inactive)/g) || []).join(' '), answer: ((window.__answer || '').match(/a=(sendrecv|recvonly|sendonly|inactive)/g) || []).join(' ') };
    (await pc.getStats()).forEach(s => { if (s.type === 'outbound-rtp') out['sent_' + s.kind] = { packets: s.packetsSent }; if (s.type === 'inbound-rtp') out[s.kind] = { packets: s.packetsReceived, lost: s.packetsLost, framesDecoded: s.framesDecoded, framesDropped: s.framesDropped, w: s.frameWidth, h: s.frameHeight, fps: s.framesPerSecond, keyFrames: s.keyFramesDecoded }; });
    const sid = (start.result || {}).webrtc_session_id;
    if (sid !== undefined) await call('camera_stop_stream', { node_id: +node, endpoint_id: +ep, webrtc_session_id: sid });
    ws.close(); pc.close();
    return { log, out };
  }, { url, node, ep, secs: +secs, audio: audio || '0' });
  console.log(JSON.stringify(r, null, 1));
  await b.close();
})();
