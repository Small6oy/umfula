//! A small RTSP client for side sessions with a camera: talk (the backchannel) and key-frame requests.
//! The video itself comes through `retina` (see `hub.rs`); this only says what it needs to, over its own
//! connection: Digest or Basic login, requests and their answers, interleaved data skipped.

use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use md5::{Digest, Md5};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};

/// How long one answer may take.
pub const STEP: Duration = Duration::from_secs(5);

/// One connection to a camera, logged in once it asked for it.
pub(crate) struct Session {
    pub rd: BufReader<OwnedReadHalf>,
    pub wr: OwnedWriteHalf,
    pub req: Requests,
    /// The source URL without the credentials.
    pub uri: String,
}

impl Session {
    /// Connects to the camera at `source` (an rtsp:// URL, credentials included).
    pub async fn connect(source: &str) -> anyhow::Result<Session> {
        let url = url::Url::parse(source).context("source URL")?;
        if url.scheme() != "rtsp" {
            bail!("needs an rtsp:// source");
        }
        let host = url.host_str().ok_or_else(|| anyhow!("source URL has no host"))?.to_string();
        let port = url.port().unwrap_or(554);
        let user = urlencoding_decode(url.username());
        let pass = urlencoding_decode(url.password().unwrap_or(""));
        let mut clean = url.clone();
        let _ = clean.set_username("");
        let _ = clean.set_password(None);
        let conn = tokio::time::timeout(STEP, TcpStream::connect((host.as_str(), port)))
            .await
            .map_err(|_| anyhow!("{host}:{port} did not answer"))??;
        conn.set_nodelay(true).ok();
        let (rd, wr) = conn.into_split();
        Ok(Session { rd: BufReader::new(rd), wr, req: Requests { cseq: 0, user, pass, auth: None }, uri: clean.to_string() })
    }

    /// Sends one request and reads its answer.
    pub async fn call(&mut self, method: &str, url: &str, extra: &[(&str, &str)]) -> anyhow::Result<Response> {
        let r = self.req.request(method, url, extra);
        self.wr.write_all(r.as_bytes()).await?;
        tokio::time::timeout(STEP, read_response(&mut self.rd)).await.map_err(|_| anyhow!("{method} timed out"))?
    }

    /// DESCRIBE, logging in when the camera answers 401 (Digest or Basic, as it asks).
    pub async fn describe(&mut self, extra: &[(&str, &str)]) -> anyhow::Result<Response> {
        let uri = self.uri.clone();
        let mut headers = vec![("Accept", "application/sdp")];
        headers.extend_from_slice(extra);
        for _ in 0..2 {
            let resp = self.call("DESCRIBE", &uri, &headers).await?;
            if resp.status == 401 && self.req.auth.is_none() {
                let www = resp.header("WWW-Authenticate").unwrap_or("").to_string();
                self.req.auth = Some(if www.to_ascii_lowercase().starts_with("digest") {
                    Auth::Digest {
                        realm: param(&www, "realm").unwrap_or_default(),
                        nonce: param(&www, "nonce").unwrap_or_default(),
                        opaque: param(&www, "opaque"),
                    }
                } else {
                    Auth::Basic
                });
                continue;
            }
            return Ok(resp);
        }
        bail!("the camera refused the credentials")
    }
}

/// Asks the camera at `source` for a key frame the only way many cameras
/// take it: a short session of its own (DESCRIBE, SETUP of the first video
/// track, PLAY, TEARDOWN). Thingino's rsd answers every PLAY with a key
/// frame on all of the camera's streams (`idr_on_join`), so the source
/// connection umfula already has gets one too. Cameras that do not do this
/// just see a viewer come and go.
pub async fn play_once(source: &str) -> anyhow::Result<()> {
    let mut s = Session::connect(source).await?;
    let describe = s.describe(&[]).await?;
    if describe.status != 200 {
        bail!("DESCRIBE answered {}", describe.status);
    }
    let base = describe.header("Content-Base").map(str::to_string).unwrap_or_else(|| s.uri.clone());
    let control = video_control(&describe.body).ok_or_else(|| anyhow!("the camera describes no video"))?;
    let setup = s.call("SETUP", &resolve(&base, &control), &[("Transport", "RTP/AVP/TCP;unicast;interleaved=0-1")]).await?;
    if setup.status != 200 {
        bail!("SETUP answered {}", setup.status);
    }
    let session = session_id(&setup).ok_or_else(|| anyhow!("SETUP gave no session"))?;
    let play = s.call("PLAY", &base, &[("Session", &session), ("Range", "npt=0.000-")]).await?;
    if play.status != 200 {
        bail!("PLAY answered {}", play.status);
    }
    // Video may already be on its way: do not wait for the TEARDOWN answer.
    let r = s.req.request("TEARDOWN", &base, &[("Session", &session)]);
    let _ = tokio::time::timeout(Duration::from_secs(1), s.wr.write_all(r.as_bytes())).await;
    let _ = s.wr.shutdown().await;
    Ok(())
}

/// The control URL of the first video section of an SDP.
fn video_control(sdp: &str) -> Option<String> {
    let mut video = false;
    for l in sdp.lines().map(str::trim) {
        if let Some(m) = l.strip_prefix("m=") {
            if video {
                return None;
            }
            video = m.starts_with("video ");
        } else if video && let Some(c) = l.strip_prefix("a=control:") {
            return Some(c.trim().to_string());
        }
    }
    None
}

/// The session id of a SETUP answer.
pub(crate) fn session_id(setup: &Response) -> Option<String> {
    setup.header("Session").map(|s| s.split(';').next().unwrap_or("").trim().to_string()).filter(|s| !s.is_empty())
}

/// CSeq, the target URL and the credentials (Digest or Basic, as the camera asks).
pub(crate) struct Requests {
    cseq: u32,
    user: String,
    pass: String,
    auth: Option<Auth>,
}

pub(crate) enum Auth {
    Basic,
    Digest { realm: String, nonce: String, opaque: Option<String> },
}

pub(crate) struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

impl Requests {
    fn authorization(&self, method: &str, uri: &str) -> Option<String> {
        match self.auth.as_ref()? {
            Auth::Basic => {
                use base64::Engine;
                let token = base64::engine::general_purpose::STANDARD.encode(format!("{}:{}", self.user, self.pass));
                Some(format!("Basic {token}"))
            }
            Auth::Digest { realm, nonce, opaque } => {
                let ha1 = md5_hex(&format!("{}:{realm}:{}", self.user, self.pass));
                let ha2 = md5_hex(&format!("{method}:{uri}"));
                let response = md5_hex(&format!("{ha1}:{nonce}:{ha2}"));
                let mut h = format!(
                    "Digest username=\"{}\", realm=\"{realm}\", nonce=\"{nonce}\", uri=\"{uri}\", response=\"{response}\"",
                    self.user
                );
                if let Some(o) = opaque {
                    h.push_str(&format!(", opaque=\"{o}\""));
                }
                Some(h)
            }
        }
    }

    pub fn request(&mut self, method: &str, uri: &str, extra: &[(&str, &str)]) -> String {
        self.cseq += 1;
        let mut r = format!("{method} {uri} RTSP/1.0\r\nCSeq: {}\r\nUser-Agent: umfula\r\n", self.cseq);
        for (k, v) in extra {
            r.push_str(&format!("{k}: {v}\r\n"));
        }
        if let Some(a) = self.authorization(method, uri) {
            r.push_str(&format!("Authorization: {a}\r\n"));
        }
        r.push_str("\r\n");
        r
    }
}

fn md5_hex(s: &str) -> String {
    Md5::digest(s.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// `realm="x", nonce="y"` -> value of `key`.
pub(crate) fn param(h: &str, key: &str) -> Option<String> {
    let i = h.find(&format!("{key}="))? + key.len() + 1;
    let rest = &h[i..];
    Some(match rest.strip_prefix('"') {
        Some(q) => q[..q.find('"')?].to_string(),
        None => rest.split([',', ' ']).next()?.to_string(),
    })
}

pub(crate) async fn read_response(rd: &mut BufReader<OwnedReadHalf>) -> anyhow::Result<Response> {
    let mut line = String::new();
    // Skip interleaved data that may come before the answer.
    loop {
        let buf = rd.fill_buf().await?;
        if buf.is_empty() {
            bail!("the camera closed the connection");
        }
        if buf[0] == b'$' {
            let mut h = [0u8; 4];
            rd.read_exact(&mut h).await?;
            let mut skip = vec![0u8; u16::from_be_bytes([h[2], h[3]]) as usize];
            rd.read_exact(&mut skip).await?;
            continue;
        }
        break;
    }
    rd.read_line(&mut line).await?;
    let status = line.split_whitespace().nth(1).and_then(|s| s.parse().ok()).ok_or_else(|| anyhow!("not an RTSP answer: {line:?}"))?;
    let mut headers = Vec::new();
    loop {
        line.clear();
        if rd.read_line(&mut line).await? == 0 {
            bail!("the camera closed the connection");
        }
        let l = line.trim_end();
        if l.is_empty() {
            break;
        }
        if let Some((k, v)) = l.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    let len = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("content-length")).and_then(|(_, v)| v.parse::<usize>().ok()).unwrap_or(0);
    // Reading only part of a longer body would leave the rest to be taken
    // for the next answer.
    if len > 1 << 20 {
        bail!("the camera's answer is {len} bytes long");
    }
    let mut body = vec![0u8; len];
    rd.read_exact(&mut body).await?;
    Ok(Response { status, headers, body: String::from_utf8_lossy(&body).into_owned() })
}


/// `control` against the base URL (Content-Base or the request URL).
pub(crate) fn resolve(base: &str, control: &str) -> String {
    if control.starts_with("rtsp://") || control.starts_with("rtsps://") {
        control.to_string()
    } else if base.ends_with('/') {
        format!("{base}{control}")
    } else {
        format!("{base}/{control}")
    }
}


/// Percent-decoding for the user and password in a URL. Works on bytes, so
/// a `%` in front of a non-ASCII character is kept as it is.
pub(crate) fn urlencoding_decode(s: &str) -> String {
    let b = s.as_bytes();
    let hex = |c: u8| (c as char).to_digit(16).map(|v| v as u8);
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && let (Some(h), Some(l)) = (b.get(i + 1).copied().and_then(hex), b.get(i + 2).copied().and_then(hex))
        {
            out.push(h << 4 | l);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digest_matches_rfc2617_example() {
        // RFC 2617 3.5's credentials, without qop (as RTSP cameras answer): MD5(HA1:nonce:HA2).
        let req = Requests {
            cseq: 0,
            user: "Mufasa".into(),
            pass: "Circle Of Life".into(),
            auth: Some(Auth::Digest { realm: "testrealm@host.com".into(), nonce: "dcd98b7102dd2f0e8b11d0f600bfb0c093".into(), opaque: None }),
        };
        let h = req.authorization("GET", "/dir/index.html").unwrap();
        assert!(h.contains("response=\"670fd8c2df070c60b045671b8b24ff02\""), "{h}");
        assert_eq!(param("Digest realm=\"r\", nonce=\"n1\", stale=FALSE", "nonce").as_deref(), Some("n1"));
        assert_eq!(urlencoding_decode("p%40ss"), "p@ss");
    }

    #[test]
    fn percent_decoding() {
        assert_eq!(urlencoding_decode("pa%73s%20w%C3%A9rd"), "pass wérd");
        assert_eq!(urlencoding_decode("100%"), "100%");
        assert_eq!(urlencoding_decode("%zz%4"), "%zz%4");
        assert_eq!(urlencoding_decode("%é1"), "%é1");
        assert_eq!(urlencoding_decode("%1é"), "%1é");
    }

    #[test]
    fn first_video_control() {
        let sdp = "v=0\r\na=control:*\r\nm=audio 0 RTP/AVP 97\r\na=control:audio\r\nm=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\na=control:trackID=0\r\nm=video 0 RTP/AVP 98\r\na=control:trackID=9\r\n";
        assert_eq!(video_control(sdp).as_deref(), Some("trackID=0"));
        assert_eq!(video_control("m=video 0 RTP/AVP 96\r\nm=audio 0 RTP/AVP 0\r\na=control:a\r\n"), None);
        assert_eq!(video_control("m=audio 0 RTP/AVP 0\r\na=control:a\r\n"), None);
    }

    /// A fake camera that forces a key frame on PLAY: the whole exchange,
    /// with a Digest login.
    #[tokio::test]
    async fn play_once_against_a_fake_camera() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let cam = tokio::spawn(async move {
            let (c, _) = l.accept().await.unwrap();
            let (rd, mut wr) = c.into_split();
            let mut rd = tokio::io::BufReader::new(rd);
            let mut seen = Vec::new();
            loop {
                let mut head = String::new();
                loop {
                    let mut line = String::new();
                    if rd.read_line(&mut line).await.unwrap() == 0 {
                        return seen;
                    }
                    if line == "\r\n" {
                        break;
                    }
                    head.push_str(&line);
                }
                let method = head.split_whitespace().next().unwrap().to_string();
                let cseq = head.lines().find_map(|l| l.strip_prefix("CSeq: ")).unwrap().trim().to_string();
                let authed = head.contains("Authorization: Digest username=\"u\"");
                seen.push(format!("{method}{}", if authed { "+auth" } else { "" }));
                let resp = match method.as_str() {
                    "DESCRIBE" if !authed => format!("RTSP/1.0 401 Unauthorized\r\nCSeq: {cseq}\r\nWWW-Authenticate: Digest realm=\"cam\", nonce=\"n1\"\r\n\r\n"),
                    "DESCRIBE" => {
                        let sdp = "v=0\r\nm=video 0 RTP/AVP 96\r\na=control:trackID=0\r\n";
                        format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nContent-Base: rtsp://127.0.0.1/ch1/\r\nContent-Length: {}\r\n\r\n{sdp}", sdp.len())
                    }
                    "SETUP" => format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: abc;timeout=60\r\n\r\n"),
                    // The answer, then video at once.
                    "PLAY" => format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n\r\n$\x00\x00\x02ab"),
                    _ => continue,
                };
                wr.write_all(resp.as_bytes()).await.unwrap();
            }
        });
        play_once(&format!("rtsp://u:p%40ss@127.0.0.1:{port}/ch1")).await.unwrap();
        assert_eq!(cam.await.unwrap(), ["DESCRIBE", "DESCRIBE+auth", "SETUP+auth", "PLAY+auth", "TEARDOWN+auth"]);
    }
}
