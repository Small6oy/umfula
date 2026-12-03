//! HKSV3 clip uploads: the camera sends its own recordings to iCloud.
//!
//! The hub pulls the recording over the data stream as before and judges each fragment; at the first one
//! worth keeping it writes Buffer Upload Command Start with the NTP time of a fragment, and later Stop. The
//! camera then uploads those fragments as an HLS clip over CMAF to its publishing point, in a folder of its
//! own (`session_<N>/`, N only ever climbs):
//!
//! `index.m3u8` (multivariant, with the sealed start time), `high/index.m3u8` (opening), `high/high.init`,
//! `high/segment_1001.m4s` and on, then `high/index.m3u8` again with every segment and `#EXT-X-ENDLIST`.
//!
//! Every object is an HTTP/2 PUT with the client certificate the hub issued (mutual TLS) and a
//! `HKSV/3.0 ...` User-Agent. The init segment and the media are sealed whole with AES-256-GCM under the
//! clip's content key (`hksv3.rs`); the playlists name the key `hksv3:<id>.key`. Forms from HAP-NodeJS
//! beta-2.4.0 (guides/HKSV3Protocol.md), which were accepted and play in the Home app there.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use tokio::sync::{Notify, watch};
use tracing::{debug, info, warn};

use super::hksv3::{self, ContentKey, Credentials};

/// Recent fragments kept for uploads: the hub's commands can come after its recording has ended.
const KEEP_MS: u64 = 120_000;
const KEEP_BYTES: usize = 48 * 1024 * 1024;
/// A clip with no Stop is finished this long after its recording's last fragment.
const LINGER: Duration = Duration::from_secs(30);
/// HLS target duration, the same in the opening and closing playlists (HAP-NodeJS: prebuffer + 10 s).
const TARGET_DURATION: u32 = 15;
const FIRST_SEGMENT: u32 = 1001;
const PUT_TIMEOUT: Duration = Duration::from_secs(30);

/// One fragment as the hub was sent it (`prft` + `moof` + `mdat`).
#[derive(Clone)]
pub struct Fragment {
    /// The recording it belongs to.
    pub recording: u64,
    pub ntp: u64,
    pub duration_ms: u32,
    pub data: Bytes,
}

/// What a recording looks like, for the playlists.
#[derive(Clone, Default)]
pub struct Rendition {
    pub init: Bytes,
    /// `hvc1.1.6.L120.b0,mp4a.40.2`
    pub codecs: String,
    pub width: u32,
    pub height: u32,
    pub peak_bps: u32,
    pub average_bps: u32,
}

#[derive(Default)]
struct Inner {
    recording: u64,
    renditions: HashMap<u64, Rendition>,
    /// Recordings that ended: no more fragments come for them.
    ended: Vec<u64>,
    fragments: VecDeque<Fragment>,
    bytes: usize,
}

/// The recorder writes here; uploads read.
#[derive(Default)]
pub struct Clips {
    inner: Mutex<Inner>,
    changed: Notify,
}

impl Clips {
    /// A new recording begins with its initialization segment. Returns its number.
    pub fn begin(&self, r: Rendition) -> u64 {
        let mut i = self.inner.lock().unwrap();
        i.recording += 1;
        let n = i.recording;
        i.renditions.insert(n, r);
        // Renditions of recordings whose fragments are all gone.
        let live: Vec<u64> = i.fragments.iter().map(|f| f.recording).collect();
        i.renditions.retain(|k, _| *k == n || live.contains(k));
        drop(i);
        self.changed.notify_waiters();
        n
    }

    pub fn push(&self, f: Fragment) {
        let mut i = self.inner.lock().unwrap();
        i.bytes += f.data.len();
        i.fragments.push_back(f);
        let newest = i.fragments.back().map(|f| f.ntp).unwrap_or(0);
        while let Some(old) = i.fragments.front() {
            let age_ms = (newest.saturating_sub(old.ntp) >> 16) * 1000 / 65_536;
            if age_ms > KEEP_MS || i.bytes > KEEP_BYTES {
                let old = i.fragments.pop_front().unwrap();
                i.bytes -= old.data.len();
            } else {
                break;
            }
        }
        drop(i);
        self.changed.notify_waiters();
    }

    pub fn end(&self, recording: u64) {
        let mut i = self.inner.lock().unwrap();
        i.ended.push(recording);
        if i.ended.len() > 16 {
            i.ended.remove(0);
        }
        drop(i);
        self.changed.notify_waiters();
    }

    /// The fragment a command names: the one starting closest to `ntp` (within a second), newest recording first.
    fn find(&self, ntp: u64) -> Option<Fragment> {
        let i = self.inner.lock().unwrap();
        let near = |f: &&Fragment| f.ntp.abs_diff(ntp) < 1 << 32;
        i.fragments.iter().rev().filter(near).min_by_key(|f| f.ntp.abs_diff(ntp)).cloned()
    }

    /// The fragment after `ntp` in the same recording.
    fn after(&self, recording: u64, ntp: u64) -> Option<Fragment> {
        let i = self.inner.lock().unwrap();
        i.fragments.iter().find(|f| f.recording == recording && f.ntp > ntp).cloned()
    }

    fn rendition(&self, recording: u64) -> Option<Rendition> {
        self.inner.lock().unwrap().renditions.get(&recording).cloned()
    }

    fn ended(&self, recording: u64) -> bool {
        self.inner.lock().unwrap().ended.contains(&recording)
    }
}

/// What a running clip is told about its end.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Stop {
    ntp: u64,
    finalize: bool,
}

/// The uploads of one camera.
pub struct Uploads {
    pub clips: Arc<Clips>,
    running: Mutex<HashMap<u64, watch::Sender<Option<Stop>>>>,
    label: String,
    user_agent: String,
}

impl Uploads {
    pub fn new(label: String) -> Arc<Self> {
        let v = env!("CARGO_PKG_VERSION");
        Arc::new(Self {
            clips: Arc::default(),
            running: Mutex::default(),
            label,
            user_agent: format!("HKSV/3.0 umfula/{v} (umfula; umfula HomeKit camera; {v})"),
        })
    }

    /// Buffer Upload Command Start: upload from the fragment at `start` on, in folder `folder`.
    pub fn start(self: &Arc<Self>, session: u64, start: u64, folder: u64, creds: Credentials) {
        let (tx, rx) = watch::channel(None);
        if let Some(old) = self.running.lock().unwrap().insert(session, tx) {
            let _ = old.send(Some(Stop { ntp: u64::MAX, finalize: true }));
        }
        let me = self.clone();
        tokio::spawn(async move {
            let r = me.clip(session, start, folder, creds, rx).await;
            me.running.lock().unwrap().remove(&session);
            match r {
                Ok((segments, secs)) => info!(client = %me.label, "HKSV3 clip {session} uploaded to session_{folder}: {segments} segment(s), {secs:.1} s"),
                Err(e) => warn!(client = %me.label, "HKSV3 clip {session} (session_{folder}) failed: {e:#}"),
            }
        });
    }

    /// Buffer Upload Command Stop: upload up to `stop`, then close the clip (Finalize) or hold it (Pause).
    pub fn stop(&self, session: u64, stop: u64, finalize: bool) {
        if let Some(tx) = self.running.lock().unwrap().get(&session) {
            let _ = tx.send(Some(Stop { ntp: stop, finalize }));
        } else {
            debug!(client = %self.label, "HKSV3: Stop for clip {session}, which is not running");
        }
    }

    async fn clip(&self, session: u64, start: u64, folder: u64, creds: Credentials, mut stop: watch::Receiver<Option<Stop>>) -> anyhow::Result<(u32, f64)> {
        let key = hksv3::content_key(&creds.camera_key, creds.key_number);
        // The first fragment: the one the command names (it may not have been made yet).
        let first = loop {
            if let Some(f) = self.clips.find(start) {
                break f;
            }
            let wait = self.clips.changed.notified();
            if tokio::time::timeout(Duration::from_secs(20), wait).await.is_err() {
                anyhow::bail!("no fragment near the start the hub named");
            }
        };
        let rendition = self.clips.rendition(first.recording).ok_or_else(|| anyhow::anyhow!("the recording's initialization segment is gone"))?;
        let mut h2 = Http2::connect(&creds, &self.user_agent).await?;
        let dir = format!("session_{folder}/");
        let started = hksv3::from_ntp(first.ntp);
        info!(client = %self.label, "HKSV3 clip {session}: uploading to {}{dir} from {}", h2.base_display(), hksv3::iso8601(started));
        h2.put(&format!("{dir}index.m3u8"), PLAYLIST, multivariant(&key, &rendition, started).into(), None).await?;
        h2.put(&format!("{dir}high/index.m3u8"), PLAYLIST, media_playlist(&key, &[], false).into(), None).await?;
        h2.put(&format!("{dir}high/high.init"), "video/mp4", key.seal(&rendition.init).into(), None).await?;
        let recording = first.recording;
        let mut durations: Vec<f64> = Vec::new();
        let mut next = Some(first);
        let mut last_ntp = 0u64;
        let mut quiet_since = tokio::time::Instant::now();
        let finalize = loop {
            let limit = *stop.borrow();
            match next.take() {
                Some(f) if limit.is_none_or(|s| f.ntp < s.ntp) => {
                    let secs = f.duration_ms as f64 / 1000.0;
                    let name = format!("{dir}high/segment_{}.m4s", FIRST_SEGMENT + durations.len() as u32);
                    h2.put(&name, "video/iso.segment", key.seal(&f.data).into(), Some(("x-extinf-duration", format!("{secs:.6}")))).await?;
                    durations.push(secs);
                    last_ntp = f.ntp;
                    quiet_since = tokio::time::Instant::now();
                    next = self.clips.after(recording, f.ntp);
                    continue;
                }
                // The next fragment is past the stop.
                Some(_) => break limit.is_none_or(|s| s.finalize),
                None => {}
            }
            // Stopped, and every fragment before the stop is up (the hub stops at fragments it already has).
            if let Some(s) = limit {
                break s.finalize;
            }
            if self.clips.ended(recording) && quiet_since.elapsed() > LINGER {
                debug!(client = %self.label, "HKSV3 clip {session}: no Stop came; finishing it");
                break true;
            }
            tokio::select! {
                _ = self.clips.changed.notified() => {}
                r = stop.changed() => if r.is_err() { break true },
                _ = tokio::time::sleep(Duration::from_millis(250)) => {}
            }
            next = self.clips.after(recording, last_ntp);
        };
        if finalize {
            h2.put(&format!("{dir}high/index.m3u8"), PLAYLIST, media_playlist(&key, &durations, true).into(), None).await?;
        }
        Ok((durations.len() as u32, durations.iter().sum()))
    }

}

const PLAYLIST: &str = "application/vnd.apple.mpegurl";

/// The multivariant playlist: the session key, the sealed start time, one rendition.
pub fn multivariant(key: &ContentKey, r: &Rendition, start: std::time::SystemTime) -> String {
    let mut attrs = vec![format!("BANDWIDTH={}", r.peak_bps.max(1)), format!("AVERAGE-BANDWIDTH={}", r.average_bps.max(1))];
    if r.width > 0 && r.height > 0 {
        attrs.push(format!("RESOLUTION={}x{}", r.width, r.height));
    }
    if !r.codecs.is_empty() {
        attrs.push(format!("CODECS=\"{}\"", r.codecs));
    }
    format!(
        "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-INDEPENDENT-SEGMENTS\n#EXT-X-SESSION-KEY:{}\n#EXT-X-SESSION-DATA:DATA-ID=\"com.apple.encrypted-datetime.timestamp\",VALUE=\"{}\"\n\n#EXT-X-STREAM-INF:{}\nhigh/index.m3u8\n",
        key.attributes(),
        key.sealed_start(start),
        attrs.join(",")
    )
}

/// The media playlist: the key line before the map (the init segment is sealed too), then the segments;
/// `#EXT-X-ENDLIST` when the clip is closed.
pub fn media_playlist(key: &ContentKey, durations: &[f64], closed: bool) -> String {
    let mut s = format!(
        "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:{TARGET_DURATION}\n#EXT-X-MEDIA-SEQUENCE:{FIRST_SEGMENT}\n#EXT-X-PLAYLIST-TYPE:EVENT\n#EXT-X-INDEPENDENT-SEGMENTS\n#EXT-X-KEY:{}\n#EXT-X-MAP:URI=\"high.init\"\n",
        key.attributes()
    );
    for (i, d) in durations.iter().enumerate() {
        s.push_str(&format!("#EXTINF:{d:.6},\nsegment_{}.m4s\n", FIRST_SEGMENT + i as u32));
    }
    if closed {
        s.push_str("#EXT-X-ENDLIST\n");
    }
    s
}

/// The RFC 6381 name of an H.265 stream (ISO/IEC 14496-15 annex E) from its SPS profile_tier_level.
pub fn hvc1_codec(ptl: &[u8; 12]) -> String {
    let space = ["", "A", "B", "C"][(ptl[0] >> 6) as usize];
    let tier = if ptl[0] & 0x20 != 0 { 'H' } else { 'L' };
    let profile = ptl[0] & 0x1f;
    let compat = u32::from_be_bytes(ptl[1..5].try_into().unwrap()).reverse_bits();
    let mut constraints: Vec<u8> = ptl[5..11].to_vec();
    while constraints.last() == Some(&0) {
        constraints.pop();
    }
    let mut s = format!("hvc1.{space}{profile}.{compat:X}.{tier}{}", ptl[11]);
    for c in constraints {
        s.push_str(&format!(".{c:X}"));
    }
    s
}

/// An HTTP/2 connection to the publishing point.
struct Http2 {
    send: h2::client::SendRequest<Bytes>,
    authority: String,
    base: String,
    user_agent: String,
    _conn: tokio::task::JoinHandle<()>,
}

impl Http2 {
    async fn connect(creds: &Credentials, user_agent: &str) -> anyhow::Result<Http2> {
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
        let url = url::Url::parse(&creds.url)?;
        anyhow::ensure!(url.scheme() == "https", "the publishing point is not https");
        let host = url.host_str().ok_or_else(|| anyhow::anyhow!("no host"))?.to_string();
        let port = url.port().unwrap_or(443);
        let mut roots = rustls::RootCertStore::empty();
        for ca in &creds.server_cas {
            let _ = roots.add(CertificateDer::from(ca.clone()));
        }
        // The public roots verify the service as well.
        for c in rustls_native_certs::load_native_certs().certs {
            let _ = roots.add(c);
        }
        let mut chain = vec![CertificateDer::from(creds.cert.clone())];
        if !creds.ca.is_empty() {
            chain.push(CertificateDer::from(creds.ca.clone()));
        }
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(creds.key.clone()));
        let mut cfg = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()?
            .with_root_certificates(roots)
            .with_client_auth_cert(chain, key)?;
        cfg.alpn_protocols = vec![b"h2".to_vec()];
        let tcp = tokio::time::timeout(Duration::from_secs(10), tokio::net::TcpStream::connect((host.as_str(), port))).await??;
        tcp.set_nodelay(true).ok();
        let tls = tokio_rustls::TlsConnector::from(Arc::new(cfg)).connect(ServerName::try_from(host.clone())?, tcp).await?;
        let (send, conn) = h2::client::handshake(tls).await?;
        let task = tokio::spawn(async move {
            if let Err(e) = conn.await {
                debug!("HKSV3 upload connection: {e}");
            }
        });
        let authority = if port == 443 { host } else { format!("{host}:{port}") };
        Ok(Http2 { send, authority, base: url.path().to_string(), user_agent: user_agent.to_string(), _conn: task })
    }

    fn base_display(&self) -> String {
        // The path carries the hub's token: only the host goes in the log.
        format!("https://{}/…/", self.authority)
    }

    /// PUT `body` at the base path + `path`. 201 and 208 are fine; a 503 is tried again once.
    async fn put(&mut self, path: &str, content_type: &str, body: Bytes, extra: Option<(&str, String)>) -> anyhow::Result<()> {
        for attempt in 0..2 {
            let status = tokio::time::timeout(PUT_TIMEOUT, self.put_once(path, content_type, body.clone(), extra.as_ref())).await??;
            match status {
                200..=299 => {
                    debug!("HKSV3 upload {path}: {status}");
                    return Ok(());
                }
                503 if attempt == 0 => tokio::time::sleep(Duration::from_secs(1)).await,
                s => anyhow::bail!("{path} answered {s}"),
            }
        }
        anyhow::bail!("{path}: the service stayed unavailable")
    }

    async fn put_once(&mut self, path: &str, content_type: &str, mut body: Bytes, extra: Option<&(&str, String)>) -> anyhow::Result<u16> {
        let mut req = http::Request::builder()
            .method(http::Method::PUT)
            .uri(format!("https://{}{}{}", self.authority, self.base, path))
            .header("content-type", content_type)
            .header("content-length", body.len())
            .header("user-agent", &self.user_agent);
        if let Some((k, v)) = extra {
            req = req.header(*k, v);
        }
        let mut send = self.send.clone().ready().await?;
        let (response, mut stream) = send.send_request(req.body(())?, body.is_empty())?;
        while !body.is_empty() {
            stream.reserve_capacity(body.len());
            let room = std::future::poll_fn(|cx| stream.poll_capacity(cx)).await.ok_or_else(|| anyhow::anyhow!("the stream closed"))??;
            let chunk = body.split_to(room.min(body.len()));
            stream.send_data(chunk, body.is_empty())?;
        }
        let response = response.await?;
        let status = response.status().as_u16();
        let mut rb = response.into_body();
        while let Some(chunk) = rb.data().await {
            let c = chunk?;
            let _ = rb.flow_control().release_capacity(c.len());
        }
        Ok(status)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codec_names() {
        // Main profile, compatible with Main and Main 10 (bits 1, 2), level 4 (120), progressive source flag.
        let ptl = [0x01, 0x60, 0, 0, 0, 0x90, 0, 0, 0, 0, 0, 120];
        assert_eq!(hvc1_codec(&ptl), "hvc1.1.6.L120.90");
        let high = [0x21, 0x40, 0, 0, 0, 0xb0, 0, 0, 0, 0, 0, 153];
        assert_eq!(hvc1_codec(&high), "hvc1.1.2.H153.B0");
    }

    #[test]
    fn playlists_have_the_tested_form() {
        let key = hksv3::content_key(&[1; 32], 0x3a94_c1f0_7be2);
        let open = media_playlist(&key, &[], false);
        assert!(open.contains("#EXT-X-KEY:METHOD=AES-256-GCM,URI=\"hksv3:3a94c1f07be24000.key\"\n#EXT-X-MAP:URI=\"high.init\"\n"));
        assert!(!open.contains("ENDLIST"));
        let closed = media_playlist(&key, &[4.0, 4.04], true);
        assert!(closed.ends_with("#EXTINF:4.000000,\nsegment_1001.m4s\n#EXTINF:4.040000,\nsegment_1002.m4s\n#EXT-X-ENDLIST\n"));
        let r = Rendition { codecs: "hvc1.1.6.L120.90,mp4a.40.2".into(), width: 2560, height: 1440, peak_bps: 3_000_000, average_bps: 2_800_000, ..Default::default() };
        let m = multivariant(&key, &r, std::time::UNIX_EPOCH);
        assert!(m.contains("#EXT-X-SESSION-KEY:METHOD=AES-256-GCM,URI=\"hksv3:3a94c1f07be24000.key\"\n#EXT-X-SESSION-DATA:DATA-ID=\"com.apple.encrypted-datetime.timestamp\",VALUE=\""));
        assert!(m.contains("#EXT-X-STREAM-INF:BANDWIDTH=3000000,AVERAGE-BANDWIDTH=2800000,RESOLUTION=2560x1440,CODECS=\"hvc1.1.6.L120.90,mp4a.40.2\"\nhigh/index.m3u8\n"));
    }

    #[test]
    fn fragments_are_found_by_their_time() {
        let clips = Clips::default();
        let n = clips.begin(Rendition::default());
        let s = |x: u64| x << 32;
        for t in [100u64, 104, 108] {
            clips.push(Fragment { recording: n, ntp: s(t), duration_ms: 4000, data: Bytes::from_static(b"x") });
        }
        assert_eq!(clips.find(s(104) + 10).unwrap().ntp, s(104));
        assert!(clips.find(s(120)).is_none(), "more than a second away");
        assert_eq!(clips.after(n, s(104)).unwrap().ntp, s(108));
        assert!(clips.after(n, s(108)).is_none());
    }
}
