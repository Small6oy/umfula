// Shared by the design previews under /designs/: polls /api/streams, works out
// rates and builds one model (devices -> streams -> links -> sinks).
'use strict';
const UM = (() => {
  const esc = s => String(s ?? '').replace(/[&<>"']/g, c => ({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}[c]));
  const fmtRate = b => b == null ? '…' : b >= 1e6 ? (b/1e6).toFixed(2) + ' Mbit/s' : b >= 1e3 ? Math.round(b/1e3) + ' kbit/s' : Math.round(b) + ' bit/s';
  const fmtSize = b => b >= 1e9 ? (b/1e9).toFixed(2) + ' GB' : b >= 1e6 ? (b/1e6).toFixed(1) + ' MB' : Math.round(b/1e3) + ' kB';
  const fmtDur = s => s == null ? '–' : s >= 86400 ? Math.floor(s/86400) + ' d ' + Math.floor(s%86400/3600) + ' h' : s >= 3600 ? Math.floor(s/3600) + ' h ' + Math.floor(s%3600/60) + ' min' : s >= 60 ? Math.floor(s/60) + ' min ' + (s%60) + ' s' : s + ' s';
  const STATE = { live: 'Live', idle: 'Idle', connecting: 'Connecting', retrying: 'Retrying' };
  // Categorical slots in fixed order (light, dark): one per source device.
  const PAL = [['#2a78d6','#3987e5'],['#eb6834','#d95926'],['#1baf7a','#199e70'],['#eda100','#c98500'],['#e87ba4','#d55181'],['#008300','#0ca30c'],['#6250d6','#9085e9'],['#e34948','#e66767']];
  const darkMq = matchMedia('(prefers-color-scheme: dark)');
  const slot = i => PAL[i % PAL.length][darkMq.matches ? 1 : 0];

  const prev = new Map(), hist = new Map(), HIST = 60;
  function rate(key, bytes, t) {
    const p = prev.get(key);
    // Too close to the last sample to measure: keep the last rate.
    if (p && bytes >= p.bytes && t - p.t < 900 && t >= p.t) return p.r;
    const r = !p || t <= p.t || bytes < p.bytes ? null : (bytes - p.bytes) * 8 / ((t - p.t) / 1000);
    prev.set(key, { bytes, t, r });
    return r;
  }
  function push(key, a, b) {
    let h = hist.get(key);
    if (!h) hist.set(key, h = []);
    h.push({ a: a || 0, b: b || 0 });
    if (h.length > HIST) h.shift();
  }
  const KNOWN = { Lavf: 'ffmpeg', LIVE555: 'VLC', gortsplib: 'gortsplib' };
  function program(ua) {
    const m = /^([A-Za-z][A-Za-z0-9_-]*)/.exec(ua || '');
    const n = m ? m[1].replace(/\d+$/, '') : '';
    return KNOWN[n] || n || 'Unknown player';
  }
  const codec = t => { const n = t.split('/')[0]; return /mpeg4-generic/i.test(n) ? 'AAC' : n.toUpperCase(); };
  const sum = (xs, f) => xs.reduce((n, x) => n + (f(x) || 0), 0);

  function build(d) {
    const t = d.uptime_ms;
    const cams = new Map(d.cameras.map(c => [c.instance, c]));
    const devices = new Map(), sinks = new Map(), links = [];
    const outLabel = Object.fromEntries(d.outputs.map(o => [o.id, o.label]));
    const added = d.clients || [];
    for (const a of added) {
      const st = a[a.output] || {};
      const status = a.output === 'rtsp' ? (a.address || 'any address')
        : st.last_error && !st.running ? 'stopped'
        : st.commissioned === false || st.paired === false ? 'waiting to be paired' : 'ready';
      sinks.set('a:' + a.id, { key: 'a:' + a.id, name: a.name, sub: status, output: a.output, added: a, links: [], conns: 0, rate: null });
    }
    const streams = d.streams.map(s => {
      const cam = s.camera || s.linked_camera;
      const dk = cam ? 'cam:' + cam : 'host:' + s.source_host;
      let dev = devices.get(dk);
      if (!dev) {
        const c = cams.get(cam);
        devices.set(dk, dev = cam
          ? { key: dk, kind: 'camera', name: cam, sub: c ? (c.product || '').split('_').slice(0, 3).join(' ') : 'camera', cam: c, streams: [] }
          : { key: dk, kind: 'rtsp', name: d.labels[s.source_host] || s.source_host, sub: 'RTSP source', streams: [] });
      }
      const st = { ...s, dev, in: rate('s:' + s.name, s.bytes, t), out: null, links: [] };
      dev.streams.push(st);
      const byKey = new Map();
      for (const c of s.client_list) {
        const r = rate('c:' + s.name + ':' + c.id, c.bytes, t);
        const a = added.find(a => (c.user_agent || '').includes(a.name) || (a.output === 'rtsp' && a.address && a.address === c.ip && a.stream === s.name));
        const prog = program(c.user_agent);
        const sk = a ? 'a:' + a.id : c.ip + '|' + prog;
        let sink = sinks.get(sk);
        if (!sink) sinks.set(sk, sink = { key: sk, name: prog, sub: c.ip, ua: c.user_agent, output: 'rtsp', links: [], conns: 0, rate: null });
        let l = byKey.get(sk);
        if (!l) { byKey.set(sk, l = { stream: st, sink, rate: null, conns: 0, bytes: 0, dropped: 0 }); links.push(l); st.links.push(l); sink.links.push(l); }
        l.conns++; l.bytes += c.bytes; l.dropped += c.dropped; sink.conns++;
        if (r != null) { l.rate = (l.rate || 0) + r; st.out = (st.out || 0) + r; sink.rate = (sink.rate || 0) + r; }
      }
      push('s:' + s.name, st.in, st.out);
      return st;
    });
    // An added client with nobody connected still shows where it would attach.
    for (const a of added) {
      const sink = sinks.get('a:' + a.id), st = streams.find(s => s.name === a.stream);
      if (st && !sink.links.some(l => l.stream === st)) {
        const l = { stream: st, sink, rate: 0, conns: 0, bytes: 0, dropped: 0 };
        links.push(l); st.links.push(l); sink.links.push(l);
      }
    }
    for (const c of d.cameras) {
      if (!c.streams.length && !c.linked.length) devices.set('cam:' + c.instance, { key: 'cam:' + c.instance, kind: 'found', name: c.instance, sub: 'found on the network, not adopted', cam: c, streams: [] });
    }
    const devs = [...devices.values()].sort((a, b) => a.name.localeCompare(b.name));
    devs.forEach((dv, i) => dv.color = slot(i));
    const sinkList = [...sinks.values()];
    for (const k of sinkList) { k.label = outLabel[k.output] || k.output; push('k:' + k.key, k.rate, 0); }
    const tin = streams.some(s => s.in != null) ? sum(streams, s => s.in) : null;
    const tout = links.some(l => l.rate != null) ? sum(links, l => l.rate) : null;
    push('total', tin, tout);
    return { d, devices: devs, streams, sinks: sinkList, links, tin, tout, outputs: d.outputs,
      conns: sum(streams, s => s.clients), live: streams.filter(s => s.state === 'live').length,
      dropped: sum(streams, s => s.dropped) + sum(links, l => l.dropped) };
  }

  // A small line chart of a key's history: `a` (in) and, with two = true, `b` (out).
  function chart(key, w, h, two = true, color) {
    const hs = hist.get(key) || [];
    const max = Math.max(1, ...hs.map(p => Math.max(p.a, two ? p.b : 0)));
    const x = i => (HIST - hs.length + i) * (w / (HIST - 1)), y = v => h - 2 - v / max * (h - 5);
    const line = f => hs.map((p, i) => (i ? 'L' : 'M') + x(i).toFixed(1) + ' ' + y(f(p)).toFixed(1)).join('');
    return `<svg width="${w}" height="${h}" viewBox="0 0 ${w} ${h}" preserveAspectRatio="none" role="img" aria-label="last two minutes, peak ${fmtRate(max)}">` +
      `<line x1="0" x2="${w}" y1="${h - 1}" y2="${h - 1}" stroke="var(--line)"/>` +
      (hs.length > 1 ? (two ? `<path d="${line(p => p.b)}" fill="none" stroke="var(--out)" stroke-width="2" stroke-linejoin="round" vector-effect="non-scaling-stroke"/>` : '') +
        `<path d="${line(p => p.a)}" fill="none" stroke="${color || 'var(--in)'}" stroke-width="2" stroke-linejoin="round" vector-effect="non-scaling-stroke"/>` : '') + '</svg>';
  }
  const peak = key => Math.max(0, ...(hist.get(key) || []).map(p => Math.max(p.a, p.b)));

  // ---- page chrome
  const PAGES = [['/', 'Current'], ['/designs/a', 'A · River'], ['/designs/b', 'B · Map plus'], ['/designs/c', 'C · Topology']];
  function header(active) {
    const h = document.createElement('header');
    h.className = 'um';
    h.innerHTML = `<img src="/logo.svg" alt=""><b>umfula</b><span class="muted" id="um-ver"></span>` +
      `<nav>${PAGES.map(([u, n]) => `<a href="${u}"${u === active ? ' class="on"' : ''}>${n}</a>`).join('')}</nav>` +
      `<span class="note">Design preview: live data, read-only. Adding and editing stay on Current.</span>`;
    document.body.prepend(h);
    document.body.insertAdjacentHTML('beforeend', '<aside id="um-panel" hidden></aside><div id="um-tip" hidden></div>');
    document.addEventListener('keydown', e => { if (e.key === 'Escape') panel(null); });
  }
  let panelFn = null;
  function panel(fn) {
    panelFn = fn;
    const p = document.getElementById('um-panel');
    if (!fn) { p.hidden = true; return; }
    const html = fn();
    if (html == null) { p.hidden = true; panelFn = null; return; }
    p.innerHTML = '<button class="x" aria-label="Close">×</button>' + html;
    p.hidden = false;
    p.querySelector('.x').onclick = () => panel(null);
  }
  function tip(html, ev) {
    const t = document.getElementById('um-tip');
    if (!html) { t.hidden = true; return; }
    t.innerHTML = html; t.hidden = false;
    const r = t.getBoundingClientRect();
    t.style.left = Math.min(ev.clientX + 14, innerWidth - r.width - 8) + 'px';
    t.style.top = Math.min(ev.clientY + 14, innerHeight - r.height - 8) + 'px';
  }
  const legendIO = '<div class="legend"><span><i style="background:var(--in)"></i>in from the source</span><span><i style="background:var(--out)"></i>out to clients</span></div>';

  // ---- details, the same in every design
  let model = null;
  const streamDetail = name => () => {
    const s = model.streams.find(s => s.name === name);
    if (!s) return null;
    return `<h2><span class="chip" style="background:${s.dev.color}"></span>${esc(s.name)}</h2>` +
      `<div class="t2"><span class="dot ${s.state}"></span> ${STATE[s.state]}${s.live_secs != null ? ' for ' + fmtDur(s.live_secs) : ''} · from ${esc(s.dev.name)}</div>` +
      (s.last_error ? `<div style="color:var(--critical);margin-top:6px">${esc(s.last_error)}</div>` : '') +
      `<dl><dt>In</dt><dd class="num">${fmtRate(s.in)}</dd><dt>Out</dt><dd class="num">${fmtRate(s.out)} to ${s.clients} connection${s.clients === 1 ? '' : 's'}</dd>` +
      `<dt>Tracks</dt><dd>${esc(s.tracks.map(codec).join(' + ') || '–')}</dd><dt>Source</dt><dd><code>${esc(s.source)}</code></dd>` +
      `<dt>Play URL</dt><dd><code>rtsp://${esc(location.hostname)}:${model.d.rtsp_port}/${esc(s.name)}</code></dd></dl>` +
      chart('s:' + s.name, 346, 90) + `<div style="display:flex;justify-content:space-between;margin-top:4px">${legendIO}<span class="muted" style="font-size:12px">peak ${fmtRate(peak('s:' + s.name))}</span></div>` +
      (s.links.length ? `<table><tr><th>Client</th><th>Rate</th></tr>${s.links.map(l => `<tr><td>${esc(l.sink.name)} <span class="muted">${esc(l.sink.sub)}${l.conns > 1 ? ' · ' + l.conns + ' connections' : ''}</span></td><td class="num">${fmtRate(l.rate)}</td></tr>`).join('')}</table>` : '<p class="muted">Nobody is watching this stream.</p>') +
      `<a class="open" href="/#stream=${encodeURIComponent(s.name)}">Edit on the current page</a>`;
  };
  const sinkDetail = key => () => {
    const k = model.sinks.find(k => k.key === key);
    if (!k) return null;
    return `<h2>${esc(k.name)}</h2><div class="t2">${esc(k.label)} · ${esc(k.sub)}</div>` +
      `<dl><dt>Receiving</dt><dd class="num">${fmtRate(k.rate)}</dd><dt>Connections</dt><dd>${k.conns}</dd>${k.ua ? `<dt>Program</dt><dd>${esc(k.ua)}</dd>` : ''}</dl>` +
      chart('k:' + k.key, 346, 90, false, 'var(--out)') +
      `<table><tr><th>Stream</th><th>Rate</th></tr>${k.links.map(l => `<tr><td><span class="chip" style="background:${l.stream.dev.color}"></span> ${esc(l.stream.name)}${l.dropped ? ` <span class="muted">· ${l.dropped} dropped</span>` : ''}</td><td class="num">${l.conns ? fmtRate(l.rate) : 'not connected'}</td></tr>`).join('')}</table>`;
  };
  const deviceDetail = key => () => {
    const v = model.devices.find(v => v.key === key);
    if (!v) return null;
    const c = v.cam;
    return `<h2><span class="chip" style="background:${v.color}"></span>${esc(v.name)}</h2><div class="t2">${esc(v.sub)}</div>` +
      (c ? `<dl><dt>Address</dt><dd>${esc(c.ip)}</dd><dt>Firmware</dt><dd>${esc(c.version || '–')}</dd><dt>Streamer</dt><dd>${esc(c.streamer || '–')}</dd><dt>RTSP</dt><dd>${esc(c.rtsp)}</dd></dl>` : '') +
      (v.streams.length ? `<table><tr><th>Stream</th><th>In</th></tr>${v.streams.map(s => `<tr><td><span class="dot ${s.state}"></span> ${esc(s.name)}</td><td class="num">${s.state === 'idle' ? 'Idle' : fmtRate(s.in)}</td></tr>`).join('')}</table>` : '') +
      `<a class="open" href="/#device=${encodeURIComponent(v.key)}">${v.kind === 'found' ? 'Adopt on the current page' : 'Open on the current page'}</a>`;
  };

  // What deserves a look: [icon, colour, text, data attribute].
  function attention(m) {
    const att = [];
    for (const s of m.streams) {
      if (s.state === 'retrying' || s.last_error) att.push(['!', 'var(--critical)', `${esc(s.name)}: ${esc(s.last_error || 'reconnecting')}`, `data-s="${esc(s.name)}"`]);
      if (s.dropped) att.push(['!', 'var(--warning)', `${esc(s.name)}: ${s.dropped} frames lost by slow clients`, `data-s="${esc(s.name)}"`]);
    }
    for (const k of m.sinks) {
      const st = k.added && k.added[k.added.output];
      if (!st) continue;
      if (st.running === false) att.push(['!', 'var(--critical)', `${esc(k.name)}: its ${esc(k.label)} process is not running`, `data-k="${esc(k.key)}"`]);
      else if (st.restarts) att.push(['!', 'var(--warning)', `${esc(k.name)}: restarted ${st.restarts} time${st.restarts === 1 ? '' : 's'}`, `data-k="${esc(k.key)}"`]);
      if (st.commissioned === false || st.paired === false) att.push(['i', 'var(--in)', `${esc(k.name)}: waiting to be paired`, `data-k="${esc(k.key)}"`]);
    }
    for (const v of m.devices) if (v.kind === 'found') att.push(['i', 'var(--in)', `${esc(v.name)} was found on the network and is not adopted`, `data-dev="${esc(v.key)}"`]);
    for (const e of [m.d.discovery.error, m.d.discovery.onvif_error]) if (e) att.push(['!', 'var(--warning)', 'Discovery: ' + esc(e), '']);
    return att;
  }

  function start(active, render) {
    header(active);
    let busy = false;
    async function poll() {
      if (busy || document.hidden) return;
      busy = true;
      try {
        const d = await (await fetch('/api/streams', { cache: 'no-store' })).json();
        model = build(d);
        document.getElementById('um-ver').textContent = 'v' + d.version;
        render(model);
        if (panelFn) panel(panelFn);
      } catch (e) { console.error(e); }
      busy = false;
    }
    poll(); setTimeout(poll, 1000); setInterval(poll, 2000);
    document.addEventListener('visibilitychange', poll);
    let rt; addEventListener('resize', () => { clearTimeout(rt); rt = setTimeout(() => model && render(model), 120); });
    darkMq.addEventListener('change', poll);
  }
  return { start, attention, codec, esc, fmtRate, fmtSize, fmtDur, STATE, chart, peak, panel, tip, legendIO, streamDetail, sinkDetail, deviceDetail, sum };
})();
