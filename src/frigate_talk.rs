//! Talk through Frigate's go2rtc: HomeKit's Opus goes to the camera over a WebRTC session with go2rtc, the way
//! Frigate's own talk button does it. go2rtc already holds the camera's one RTSP session and its backchannel, so the
//! camera sees no new client, and go2rtc takes Opus (its RTSP server offers only G.711).
//!
//! The address is `[motion] frigate` (Frigate's API on port 5000, which proxies go2rtc under `/api/go2rtc/`). The rule
//! is that talk goes where the video comes from: a stream whose source is go2rtc (its stream, with a backchannel,
//! not pulled from the source's own host) talks through go2rtc; any other source talks to its own RTSP backchannel
//! (`talk.rs`). go2rtc's RTSP side offers only G.711, so a go2rtc source never has a usable backchannel of its own.
//! Only a source on Frigate's own host is asked about. A talk session is opened only to the stream's source or to
//! Frigate, never both.
//!
//! umfula is the WebRTC offerer: a `sendonly` Opus audio section for the voice (and a `recvonly` one, see `open`), the offer POSTed to
//! `{frigate}/api/go2rtc/webrtc?src=<name>`, the answer applied. go2rtc's answer lists the address it believes it
//! is reached on (often a public one), so umfula also tries the Frigate host with go2rtc's UDP port.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail};
use serde_json::Value;
use str0m::change::{SdpAnswer, SdpOffer};
use str0m::format::Codec as RtcCodec;
use str0m::media::{Direction, Frequency, MediaKind, MediaTime, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc, RtcConfig};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tracing::{debug, warn};

/// The session must be talking by then.
const CONNECT_LIMIT: Duration = Duration::from_secs(8);
/// An HTTP exchange with Frigate.
const HTTP_LIMIT: Duration = Duration::from_secs(8);
/// How long a "does go2rtc have this stream's backchannel" answer is kept.
const KNOWN_FOR: Duration = Duration::from_secs(600);
const UNKNOWN_FOR: Duration = Duration::from_secs(30);

static FRIGATE: OnceLock<String> = OnceLock::new();

/// Sets Frigate's address (`[motion] frigate`) once at start-up.
pub fn configure(base: Option<&str>) {
    if let Some(b) = base.map(|b| b.trim().trim_end_matches('/')).filter(|b| !b.is_empty()) {
        let _ = FRIGATE.set(b.to_string());
    }
}

/// Frigate's address, when talk through it can be tried.
pub fn base() -> Option<&'static str> {
    FRIGATE.get().map(String::as_str)
}

/// The go2rtc stream a source URL names: its last path segment (`rtsp://nvr:8554/driveway`). Only that: matching by
/// the umfula stream's own name could send a voice to another camera's speaker.
pub fn candidate(source: &str) -> Option<String> {
    let u = url::Url::parse(source).ok()?;
    u.path_segments()?.next_back().filter(|s| !s.is_empty()).map(str::to_string)
}

/// go2rtc's entry for `name` in its answer to `streams?src=`: the entry itself, or one of all streams (Frigate's).
fn entry<'a>(streams: &'a Value, name: &str) -> Option<&'a Vec<Value>> {
    let one = if streams.get("producers").is_some() { Some(streams) } else { streams.get(name) };
    one.and_then(|s| s.get("producers")).and_then(Value::as_array)
}

/// Whether go2rtc's answer for `name` has a producer with a send-only (backchannel) media section.
fn has_backchannel(streams: &Value, name: &str) -> bool {
    entry(streams, name).is_some_and(|ps| {
        ps.iter().any(|p| {
            p.get("medias").and_then(Value::as_array).is_some_and(|m| m.iter().filter_map(Value::as_str).any(|s| s.contains("sendonly")))
        })
    })
}

/// Whether a producer of go2rtc's stream is at `host` (the host of umfula's own source): umfula is then connected to
/// the camera itself, and talk goes to the camera.
fn pulls_from(streams: &Value, name: &str, host: &str) -> bool {
    entry(streams, name).is_some_and(|ps| {
        ps.iter().any(|p| {
            let url = p.get("url").and_then(Value::as_str).and_then(|u| url::Url::parse(u).ok());
            url.and_then(|u| u.host_str().map(|h| h.eq_ignore_ascii_case(host))).unwrap_or(false)
        })
    })
}

/// Whether umfula's `source` is go2rtc's stream `name` with a backchannel, so talk goes to go2rtc: go2rtc has the
/// stream with a send-only producer, and none of its producers is at the source's own host (a source that is the
/// camera itself talks to the camera). Remembered per Frigate, name and source host, so a talk that opens and closes
/// again and again asks once. When Frigate cannot be asked the answer is no, and the log says so.
pub async fn is_go2rtc_source(base: &str, name: &str, source: &str) -> bool {
    if !same_host(base, source).await {
        return false;
    }
    type Cache = HashMap<(String, String, String), (Instant, bool)>;
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    let source_host = url::Url::parse(source).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_default();
    let key = (base.to_string(), name.to_string(), source_host.clone());
    let hit = cache.lock().unwrap().get(&key).copied();
    if let Some((at, yes)) = hit
        && at.elapsed() < if yes { KNOWN_FOR } else { UNKNOWN_FOR }
    {
        return yes;
    }
    let url = format!("{base}/api/go2rtc/streams?src={}", urlencode(name));
    let yes = match http(&url, "GET", None).await {
        Ok((200, body)) => serde_json::from_slice::<Value>(&body).is_ok_and(|v| has_backchannel(&v, name) && !pulls_from(&v, name, &source_host)),
        Ok((status, _)) => {
            warn!("talk: Frigate answered {status} to {url}; using the stream's own backchannel");
            false
        }
        Err(e) => {
            warn!("talk: Frigate could not be asked ({url}: {e:#}); using the stream's own backchannel");
            false
        }
    };
    cache.lock().unwrap().insert(key, (Instant::now(), yes));
    yes
}

/// Whether `source` is on Frigate's host (the same name, or a name or address that resolves to one of its addresses).
/// Only then can it be go2rtc's stream: a camera whose path happens to end like a go2rtc stream's name is not.
async fn same_host(base: &str, source: &str) -> bool {
    let host = |u: &str| url::Url::parse(u).ok().and_then(|u| u.host_str().map(|h| h.trim_matches(['[', ']']).to_ascii_lowercase()));
    let (Some(frigate), Some(src)) = (host(base), host(source)) else { return false };
    if frigate == src {
        return true;
    }
    let addrs = |h: String| async move {
        tokio::time::timeout(HTTP_LIMIT, tokio::net::lookup_host((h.as_str(), 0)))
            .await
            .ok()
            .and_then(Result::ok)
            .map(|a| a.map(|a| a.ip()).collect::<Vec<IpAddr>>())
            .unwrap_or_default()
    };
    let (a, b) = tokio::join!(addrs(frigate), addrs(src));
    a.iter().any(|ip| b.contains(ip))
}

fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") })
        .collect()
}

/// One HTTP/1.0 exchange (the server then closes the connection and does not chunk): status and body. `body` is an
/// SDP when given. https works with the system's CA certificates.
async fn http(url: &str, method: &str, body: Option<&str>) -> anyhow::Result<(u16, Vec<u8>)> {
    let u = url::Url::parse(url).context("Frigate address")?;
    let tls = match u.scheme() {
        "http" => false,
        "https" => true,
        s => bail!("Frigate must be http:// or https://, not {s}://"),
    };
    let host = u.host_str().ok_or_else(|| anyhow!("Frigate address has no host"))?.to_string();
    let port = u.port_or_known_default().unwrap_or(80);
    let target = match u.query() {
        Some(q) => format!("{}?{q}", u.path()),
        None => u.path().to_string(),
    };
    let body = body.unwrap_or("");
    let mut req = format!("{method} {target} HTTP/1.0\r\nHost: {host}:{port}\r\nAccept: */*\r\n");
    if method == "POST" {
        req.push_str(&format!("Content-Type: application/sdp\r\nContent-Length: {}\r\n", body.len()));
    }
    req.push_str("\r\n");
    req.push_str(body);

    let exchange = async {
        let tcp = TcpStream::connect((host.as_str(), port)).await?;
        let mut raw = Vec::new();
        if tls {
            let mut roots = rustls::RootCertStore::empty();
            for c in rustls_native_certs::load_native_certs().certs {
                let _ = roots.add(c);
            }
            let cfg = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()?
                .with_root_certificates(roots)
                .with_no_client_auth();
            let name = rustls::pki_types::ServerName::try_from(host.clone())?;
            let mut s = tokio_rustls::TlsConnector::from(std::sync::Arc::new(cfg)).connect(name, tcp).await?;
            s.write_all(req.as_bytes()).await?;
            let _ = s.read_to_end(&mut raw).await;
        } else {
            let mut s = tcp;
            s.write_all(req.as_bytes()).await?;
            let _ = s.read_to_end(&mut raw).await;
        }
        anyhow::Ok(raw)
    };
    let raw = tokio::time::timeout(HTTP_LIMIT, exchange).await.map_err(|_| anyhow!("{host}:{port} did not answer"))??;
    let mut headers = [httparse::EMPTY_HEADER; 32];
    let mut resp = httparse::Response::new(&mut headers);
    let httparse::Status::Complete(n) = resp.parse(&raw).context("Frigate's answer")? else { bail!("Frigate's answer is cut short") };
    Ok((resp.code.unwrap_or(0), raw[n..].to_vec()))
}

/// The UDP port of go2rtc's first host candidate in its answer.
fn answer_udp_port(sdp: &str) -> Option<u16> {
    sdp.lines().find_map(|l| {
        let f: Vec<&str> = l.strip_prefix("a=candidate:")?.split_whitespace().collect();
        (f.len() > 7 && f[2].eq_ignore_ascii_case("udp") && f[6] == "typ" && f[7] == "host").then(|| f[5].parse().ok()).flatten()
    })
}

/// go2rtc takes a caller that only sends as a source for the stream (like WHIP), and one that also wants to receive
/// as a client of it, whose voice goes to the camera's backchannel. A browser's offer wants both; so does this one,
/// with a receive-only audio section that goes unused (the camera's AAC is not offered back).
fn build_offer(rtc: &mut Rtc) -> anyhow::Result<(Mid, SdpOffer, str0m::change::SdpPendingOffer)> {
    let mut api = rtc.sdp_api();
    api.add_media(MediaKind::Audio, Direction::RecvOnly, Some("umfula".into()), Some("listen".into()), None);
    let mid = api.add_media(MediaKind::Audio, Direction::SendOnly, Some("umfula".into()), Some("talk".into()), None);
    let (offer, pending) = api.apply().ok_or_else(|| anyhow!("no WebRTC offer"))?;
    Ok((mid, offer, pending))
}

/// An open talk session to go2rtc's stream. Dropping it ends the session.
pub struct Call {
    tx: tokio::sync::mpsc::Sender<(i64, Vec<u8>)>,
    task: tokio::task::JoinHandle<()>,
    /// What the log says: `go2rtc stream driveway through Frigate`.
    pub offered: String,
}

impl Call {
    /// Sets up the WebRTC session for go2rtc's stream `name` and waits until it is up.
    pub async fn open(base: &str, name: &str) -> anyhow::Result<Call> {
        let frigate = url::Url::parse(base).context("Frigate address")?;
        let host = frigate.host_str().ok_or_else(|| anyhow!("Frigate address has no host"))?.to_string();
        let port = frigate.port_or_known_default().unwrap_or(80);
        let ip: IpAddr = tokio::net::lookup_host((host.as_str(), port))
            .await?
            .next()
            .ok_or_else(|| anyhow!("{host} does not resolve"))?
            .ip();

        let mut rtc = RtcConfig::new().clear_codecs().enable_opus(true, false).build(Instant::now());
        let local_ip = crate::outputs::webrtc::kernel_ip_towards(ip).context("no local address towards Frigate")?;
        let socket = UdpSocket::bind(SocketAddr::new(local_ip, 0)).await.context("UDP socket")?;
        let local = socket.local_addr()?;
        rtc.add_local_candidate(Candidate::host(local, "udp").map_err(|e| anyhow!("ICE candidate: {e}"))?);

        let (mid, offer, pending) = build_offer(&mut rtc)?;

        let url = format!("{base}/api/go2rtc/webrtc?src={}", urlencode(name));
        let (status, body) = http(&url, "POST", Some(&offer.to_sdp_string())).await?;
        if !(200..300).contains(&status) {
            bail!("go2rtc answered {status} to the WebRTC offer for {name}: {}", String::from_utf8_lossy(&body).trim());
        }
        let answer_sdp = String::from_utf8(body).context("go2rtc's answer")?;
        // go2rtc lists the address it thinks it has; the Frigate host on its UDP port is what this side can reach.
        if let Some(p) = answer_udp_port(&answer_sdp)
            && let Ok(c) = Candidate::host(SocketAddr::new(ip, p), "udp")
        {
            rtc.add_remote_candidate(c);
        }
        let answer = SdpAnswer::from_sdp_string(&answer_sdp).map_err(|e| anyhow!("go2rtc's answer: {e}"))?;
        rtc.sdp_api().accept_answer(pending, answer).map_err(|e| anyhow!("go2rtc's answer: {e}"))?;

        let (tx, rx) = tokio::sync::mpsc::channel(100);
        let (up_tx, up_rx) = tokio::sync::oneshot::channel();
        let name_for_log = name.to_string();
        let task = tokio::spawn(async move {
            if let Err(e) = run(rtc, socket, mid, rx, up_tx).await {
                debug!("talk: WebRTC session with go2rtc ({name_for_log}) ended: {e:#}");
            }
        });
        match tokio::time::timeout(CONNECT_LIMIT, up_rx).await {
            Ok(Ok(())) => Ok(Call { tx, task, offered: format!("go2rtc stream {name} through Frigate, opus/48000/2") }),
            _ => {
                task.abort();
                bail!("the WebRTC session with go2rtc did not come up within {CONNECT_LIMIT:?}")
            }
        }
    }

    /// One Opus packet; an error once the session has ended.
    pub async fn send(&mut self, ts_us: i64, opus: &[u8]) -> anyhow::Result<()> {
        if self.task.is_finished() {
            bail!("the WebRTC session with go2rtc ended");
        }
        let _ = self.tx.try_send((ts_us, opus.to_vec()));
        Ok(())
    }

    pub async fn close(self) {
        drop(self.tx);
        let _ = tokio::time::timeout(Duration::from_secs(1), self.task).await;
    }
}

async fn run(
    mut rtc: Rtc,
    socket: UdpSocket,
    mid: Mid,
    mut rx: tokio::sync::mpsc::Receiver<(i64, Vec<u8>)>,
    up: tokio::sync::oneshot::Sender<()>,
) -> anyhow::Result<()> {
    let local = socket.local_addr()?;
    let mut up = Some(up);
    let mut pt = None;
    let mut buf = vec![0u8; 2000];
    loop {
        let deadline = loop {
            match rtc.poll_output()? {
                Output::Timeout(t) => break t,
                Output::Transmit(t) => {
                    let _ = socket.send_to(&t.contents, t.destination).await;
                }
                Output::Event(Event::Connected) => {
                    pt = rtc.writer(mid).and_then(|w| w.payload_params().find(|p| p.spec().codec == RtcCodec::Opus).map(|p| p.pt()));
                    if pt.is_none() {
                        bail!("go2rtc did not accept Opus");
                    }
                    if let Some(u) = up.take() {
                        let _ = u.send(());
                    }
                }
                Output::Event(Event::IceConnectionStateChange(IceConnectionState::Disconnected)) => return Ok(()),
                Output::Event(_) => {}
            }
        };
        if !rtc.is_alive() {
            return Ok(());
        }
        tokio::select! {
            r = socket.recv_from(&mut buf) => {
                let (n, source) = r?;
                let Ok(contents) = buf[..n].try_into() else { continue };
                rtc.handle_input(Input::Receive(Instant::now(), Receive { proto: Protocol::Udp, source, destination: local, contents }))?;
            }
            _ = tokio::time::sleep_until(deadline.into()) => {
                rtc.handle_input(Input::Timeout(Instant::now()))?;
            }
            packet = rx.recv() => {
                let Some((ts_us, opus)) = packet else { return Ok(()) };
                let Some(pt) = pt else { continue };
                if let Some(w) = rtc.writer(mid) {
                    let t = (ts_us.max(0) as u64) * 48 / 1000;
                    w.write(pt, Instant::now(), MediaTime::new(t, Frequency::FORTY_EIGHT_KHZ), opus.as_slice())?;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_name_is_the_end_of_the_source_path() {
        assert_eq!(candidate("rtsp://u:p@192.168.0.12:8554/driveway?x=1").as_deref(), Some("driveway"));
        assert_eq!(candidate("rtsp://nvr:8554/front").as_deref(), Some("front"));
        assert_eq!(candidate("rtsp://nvr:8554/"), None);
        assert_eq!(candidate("not a url"), None);
    }

    #[test]
    fn backchannel_in_go2rtcs_streams() {
        let producer = |medias: Vec<&str>| json!({"producers": [{"medias": medias}, {}]});
        let one = producer(vec!["video, recvonly, H264", "audio, sendonly, PCMU/8000, OPUS/48000/2"]);
        // Frigate answers with every stream; go2rtc itself with the one asked for.
        assert!(has_backchannel(&json!({"driveway": one.clone()}), "driveway"));
        assert!(has_backchannel(&one, "driveway"));
        assert!(!has_backchannel(&json!({"driveway": one}), "garage"));
        assert!(!has_backchannel(&json!({"garage": producer(vec!["video, recvonly, H264"])}), "garage"));
        assert!(!has_backchannel(&json!({}), "garage"));
    }

    #[test]
    fn umfula_on_the_camera_itself_does_not_use_frigate() {
        let go2rtc = json!({"driveway": {"producers": [{"url": "rtsp://thingino:***@192.168.0.44:554/ch0", "medias": ["audio, sendonly, OPUS/48000/2"]}]}});
        assert!(pulls_from(&go2rtc, "driveway", "192.168.0.44"), "source is the camera: talk goes to it");
        assert!(!pulls_from(&go2rtc, "driveway", "192.168.0.12"), "source is go2rtc: talk goes through Frigate");
        assert!(!pulls_from(&go2rtc, "driveway", ""));
        assert!(!pulls_from(&json!({}), "driveway", "192.168.0.44"));
    }

    #[test]
    fn go2rtcs_udp_port() {
        let sdp = "a=candidate:1 1 tcp 1671430142 70.1.2.3 8555 typ host tcptype passive\r\na=candidate:2 1 udp 2130706429 70.1.2.3 8555 typ host\r\na=candidate:3 1 udp 1694498815 70.1.2.3 42410 typ srflx raddr 0.0.0.0 rport 42410\r\n";
        assert_eq!(answer_udp_port(sdp), Some(8555));
        assert_eq!(answer_udp_port("a=candidate:3 1 udp 1 1.2.3.4 42410 typ srflx"), None);
    }

    #[test]
    fn the_offer_sends_and_receives_opus() {
        let mut rtc = RtcConfig::new().clear_codecs().enable_opus(true, false).build(Instant::now());
        let (_, offer, _) = build_offer(&mut rtc).unwrap();
        let sdp = offer.to_sdp_string();
        assert_eq!(sdp.matches("m=audio").count(), 2);
        assert_eq!(sdp.matches("a=sendonly").count(), 1);
        assert_eq!(sdp.matches("a=recvonly").count(), 1);
        assert!(sdp.contains("opus/48000/2") && !sdp.contains("m=video"));
    }

    #[tokio::test]
    async fn only_a_source_on_frigates_host_can_be_go2rtc() {
        assert!(same_host("http://192.168.0.12:5000", "rtsp://192.168.0.12:8554/driveway").await);
        assert!(same_host("https://NVR.example", "rtsp://u:p@nvr.example:8554/driveway").await);
        assert!(same_host("http://[::1]:5000", "rtsp://[::1]:8554/driveway").await);
        assert!(!same_host("http://192.168.0.12:5000", "rtsp://192.168.0.44/ch0").await);
        assert!(!same_host("http://192.168.0.12:5000", "not a url").await);
        // A camera is never asked about: no request goes to Frigate (nothing listens at 192.0.2.1).
        assert!(!is_go2rtc_source("http://192.0.2.1:9", "ch0", "rtsp://192.168.0.44/ch0").await);
    }

    #[test]
    fn urls() {
        assert_eq!(urlencode("front door/1"), "front%20door%2F1");
    }

    /// Three seconds of Opus silence to a real camera through Frigate:
    /// `UMFULA_FRIGATE_TEST=http://frigate:5000 UMFULA_FRIGATE_STREAM=driveway cargo test -- --ignored silence_through`.
    #[tokio::test]
    #[ignore]
    async fn silence_through_frigate() {
        let base = std::env::var("UMFULA_FRIGATE_TEST").expect("UMFULA_FRIGATE_TEST");
        let name = std::env::var("UMFULA_FRIGATE_STREAM").expect("UMFULA_FRIGATE_STREAM");
        let source = format!("rtsp://{}:8554/{name}", url::Url::parse(&base).unwrap().host_str().unwrap());
        assert!(is_go2rtc_source(&base, &name, &source).await, "go2rtc has no backchannel for it");
        let mut call = Call::open(&base, &name).await.unwrap();
        eprintln!("open: {}", call.offered);
        for i in 0..150i64 {
            call.send(i * 20_000, &[0xf8, 0xff, 0xfe]).await.unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        call.close().await;
    }

    /// Opus packets from a file (each preceded by its length, u16 big-endian; Ogg Opus from
    /// `ffmpeg -f lavfi -i sine=frequency=1000:duration=2:sample_rate=48000 -ac 1 -c:a libopus -frame_duration 20 x.ogg`
    /// with its two header packets dropped) to a real camera through Frigate:
    /// `UMFULA_FRIGATE_TEST=... UMFULA_FRIGATE_STREAM=driveway UMFULA_TALK_PACKETS=tone.pk cargo test -- --ignored tone_through`.
    #[tokio::test]
    #[ignore]
    async fn tone_through_frigate() {
        let base = std::env::var("UMFULA_FRIGATE_TEST").expect("UMFULA_FRIGATE_TEST");
        let name = std::env::var("UMFULA_FRIGATE_STREAM").expect("UMFULA_FRIGATE_STREAM");
        let data = std::fs::read(std::env::var("UMFULA_TALK_PACKETS").expect("UMFULA_TALK_PACKETS")).unwrap();
        let mut packets = Vec::new();
        let mut rest = &data[..];
        while rest.len() > 2 {
            let n = u16::from_be_bytes([rest[0], rest[1]]) as usize;
            packets.push(rest[2..2 + n].to_vec());
            rest = &rest[2 + n..];
        }
        let mut call = Call::open(&base, &name).await.unwrap();
        for (i, p) in packets.iter().enumerate() {
            call.send(i as i64 * 20_000, p).await.unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        call.close().await;
    }
}
