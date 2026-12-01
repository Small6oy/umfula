//! ONVIF: finds cameras with WS-Discovery and asks a camera for its streams.
//!
//! Discovery sends a WS-Discovery Probe for `NetworkVideoTransmitter` to the
//! multicast group 239.255.255.250:3702. Cameras answer straight to the
//! sending socket with their device service address. Like mDNS this only
//! reaches the local network segment, and over Wi-Fi a probe or its answer is
//! sometimes lost, so the caller probes more than once.
//!
//! The device service is SOAP over HTTP. umfula logs in with a WS-Security
//! UsernameToken (password digest), which ONVIF Profile S and T devices must
//! accept, then asks for the media profiles and an RTSP address for each.
//! Not supported yet: HTTPS device services and HTTP digest login.

use std::fmt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use sha1::{Digest, Sha1};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub const MULTICAST: &str = "239.255.255.250:3702";

const HTTP_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_RESPONSE: usize = 1 << 20;

// ---------------------------------------------------------------- discovery

/// A WS-Discovery Probe for ONVIF video devices.
pub fn probe_message() -> String {
    format!(
        concat!(
            r#"<?xml version="1.0" encoding="UTF-8"?>"#,
            r#"<e:Envelope xmlns:e="http://www.w3.org/2003/05/soap-envelope" xmlns:w="http://schemas.xmlsoap.org/ws/2004/08/addressing" xmlns:d="http://schemas.xmlsoap.org/ws/2005/04/discovery" xmlns:dn="http://www.onvif.org/ver10/network/wsdl">"#,
            r#"<e:Header><w:MessageID>uuid:{id}</w:MessageID><w:To e:mustUnderstand="true">urn:schemas-xmlsoap-org:ws:2005:04:discovery</w:To>"#,
            r#"<w:Action e:mustUnderstand="true">http://schemas.xmlsoap.org/ws/2005/04/discovery/Probe</w:Action></e:Header>"#,
            r#"<e:Body><d:Probe><d:Types>dn:NetworkVideoTransmitter</d:Types></d:Probe></e:Body></e:Envelope>"#,
        ),
        id = uuid_v4()
    )
}

/// One device in a ProbeMatches answer.
#[derive(Debug, Clone, PartialEq)]
pub struct ProbeMatch {
    /// The device's stable id, normally `urn:uuid:...`.
    pub endpoint: String,
    /// Device service addresses (`XAddrs`).
    pub xaddrs: Vec<String>,
    /// `onvif://www.onvif.org/name/...`, decoded. Empty when not set.
    pub name: String,
    /// `onvif://www.onvif.org/hardware/...`, decoded. Empty when not set.
    pub hardware: String,
}

/// Reads a ProbeMatches message. Anything else gives an empty list.
pub fn parse_probe_matches(xml: &str) -> Vec<ProbeMatch> {
    let Ok(doc) = roxmltree::Document::parse(xml) else {
        return Vec::new();
    };
    doc.descendants()
        .filter(|n| n.tag_name().name() == "ProbeMatch")
        .filter_map(|m| {
            let endpoint = text_of(find(m, &["EndpointReference", "Address"])?).to_string();
            let xaddrs: Vec<String> = find(m, &["XAddrs"])
                .map(|n| text_of(n).split_whitespace().map(str::to_string).collect())
                .unwrap_or_default();
            let scopes = find(m, &["Scopes"]).map(text_of).unwrap_or("");
            Some(ProbeMatch {
                endpoint,
                xaddrs,
                name: scope(scopes, "name"),
                hardware: scope(scopes, "hardware"),
            })
        })
        .collect()
}

/// The value of an `onvif://www.onvif.org/<key>/<value>` scope, decoded.
fn scope(scopes: &str, key: &str) -> String {
    let prefix = format!("onvif://www.onvif.org/{key}/");
    scopes
        .split_whitespace()
        .find_map(|s| s.strip_prefix(&prefix))
        .map(percent_decode)
        .unwrap_or_default()
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Some(v) = std::str::from_utf8(&b[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---------------------------------------------------------------- streams

#[derive(Debug)]
pub enum Error {
    /// The camera refused the user name or password.
    Login,
    Other(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Login => f.write_str("the camera refused the user name or password"),
            Error::Other(e) => f.write_str(e),
        }
    }
}

impl From<String> for Error {
    fn from(e: String) -> Self {
        Error::Other(e)
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct DeviceInfo {
    pub manufacturer: String,
    pub model: String,
    pub firmware: String,
}

/// A media profile: one stream the camera offers.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Profile {
    pub token: String,
    pub name: String,
    /// Video encoding as the camera names it, e.g. `H264`, `H265`, `JPEG`.
    pub encoding: String,
    pub width: u32,
    pub height: u32,
    /// The RTSP address, or `None` when the camera gave none.
    pub uri: Option<String>,
}

/// Logs in to the device service at `xaddr` and lists its streams.
pub async fn streams(xaddr: &str, user: &str, pass: &str) -> Result<(DeviceInfo, Vec<Profile>), Error> {
    let device = url::Url::parse(xaddr).map_err(|e| format!("bad ONVIF address {xaddr}: {e}"))?;
    if device.scheme() != "http" {
        return Err(Error::Other(format!(
            "the camera's ONVIF address uses {}, which umfula does not support yet",
            device.scheme()
        )));
    }
    // WS-Security checks the timestamp against the camera's clock. Asking it
    // needs no login; a camera that does not answer gets our clock.
    let offset = match soap(&device, "<tds:GetSystemDateAndTime/>", None).await {
        Ok(xml) => parse_device_time(&xml).map(|t| t - unix_now()).unwrap_or(0),
        Err(_) => 0,
    };
    let login = Some(Login { user, pass, offset });
    let info = parse_device_info(&soap(&device, "<tds:GetDeviceInformation/>", login).await?);
    let caps = soap(
        &device,
        "<tds:GetCapabilities><tds:Category>Media</tds:Category></tds:GetCapabilities>",
        login,
    )
    .await?;
    // Some cameras serve every service at the device address.
    let media = parse_media_xaddr(&caps)
        .and_then(|a| url::Url::parse(&a).ok())
        .filter(|u| u.scheme() == "http")
        .map(|mut u| {
            // Talk to the address the camera was found at, not one it reports.
            let _ = u.set_host(device.host_str());
            let _ = u.set_port(device.port());
            u
        })
        .unwrap_or_else(|| device.clone());
    let mut profiles = parse_profiles(&soap(&media, "<trt:GetProfiles/>", login).await?);
    for p in &mut profiles {
        let body = format!(
            concat!(
                "<trt:GetStreamUri><trt:StreamSetup><tt:Stream>RTP-Unicast</tt:Stream>",
                "<tt:Transport><tt:Protocol>RTSP</tt:Protocol></tt:Transport></trt:StreamSetup>",
                "<trt:ProfileToken>{token}</trt:ProfileToken></trt:GetStreamUri>"
            ),
            token = xml_escape(&p.token)
        );
        p.uri = match soap(&media, &body, login).await {
            Ok(xml) => parse_stream_uri(&xml),
            Err(Error::Login) => return Err(Error::Login),
            Err(_) => None,
        };
    }
    Ok((info, profiles))
}

#[derive(Clone, Copy)]
struct Login<'a> {
    user: &'a str,
    pass: &'a str,
    /// Camera clock minus ours, in seconds.
    offset: i64,
}

/// Sends one SOAP request and returns the response envelope.
async fn soap(url: &url::Url, body: &str, login: Option<Login<'_>>) -> Result<String, Error> {
    let header = match login {
        Some(l) => {
            let nonce: [u8; 16] = rand::random();
            let created = rfc3339(unix_now() + l.offset);
            security_header(l.user, l.pass, &nonce, &created)
        }
        None => String::new(),
    };
    let envelope = format!(
        concat!(
            r#"<?xml version="1.0" encoding="UTF-8"?>"#,
            r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope" xmlns:tds="http://www.onvif.org/ver10/device/wsdl" xmlns:trt="http://www.onvif.org/ver10/media/wsdl" xmlns:tt="http://www.onvif.org/ver10/schema">"#,
            "{header}<s:Body>{body}</s:Body></s:Envelope>"
        ),
        header = header,
        body = body
    );
    let (status, text) = http_post(url, &envelope).await?;
    if status == 401 || is_auth_fault(&text) {
        return Err(Error::Login);
    }
    if !(200..300).contains(&status) {
        let reason = fault_reason(&text).unwrap_or_default();
        return Err(Error::Other(format!("ONVIF request failed: HTTP {status} {reason}").trim_end().to_string()));
    }
    Ok(text)
}

/// The WS-Security header with a UsernameToken password digest:
/// base64(SHA-1(nonce + created + password)).
fn security_header(user: &str, pass: &str, nonce: &[u8], created: &str) -> String {
    let mut h = Sha1::new();
    h.update(nonce);
    h.update(created.as_bytes());
    h.update(pass.as_bytes());
    let b64 = base64::engine::general_purpose::STANDARD;
    format!(
        concat!(
            r#"<s:Header><Security s:mustUnderstand="1" xmlns="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-secext-1.0.xsd">"#,
            "<UsernameToken><Username>{user}</Username>",
            r#"<Password Type="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-username-token-profile-1.0#PasswordDigest">{digest}</Password>"#,
            r#"<Nonce EncodingType="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-soap-message-security-1.0#Base64Binary">{nonce}</Nonce>"#,
            r#"<Created xmlns="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-utility-1.0.xsd">{created}</Created>"#,
            "</UsernameToken></Security></s:Header>"
        ),
        user = xml_escape(user),
        digest = b64.encode(h.finalize()),
        nonce = b64.encode(nonce),
        created = created
    )
}

/// A minimal HTTP/1.1 POST: one request per connection.
async fn http_post(url: &url::Url, body: &str) -> Result<(u16, String), Error> {
    let host = url.host_str().ok_or_else(|| Error::Other("ONVIF address without a host".into()))?.to_string();
    let port = url.port_or_known_default().unwrap_or(80);
    let mut target = url.path().to_string();
    if let Some(q) = url.query() {
        target.push('?');
        target.push_str(q);
    }
    let host_header = match url.port() {
        Some(p) => format!("{host}:{p}"),
        None => host.clone(),
    };
    let request = format!(
        "POST {target} HTTP/1.1\r\nHost: {host_header}\r\nContent-Type: application/soap+xml; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\nUser-Agent: umfula\r\n\r\n{body}",
        body.len()
    );
    let addr = (host.trim_start_matches('[').trim_end_matches(']').to_string(), port);
    let exchange = async {
        let mut s = tokio::net::TcpStream::connect(addr).await?;
        s.write_all(request.as_bytes()).await?;
        let mut raw = Vec::new();
        (&mut s).take(MAX_RESPONSE as u64).read_to_end(&mut raw).await?;
        Ok::<_, std::io::Error>(raw)
    };
    let raw = match tokio::time::timeout(HTTP_TIMEOUT, exchange).await {
        Ok(Ok(raw)) => raw,
        Ok(Err(e)) => return Err(Error::Other(format!("cannot reach {host}:{port}: {e}"))),
        Err(_) => return Err(Error::Other(format!("{host}:{port} did not answer in time"))),
    };
    parse_http_response(&raw).map_err(Error::Other)
}

fn parse_http_response(raw: &[u8]) -> Result<(u16, String), String> {
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut resp = httparse::Response::new(&mut headers);
    let head_len = match resp.parse(raw) {
        Ok(httparse::Status::Complete(n)) => n,
        Ok(httparse::Status::Partial) => return Err("the camera's HTTP answer was cut short".into()),
        Err(e) => return Err(format!("bad HTTP answer from the camera: {e}")),
    };
    let status = resp.code.unwrap_or(0);
    let chunked = resp.headers.iter().any(|h| {
        h.name.eq_ignore_ascii_case("transfer-encoding")
            && String::from_utf8_lossy(h.value).to_ascii_lowercase().contains("chunked")
    });
    let body = &raw[head_len..];
    let body = if chunked { dechunk(body) } else { body.to_vec() };
    Ok((status, String::from_utf8_lossy(&body).into_owned()))
}

fn dechunk(mut b: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(eol) = b.windows(2).position(|w| w == b"\r\n") {
        let size_text = String::from_utf8_lossy(&b[..eol]);
        let size_hex = size_text.split(';').next().unwrap_or("").trim();
        let Ok(size) = usize::from_str_radix(size_hex, 16) else { break };
        b = &b[eol + 2..];
        if size == 0 || size > b.len() {
            out.extend_from_slice(&b[..size.min(b.len())]);
            break;
        }
        out.extend_from_slice(&b[..size]);
        b = b.get(size + 2..).unwrap_or(&[]);
    }
    out
}

// ---------------------------------------------------------------- parsing

fn find<'a, 'i>(n: roxmltree::Node<'a, 'i>, path: &[&str]) -> Option<roxmltree::Node<'a, 'i>> {
    let mut cur = n;
    for name in path {
        cur = cur.descendants().find(|c| c.is_element() && c.tag_name().name() == *name && *c != cur)?;
    }
    Some(cur)
}

fn text_of<'a>(n: roxmltree::Node<'a, '_>) -> &'a str {
    n.text().unwrap_or("").trim()
}

fn child_text(n: roxmltree::Node<'_, '_>, path: &[&str]) -> String {
    find(n, path).map(text_of).unwrap_or("").to_string()
}

fn doc_text(xml: &str, path: &[&str]) -> Option<String> {
    let doc = roxmltree::Document::parse(xml).ok()?;
    find(doc.root(), path).map(|n| text_of(n).to_string())
}

fn parse_device_info(xml: &str) -> DeviceInfo {
    DeviceInfo {
        manufacturer: doc_text(xml, &["Manufacturer"]).unwrap_or_default(),
        model: doc_text(xml, &["Model"]).unwrap_or_default(),
        firmware: doc_text(xml, &["FirmwareVersion"]).unwrap_or_default(),
    }
}

fn parse_media_xaddr(xml: &str) -> Option<String> {
    doc_text(xml, &["Media", "XAddr"]).filter(|s| !s.is_empty())
}

fn parse_profiles(xml: &str) -> Vec<Profile> {
    let Ok(doc) = roxmltree::Document::parse(xml) else {
        return Vec::new();
    };
    doc.descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == "Profiles")
        .filter_map(|p| {
            let token = p.attribute("token")?.to_string();
            let name = p
                .children()
                .find(|c| c.tag_name().name() == "Name")
                .map(|c| text_of(c).to_string())
                .unwrap_or_default();
            let enc = find(p, &["VideoEncoderConfiguration"]);
            Some(Profile {
                token,
                name,
                encoding: enc.map(|e| child_text(e, &["Encoding"])).unwrap_or_default(),
                width: enc.and_then(|e| child_text(e, &["Resolution", "Width"]).parse().ok()).unwrap_or(0),
                height: enc.and_then(|e| child_text(e, &["Resolution", "Height"]).parse().ok()).unwrap_or(0),
                uri: None,
            })
        })
        .collect()
}

fn parse_stream_uri(xml: &str) -> Option<String> {
    doc_text(xml, &["MediaUri", "Uri"]).filter(|s| !s.is_empty())
}

/// The camera's UTC clock as Unix seconds.
fn parse_device_time(xml: &str) -> Option<i64> {
    let doc = roxmltree::Document::parse(xml).ok()?;
    let utc = find(doc.root(), &["UTCDateTime"])?;
    let num = |path: &[&str]| child_text(utc, path).parse::<i64>().ok();
    let days = days_from_civil(num(&["Date", "Year"])?, num(&["Date", "Month"])?, num(&["Date", "Day"])?);
    Some(days * 86400 + num(&["Time", "Hour"])? * 3600 + num(&["Time", "Minute"])? * 60 + num(&["Time", "Second"])?)
}

fn is_auth_fault(xml: &str) -> bool {
    xml.contains("Fault")
        && ["NotAuthorized", "FailedAuthentication", "InvalidSecurity", "UsernameMissing"]
            .iter()
            .any(|k| xml.contains(k))
}

fn fault_reason(xml: &str) -> Option<String> {
    doc_text(xml, &["Reason", "Text"])
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

// ---------------------------------------------------------------- time, ids

fn unix_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Days since 1970-01-01 (H. Hinnant's algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

fn rfc3339(secs: i64) -> String {
    let (y, mo, d) = civil_from_days(secs.div_euclid(86400));
    let s = secs.rem_euclid(86400);
    format!("{y:04}-{mo:02}-{d:02}T{:02}:{:02}:{:02}Z", s / 3600, s / 60 % 60, s % 60)
}

fn uuid_v4() -> String {
    let mut b: [u8; 16] = rand::random();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(format!("{}/tests/fixtures/onvif/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
    }

    #[test]
    fn probe_is_valid_xml() {
        let p = probe_message();
        let doc = roxmltree::Document::parse(&p).unwrap();
        assert!(doc.descendants().any(|n| n.tag_name().name() == "Probe"));
        assert!(p.contains("dn:NetworkVideoTransmitter"));
    }

    #[test]
    fn thingino_probe_match() {
        let m = parse_probe_matches(&fixture("probe-match.xml"));
        assert_eq!(
            m,
            vec![ProbeMatch {
                endpoint: "urn:uuid:0280c5b1-451c-53c9-96e8-2f3445307dba".into(),
                xaddrs: vec!["http://192.0.2.10/onvif/device_service".into()],
                name: String::new(),
                hardware: String::new(),
            }]
        );
        assert!(parse_probe_matches("<not-a-match/>").is_empty());
        assert!(parse_probe_matches("garbage").is_empty());
    }

    #[test]
    fn scopes() {
        let s = "onvif://www.onvif.org/type/video_encoder onvif://www.onvif.org/name/Front%20Door onvif://www.onvif.org/hardware/IPC-T1";
        assert_eq!(scope(s, "name"), "Front Door");
        assert_eq!(scope(s, "hardware"), "IPC-T1");
        assert_eq!(scope(s, "location"), "");
        assert_eq!(percent_decode("a%2"), "a%2");
    }

    #[test]
    fn thingino_responses() {
        let info = parse_device_info(&fixture("info.xml"));
        assert_eq!(info.manufacturer, "Thingino");
        assert_eq!(info.model, "wyze_cam4_t41nq_os04d10_atbm6062s");
        assert_eq!(parse_media_xaddr(&fixture("caps.xml")).as_deref(), Some("http://192.0.2.10/onvif/media_service"));
        let p = parse_profiles(&fixture("profiles.xml"));
        assert_eq!(p.len(), 2);
        assert_eq!((p[0].token.as_str(), p[0].name.as_str(), p[0].encoding.as_str()), ("Profile_0", "Profile_0", "H264"));
        assert_eq!((p[0].width, p[0].height), (1920, 1080));
        assert_eq!((p[1].width, p[1].height), (640, 360));
        assert_eq!(parse_stream_uri(&fixture("uri.xml")).as_deref(), Some("rtsp://192.0.2.10:554/ch1"));
        assert_eq!(parse_device_time(&fixture("time.xml")), Some(days_from_civil(2026, 12, 1) * 86400 + 8 * 3600 + 32 * 60 + 19));
        assert!(is_auth_fault(&fixture("noauth.xml")));
        assert!(!is_auth_fault(&fixture("profiles.xml")));
    }

    #[test]
    fn password_digest() {
        // Same inputs through Python's hashlib/base64.
        let h = security_header("admin", "secret", b"0123456789abcdef", "2026-12-01T08:00:00Z");
        assert!(h.contains(">Q6E2/S2nbLm8vYmny497uNZVb9Q=<"), "{h}");
        assert!(h.contains(">MDEyMzQ1Njc4OWFiY2RlZg==<"));
        assert!(security_header("a<b", "x", b"n", "t").contains("<Username>a&lt;b</Username>"));
    }

    #[test]
    fn dates() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(days_from_civil(2026, 12, 1) * 86400 + 8 * 3600 + 5), "2026-12-01T08:00:05Z");
        assert_eq!(rfc3339(days_from_civil(2024, 2, 29) * 86400 + 86399), "2024-02-29T23:59:59Z");
    }

    #[test]
    fn http_answers() {
        let plain = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello";
        assert_eq!(parse_http_response(plain).unwrap(), (200, "hello".into()));
        let chunked = b"HTTP/1.1 401 Unauthorized\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6;x=y\r\n world\r\n0\r\n\r\n";
        assert_eq!(parse_http_response(chunked).unwrap(), (401, "hello world".into()));
        assert!(parse_http_response(b"HTTP/1.1 200").is_err());
    }

    #[test]
    fn uuids() {
        let u = uuid_v4();
        assert_eq!(u.len(), 36);
        assert_eq!(&u[14..15], "4");
    }
}
