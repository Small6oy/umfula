//! ONVIF output: a stream shown as an ONVIF camera (Profile S), so NVRs
//! that add cameras over ONVIF (UniFi Protect, Home Assistant, Synology,
//! Blue Iris, ...) can find and add it.
//!
//! Each ONVIF client is one virtual device with its own HTTP port (from
//! 8600 up, kept across restarts), answering the device and media services
//! at the standard paths (`/onvif/device_service`, `/onvif/media_service`).
//! Its own port, because NVRs only ask for a camera's address and port.
//! GetStreamUri hands out umfula's own RTSP URL, so the video still comes
//! from the RTSP server and costs what an RTSP client costs. The port is
//! open only while the client exists, and WS-Discovery (UDP 3702) only
//! while at least one ONVIF client exists. There is no snapshot, PTZ,
//! imaging or events.
//!
//! Login: each device has its own user and password (shown on the client's
//! panel), checked with WS-UsernameToken. The RTSP URL itself has no login,
//! like every umfula play URL.
//!
//! Every device's scopes include `onvif://www.onvif.org/hardware/umfula`,
//! so umfula's own ONVIF discovery can leave these devices out.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::net::UdpSocket;
use tracing::{debug, info, warn};

use crate::clients::ClientConfig;
use crate::hub::{Codec, Hub};

const WSD_ADDR: Ipv4Addr = Ipv4Addr::new(239, 255, 255, 250);
const WSD_PORT: u16 = 3702;
const USER: &str = "umfula";
/// The first port tried for a new ONVIF device.
const FIRST_PORT: u16 = 8600;
/// The scope umfula's ONVIF discovery skips.
pub const HARDWARE_SCOPE: &str = "onvif://www.onvif.org/hardware/umfula";

pub struct Onvif {
    hub: Arc<Hub>,
    rtsp_port: u16,
    /// umfula's HTTP port, when snapshots can be taken (GetSnapshotUri).
    snapshot_port: Option<u16>,
    data_dir: Option<PathBuf>,
    devices: Mutex<BTreeMap<String, Device>>,
    discovery: Mutex<Option<tokio::task::AbortHandle>>,
}

#[derive(Clone)]
struct Device {
    cfg: ClientConfig,
    login: Login,
    server: Option<tokio::task::AbortHandle>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Login {
    username: String,
    password: String,
    /// The device's HTTP port; 0 until one is picked.
    #[serde(default)]
    port: u16,
}

/// A SOAP answer: HTTP status and body.
pub struct Reply(pub u16, pub String);

impl Onvif {
    pub fn new(hub: Arc<Hub>, rtsp_port: u16, snapshot_port: Option<u16>, data_dir: Option<PathBuf>) -> Arc<Self> {
        Arc::new(Self {
            hub,
            rtsp_port,
            snapshot_port,
            data_dir,
            devices: Mutex::new(BTreeMap::new()),
            discovery: Mutex::new(None),
        })
    }

    fn dir(&self, id: &str) -> Option<PathBuf> {
        Some(self.data_dir.as_ref()?.join("clients").join(id))
    }

    /// The device's login: kept in `clients/<id>/onvif.json`, made on first use.
    fn login(&self, id: &str) -> Login {
        if let Some(dir) = self.dir(id)
            && let Ok(bytes) = std::fs::read(dir.join("onvif.json"))
            && let Ok(l) = serde_json::from_slice::<Login>(&bytes)
        {
            return l;
        }
        fresh_login()
    }

    fn save_login(&self, id: &str, l: &Login) {
        let Some(dir) = self.dir(id) else { return };
        if let Err(e) = crate::store::write_private(&dir, "onvif.json", &serde_json::to_vec_pretty(l).unwrap_or_default()) {
            warn!(client = id, "ONVIF login not saved: {e:#}");
        }
    }

    /// Opens the device's port: its saved one, else the first free one from
    /// FIRST_PORT that no other device has.
    fn bind(&self, id: &str, login: &mut Login) -> Option<std::net::TcpListener> {
        let taken: Vec<u16> = self.devices.lock().unwrap().values().filter(|d| d.cfg.id != id).map(|d| d.login.port).collect();
        let try_port = |p: u16| {
            let l = std::net::TcpListener::bind((Ipv4Addr::UNSPECIFIED, p)).ok()?;
            l.set_nonblocking(true).ok()?;
            Some(l)
        };
        if login.port != 0 {
            match try_port(login.port) {
                Some(l) => return Some(l),
                None => warn!(client = id, port = login.port, "ONVIF port taken, picking another"),
            }
        }
        for p in FIRST_PORT..FIRST_PORT + 200 {
            if taken.contains(&p) {
                continue;
            }
            if let Some(l) = try_port(p) {
                login.port = p;
                return Some(l);
            }
        }
        None
    }

    /// Serves one device's SOAP services on its own port.
    fn serve(self: &Arc<Self>, id: String, listener: std::net::TcpListener) -> Option<tokio::task::AbortHandle> {
        use axum::body::Bytes;
        use axum::extract::State;
        use axum::http::{HeaderMap, StatusCode, Uri, header};
        use axum::response::IntoResponse;
        let listener = tokio::net::TcpListener::from_std(listener).ok()?;
        let handler = |State((this, id)): State<(Arc<Onvif>, String)>, uri: Uri, headers: HeaderMap, body: Bytes| async move {
            let host = headers.get(header::HOST).and_then(|h| h.to_str().ok()).unwrap_or("localhost").to_string();
            let media = uri.path().contains("media");
            let Reply(code, xml) = this.soap(&id, media, &host, &body);
            (
                StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                [(header::CONTENT_TYPE, "application/soap+xml; charset=utf-8")],
                xml,
            )
                .into_response()
        };
        let app = axum::Router::new().fallback(axum::routing::post(handler)).with_state((self.clone(), id));
        Some(tokio::spawn(async move { let _ = axum::serve(listener, app).await; }).abort_handle())
    }

    /// The device appears; discovery starts with the first one.
    pub fn start(self: &Arc<Self>, c: &ClientConfig) {
        if let Some(old) = self.devices.lock().unwrap().remove(&c.id)
            && let Some(h) = old.server
        {
            h.abort();
        }
        let mut login = self.login(&c.id);
        let server = match self.bind(&c.id, &mut login) {
            Some(l) => {
                info!(client = %c.name, port = login.port, "ONVIF device listening");
                self.serve(c.id.clone(), l)
            }
            None => {
                warn!(client = %c.name, "ONVIF: no free port from {FIRST_PORT}");
                None
            }
        };
        self.save_login(&c.id, &login);
        let d = Device { cfg: c.clone(), login, server };
        self.devices.lock().unwrap().insert(c.id.clone(), d.clone());
        let mut disc = self.discovery.lock().unwrap();
        if disc.is_none() {
            let this = self.clone();
            *disc = Some(tokio::spawn(async move { this.discovery().await }).abort_handle());
        }
        drop(disc);
        let this = self.clone();
        tokio::spawn(async move { this.announce(&d, true).await });
    }

    /// The device goes; with `forget` its login too. Discovery stops with the last one.
    pub fn stop(self: &Arc<Self>, id: &str, forget: bool) {
        let gone = self.devices.lock().unwrap().remove(id);
        if let Some(h) = gone.as_ref().and_then(|d| d.server.clone()) {
            h.abort();
        }
        if forget
            && let Some(dir) = self.dir(id)
        {
            let _ = std::fs::remove_file(dir.join("onvif.json"));
            let _ = std::fs::remove_dir(&dir);
        }
        if let Some(d) = gone {
            let this = self.clone();
            let last = self.devices.lock().unwrap().is_empty();
            tokio::spawn(async move {
                this.announce(&d, false).await;
                if last && this.devices.lock().unwrap().is_empty()
                    && let Some(h) = this.discovery.lock().unwrap().take()
                {
                    h.abort();
                    info!("ONVIF discovery stopped (no ONVIF clients)");
                }
            });
        }
    }

    pub fn status(&self, id: &str) -> Value {
        let devices = self.devices.lock().unwrap();
        let Some(d) = devices.get(id) else { return json!({}) };
        json!({
            "username": d.login.username,
            "password": d.login.password,
            "path": "/onvif/device_service",
            "port": d.login.port,
            "listening": d.server.is_some(),
            "uuid": uuid(id),
        })
    }

    /// Answers one SOAP request to a device's service (`media` for the
    /// media service, else the device service).
    pub fn soap(&self, id: &str, media: bool, host: &str, body: &[u8]) -> Reply {
        let Some(d) = self.devices.lock().unwrap().get(id).cloned() else {
            return Reply(404, "no ONVIF client with this id".into());
        };
        let Ok(text) = std::str::from_utf8(body) else { return fault_reply("Sender", "ter:InvalidArgVal", "not UTF-8") };
        let Ok(doc) = roxmltree::Document::parse(text) else {
            return fault_reply("Sender", "ter:WellFormed", "the request is not well-formed XML");
        };
        let Some(op) = doc
            .descendants()
            .find(|n| n.has_tag_name("Body"))
            .and_then(|b| b.children().find(|c| c.is_element()))
        else {
            return fault_reply("Sender", "ter:InvalidArgVal", "no SOAP body");
        };
        let name = op.tag_name().name();
        let public = matches!(
            name,
            "GetSystemDateAndTime" | "GetServices" | "GetServiceCapabilities" | "GetCapabilities" | "GetHostname" | "GetEndpointReference"
        );
        if !public && !authorised(&doc, &d.login) {
            debug!(client = %d.cfg.name, op = name, "ONVIF request without a valid login");
            return fault_reply("Sender", "ter:NotAuthorized", "sender not authorized");
        }
        let arg = |tag: &str| op.descendants().find(|n| n.has_tag_name(tag)).and_then(|n| n.text()).map(|t| t.trim().to_string());
        let ctx = Ctx { this: self, d: &d, host, media };
        match ctx.answer(name, &arg) {
            Some(xml) => Reply(200, envelope(&xml)),
            None => fault_reply("Receiver", "ter:ActionNotSupported", &format!("{name} is not supported")),
        }
    }

    /// Hello (`up`) or Bye, sent to the multicast group.
    async fn announce(&self, d: &Device, up: bool) {
        let Ok(sock) = UdpSocket::bind("0.0.0.0:0").await else { return };
        let ip = local_ip_towards(IpAddr::V4(WSD_ADDR)).unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        let msg = if up { hello(d, &xaddr(ip, d.login.port)) } else { bye(d) };
        let _ = sock.send_to(msg.as_bytes(), (WSD_ADDR, WSD_PORT)).await;
    }


    /// The WS-Discovery responder: answers Probes for every ONVIF client.
    async fn discovery(self: Arc<Self>) {
        let sock = match wsd_socket() {
            Ok(s) => s,
            Err(e) => {
                warn!("ONVIF discovery off: cannot listen on UDP {WSD_PORT}: {e}");
                return;
            }
        };
        info!("ONVIF discovery listening on UDP {WSD_PORT}");
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            let Ok((n, from)) = sock.recv_from(&mut buf).await else {
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            };
            let Some(probe) = parse_probe(&buf[..n]) else { continue };
            let devices: Vec<Device> = self.devices.lock().unwrap().values().cloned().collect();
            if devices.is_empty() || !probe.wants_cameras {
                continue;
            }
            let ip = local_ip_towards(from.ip()).unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
            for d in devices.iter().filter(|d| d.server.is_some()) {
                let msg = probe_match(d, &xaddr(ip, d.login.port), &probe.message_id);
                let _ = sock.send_to(msg.as_bytes(), from).await;
            }
            debug!(%from, devices = devices.len(), "answered an ONVIF probe");
        }
    }
}

/// Context for one SOAP answer.
struct Ctx<'a> {
    this: &'a Onvif,
    d: &'a Device,
    /// The Host header: how the client reached umfula.
    host: &'a str,
    /// Asked on the media service.
    media: bool,
}

/// A stream offered as one ONVIF profile.
struct Profile {
    token: &'static str,
    name: &'static str,
    stream: String,
    codec: &'static str,
    width: u32,
    height: u32,
}

impl Ctx<'_> {
    fn base(&self) -> String {
        format!("http://{}/onvif", self.host)
    }

    /// The host part of the Host header, for the RTSP URL.
    fn host_only(&self) -> &str {
        let h = self.host;
        if let Some(rest) = h.strip_prefix('[') {
            return rest.split(']').next().map_or(h, |v| &h[..v.len() + 2]);
        }
        h.rsplit_once(':').map_or(h, |(a, _)| a)
    }

    fn profiles(&self) -> Vec<Profile> {
        let mut out = vec![self.profile("Profile_1", "Main", &self.d.cfg.stream)];
        if let Some(sub) = &self.d.cfg.sub {
            out.push(self.profile("Profile_2", "Sub", sub));
        }
        out
    }

    fn profile(&self, token: &'static str, name: &'static str, stream: &str) -> Profile {
        let info = self.this.hub.get(stream).and_then(|s| s.info_now());
        let video = info.as_ref().and_then(|i| i.tracks.iter().find(|t| t.is_video()).cloned());
        let mut codec = match video.as_ref().map(|t| t.codec) {
            Some(Codec::H265) => "H265",
            _ => "H264",
        };
        let (mut width, mut height) = video
            .as_ref()
            .filter(|t| t.codec == Codec::H264)
            .and_then(|t| t.fmtp.as_deref())
            .and_then(crate::h264::size_from_fmtp)
            .unwrap_or(if token == "Profile_1" { (1920, 1080) } else { (640, 360) });
        // What the client was set to receive (its RTSP URL carries its id,
        // so the stream it plays is converted to this).
        let want = self.d.cfg.want();
        if let Some(first) = want.video.first() {
            let have = if codec == "H265" { crate::convert::VideoCodec::H265 } else { crate::convert::VideoCodec::H264 };
            if !want.video.contains(&have) {
                codec = if *first == crate::convert::VideoCodec::H265 { "H265" } else { "H264" };
            }
        }
        if let Some(max) = want.max_height.filter(|m| *m < height) {
            width = (width * max / height.max(1) + 1) & !1;
            height = max;
        }
        Profile { token, name, stream: stream.to_string(), codec, width, height }
    }

    fn answer(&self, op: &str, arg: &dyn Fn(&str) -> Option<String>) -> Option<String> {
        let base = self.base();
        let d = self.d;
        Some(match op {
            // Device service.
            "GetSystemDateAndTime" => {
                let (y, mo, da, h, mi, s) = utc_now();
                format!(
                    "<tds:GetSystemDateAndTimeResponse><tds:SystemDateAndTime><tt:DateTimeType>NTP</tt:DateTimeType>\
                     <tt:DaylightSavings>false</tt:DaylightSavings><tt:TimeZone><tt:TZ>UTC0</tt:TZ></tt:TimeZone>\
                     <tt:UTCDateTime><tt:Time><tt:Hour>{h}</tt:Hour><tt:Minute>{mi}</tt:Minute><tt:Second>{s}</tt:Second></tt:Time>\
                     <tt:Date><tt:Year>{y}</tt:Year><tt:Month>{mo}</tt:Month><tt:Day>{da}</tt:Day></tt:Date></tt:UTCDateTime>\
                     </tds:SystemDateAndTime></tds:GetSystemDateAndTimeResponse>"
                )
            }
            "GetDeviceInformation" => format!(
                "<tds:GetDeviceInformationResponse><tds:Manufacturer>umfula</tds:Manufacturer><tds:Model>{}</tds:Model>\
                 <tds:FirmwareVersion>{}</tds:FirmwareVersion><tds:SerialNumber>{}</tds:SerialNumber>\
                 <tds:HardwareId>umfula</tds:HardwareId></tds:GetDeviceInformationResponse>",
                xml(&d.cfg.name),
                env!("CARGO_PKG_VERSION"),
                d.cfg.id
            ),
            "GetCapabilities" => format!(
                "<tds:GetCapabilitiesResponse><tds:Capabilities>\
                 <tt:Device><tt:XAddr>{base}/device_service</tt:XAddr>\
                 <tt:Network><tt:IPFilter>false</tt:IPFilter><tt:ZeroConfiguration>false</tt:ZeroConfiguration><tt:IPVersion6>false</tt:IPVersion6><tt:DynDNS>false</tt:DynDNS></tt:Network>\
                 <tt:System><tt:DiscoveryResolve>false</tt:DiscoveryResolve><tt:DiscoveryBye>true</tt:DiscoveryBye><tt:RemoteDiscovery>false</tt:RemoteDiscovery>\
                 <tt:SystemBackup>false</tt:SystemBackup><tt:SystemLogging>false</tt:SystemLogging><tt:FirmwareUpgrade>false</tt:FirmwareUpgrade>\
                 <tt:SupportedVersions><tt:Major>2</tt:Major><tt:Minor>60</tt:Minor></tt:SupportedVersions></tt:System>\
                 <tt:Security><tt:TLS1.1>false</tt:TLS1.1><tt:TLS1.2>false</tt:TLS1.2><tt:OnboardKeyGeneration>false</tt:OnboardKeyGeneration>\
                 <tt:AccessPolicyConfig>false</tt:AccessPolicyConfig><tt:X.509Token>false</tt:X.509Token><tt:SAMLToken>false</tt:SAMLToken>\
                 <tt:KerberosToken>false</tt:KerberosToken><tt:RELToken>false</tt:RELToken></tt:Security></tt:Device>\
                 <tt:Media><tt:XAddr>{base}/media_service</tt:XAddr><tt:StreamingCapabilities><tt:RTPMulticast>false</tt:RTPMulticast>\
                 <tt:RTP_TCP>true</tt:RTP_TCP><tt:RTP_RTSP_TCP>true</tt:RTP_RTSP_TCP></tt:StreamingCapabilities></tt:Media>\
                 </tds:Capabilities></tds:GetCapabilitiesResponse>"
            ),
            "GetServices" => format!(
                "<tds:GetServicesResponse>\
                 <tds:Service><tds:Namespace>http://www.onvif.org/ver10/device/wsdl</tds:Namespace><tds:XAddr>{base}/device_service</tds:XAddr>\
                 <tds:Version><tt:Major>2</tt:Major><tt:Minor>60</tt:Minor></tds:Version></tds:Service>\
                 <tds:Service><tds:Namespace>http://www.onvif.org/ver10/media/wsdl</tds:Namespace><tds:XAddr>{base}/media_service</tds:XAddr>\
                 <tds:Version><tt:Major>2</tt:Major><tt:Minor>60</tt:Minor></tds:Version></tds:Service>\
                 </tds:GetServicesResponse>"
            ),
            "GetServiceCapabilities" => {
                if self.media {
                    format!(
                        "<trt:GetServiceCapabilitiesResponse><trt:Capabilities SnapshotUri=\"{}\" Rotation=\"false\" OSD=\"false\">\
                         <trt:ProfileCapabilities MaximumNumberOfProfiles=\"2\"/>\
                         <trt:StreamingCapabilities RTPMulticast=\"false\" RTP_TCP=\"true\" RTP_RTSP_TCP=\"true\"/>\
                         </trt:Capabilities></trt:GetServiceCapabilitiesResponse>",
                        self.this.snapshot_port.is_some()
                    )
                } else {
                    "<tds:GetServiceCapabilitiesResponse><tds:Capabilities><tds:Network IPFilter=\"false\" ZeroConfiguration=\"false\"/>\
                     <tds:Security UsernameToken=\"true\"/><tds:System DiscoveryBye=\"true\"/></tds:Capabilities>\
                     </tds:GetServiceCapabilitiesResponse>"
                        .to_string()
                }
            }
            "GetScopes" => {
                let scopes: String = scopes(d)
                    .iter()
                    .map(|s| format!("<tds:Scopes><tt:ScopeDef>Fixed</tt:ScopeDef><tt:ScopeItem>{}</tt:ScopeItem></tds:Scopes>", xml(s)))
                    .collect();
                format!("<tds:GetScopesResponse>{scopes}</tds:GetScopesResponse>")
            }
            "GetHostname" => format!(
                "<tds:GetHostnameResponse><tds:HostnameInformation><tt:FromDHCP>false</tt:FromDHCP><tt:Name>umfula-{}</tt:Name>\
                 </tds:HostnameInformation></tds:GetHostnameResponse>",
                d.cfg.id
            ),
            "GetNetworkInterfaces" => format!(
                // A stable made-up MAC (locally administered), which some NVRs use as the device's id.
                "<tds:GetNetworkInterfacesResponse><tds:NetworkInterfaces token=\"eth0\"><tt:Enabled>true</tt:Enabled>\
                 <tt:Info><tt:Name>eth0</tt:Name><tt:HwAddress>{}</tt:HwAddress><tt:MTU>1500</tt:MTU></tt:Info>\
                 <tt:IPv4><tt:Enabled>true</tt:Enabled><tt:Config><tt:Manual><tt:Address>{}</tt:Address><tt:PrefixLength>24</tt:PrefixLength></tt:Manual>\
                 <tt:DHCP>false</tt:DHCP></tt:Config></tt:IPv4></tds:NetworkInterfaces></tds:GetNetworkInterfacesResponse>",
                mac(&d.cfg.id),
                xml(self.host_only())
            ),
            "GetNetworkProtocols" => format!(
                "<tds:GetNetworkProtocolsResponse>\
                 <tds:NetworkProtocols><tt:Name>HTTP</tt:Name><tt:Enabled>true</tt:Enabled><tt:Port>{}</tt:Port></tds:NetworkProtocols>\
                 <tds:NetworkProtocols><tt:Name>RTSP</tt:Name><tt:Enabled>true</tt:Enabled><tt:Port>{}</tt:Port></tds:NetworkProtocols>\
                 </tds:GetNetworkProtocolsResponse>",
                self.d.login.port, self.this.rtsp_port
            ),
            // Media service.
            "GetProfiles" => {
                let all: String = self.profiles().iter().map(|p| self.profile_xml("trt:Profiles", p)).collect();
                format!("<trt:GetProfilesResponse>{all}</trt:GetProfilesResponse>")
            }
            "GetProfile" => {
                let p = self.find(arg("ProfileToken"))?;
                format!("<trt:GetProfileResponse>{}</trt:GetProfileResponse>", self.profile_xml("trt:Profile", &p))
            }
            "GetStreamUri" => {
                let p = self.find(arg("ProfileToken"))?;
                let host = self.host_only();
                format!(
                    "<trt:GetStreamUriResponse><trt:MediaUri><tt:Uri>rtsp://{}:{}/{}?client={}</tt:Uri>\
                     <tt:InvalidAfterConnect>false</tt:InvalidAfterConnect><tt:InvalidAfterReboot>false</tt:InvalidAfterReboot>\
                     <tt:Timeout>PT0S</tt:Timeout></trt:MediaUri></trt:GetStreamUriResponse>",
                    xml(host),
                    self.this.rtsp_port,
                    xml(&p.stream),
                    // Tells umfula's RTSP server whose connection this is.
                    xml(&self.d.cfg.id)
                )
            }
            "GetSnapshotUri" => {
                let p = self.find(arg("ProfileToken"))?;
                let port = self.this.snapshot_port?;
                format!(
                    "<trt:GetSnapshotUriResponse><trt:MediaUri><tt:Uri>http://{}:{}/snapshot/{}.jpg</tt:Uri>\
                     <tt:InvalidAfterConnect>false</tt:InvalidAfterConnect><tt:InvalidAfterReboot>false</tt:InvalidAfterReboot>\
                     <tt:Timeout>PT0S</tt:Timeout></trt:MediaUri></trt:GetSnapshotUriResponse>",
                    xml(self.host_only()),
                    port,
                    xml(&url_path(&p.stream))
                )
            }
            "GetVideoSources" => {
                let p = &self.profiles()[0];
                format!(
                    "<trt:GetVideoSourcesResponse><trt:VideoSources token=\"VideoSource_1\"><tt:Framerate>15</tt:Framerate>\
                     <tt:Resolution><tt:Width>{}</tt:Width><tt:Height>{}</tt:Height></tt:Resolution></trt:VideoSources></trt:GetVideoSourcesResponse>",
                    p.width, p.height
                )
            }
            "GetVideoSourceConfigurations" => format!(
                "<trt:GetVideoSourceConfigurationsResponse>{}</trt:GetVideoSourceConfigurationsResponse>",
                self.source_config_xml("trt:Configurations")
            ),
            "GetVideoSourceConfiguration" => format!(
                "<trt:GetVideoSourceConfigurationResponse>{}</trt:GetVideoSourceConfigurationResponse>",
                self.source_config_xml("trt:Configuration")
            ),
            "GetVideoEncoderConfigurations" => {
                let all: String = self.profiles().iter().map(|p| encoder_xml("trt:Configurations", p)).collect();
                format!("<trt:GetVideoEncoderConfigurationsResponse>{all}</trt:GetVideoEncoderConfigurationsResponse>")
            }
            "GetVideoEncoderConfiguration" => {
                let token = arg("ConfigurationToken")?;
                let p = self.profiles().into_iter().find(|p| encoder_token(p) == token)?;
                format!(
                    "<trt:GetVideoEncoderConfigurationResponse>{}</trt:GetVideoEncoderConfigurationResponse>",
                    encoder_xml("trt:Configuration", &p)
                )
            }
            "GetAudioSources" => "<trt:GetAudioSourcesResponse/>".to_string(),
            "GetAudioEncoderConfigurations" => "<trt:GetAudioEncoderConfigurationsResponse/>".to_string(),
            "GetAudioSourceConfigurations" => "<trt:GetAudioSourceConfigurationsResponse/>".to_string(),
            "GetVideoAnalyticsConfigurations" => "<trt:GetVideoAnalyticsConfigurationsResponse/>".to_string(),
            "GetMetadataConfigurations" => "<trt:GetMetadataConfigurationsResponse/>".to_string(),
            _ => return None,
        })
    }

    fn find(&self, token: Option<String>) -> Option<Profile> {
        let token = token?;
        self.profiles().into_iter().find(|p| p.token == token)
    }

    fn source_config_xml(&self, tag: &str) -> String {
        let p = &self.profiles()[0];
        format!(
            "<{tag} token=\"VideoSourceConfig_1\"><tt:Name>VideoSourceConfig_1</tt:Name><tt:UseCount>{}</tt:UseCount>\
             <tt:SourceToken>VideoSource_1</tt:SourceToken><tt:Bounds x=\"0\" y=\"0\" width=\"{}\" height=\"{}\"/></{tag}>",
            self.profiles().len(),
            p.width,
            p.height
        )
    }

    fn profile_xml(&self, tag: &str, p: &Profile) -> String {
        format!(
            "<{tag} token=\"{}\" fixed=\"true\"><tt:Name>{}</tt:Name>{}{}</{tag}>",
            p.token,
            p.name,
            self.source_config_xml("tt:VideoSourceConfiguration"),
            encoder_xml("tt:VideoEncoderConfiguration", p)
        )
    }
}

fn encoder_token(p: &Profile) -> String {
    format!("VideoEncoder_{}", &p.token[8..])
}

fn encoder_xml(tag: &str, p: &Profile) -> String {
    let h264 = if p.codec == "H264" {
        "<tt:H264><tt:GovLength>30</tt:GovLength><tt:H264Profile>Main</tt:H264Profile></tt:H264>"
    } else {
        ""
    };
    format!(
        "<{tag} token=\"{}\"><tt:Name>{}</tt:Name><tt:UseCount>1</tt:UseCount><tt:Encoding>{}</tt:Encoding>\
         <tt:Resolution><tt:Width>{}</tt:Width><tt:Height>{}</tt:Height></tt:Resolution><tt:Quality>5</tt:Quality>\
         <tt:RateControl><tt:FrameRateLimit>15</tt:FrameRateLimit><tt:EncodingInterval>1</tt:EncodingInterval><tt:BitrateLimit>4096</tt:BitrateLimit></tt:RateControl>\
         {h264}<tt:Multicast><tt:Address><tt:Type>IPv4</tt:Type><tt:IPv4Address>0.0.0.0</tt:IPv4Address></tt:Address>\
         <tt:Port>0</tt:Port><tt:TTL>0</tt:TTL><tt:AutoStart>false</tt:AutoStart></tt:Multicast>\
         <tt:SessionTimeout>PT60S</tt:SessionTimeout></{tag}>",
        encoder_token(p),
        xml(&p.stream),
        p.codec,
        p.width,
        p.height
    )
}

/// Checks a WS-UsernameToken (digest or plain text).
fn authorised(doc: &roxmltree::Document, login: &Login) -> bool {
    use base64::Engine;
    use sha1::Digest;
    let Some(tok) = doc.descendants().find(|n| n.has_tag_name("UsernameToken")) else { return false };
    let text = |tag: &str| tok.children().find(|n| n.has_tag_name(tag)).and_then(|n| n.text()).map(str::trim);
    if text("Username") != Some(login.username.as_str()) {
        return false;
    }
    let Some(pw_node) = tok.children().find(|n| n.has_tag_name("Password")) else { return false };
    let given = pw_node.text().unwrap_or("").trim();
    let digest = pw_node.attribute("Type").is_none_or(|t| t.ends_with("#PasswordDigest"));
    if !digest {
        return eq(given.as_bytes(), login.password.as_bytes());
    }
    let b64 = base64::engine::general_purpose::STANDARD;
    let Some(nonce) = text("Nonce").and_then(|n| b64.decode(n).ok()) else { return false };
    let created = text("Created").unwrap_or("");
    let mut h = sha1::Sha1::new();
    h.update(&nonce);
    h.update(created.as_bytes());
    h.update(login.password.as_bytes());
    eq(b64.encode(h.finalize()).as_bytes(), given.as_bytes())
}

fn eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn fresh_login() -> Login {
    const CHARS: &[u8] = b"abcdefghjkmnpqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let password = (0..16).map(|_| CHARS[rand::random_range(0..CHARS.len())] as char).collect();
    Login { username: USER.into(), password, port: 0 }
}

/// A stable UUID per client, so NVRs keep recognising the device.
pub fn uuid(id: &str) -> String {
    let id: String = id.chars().filter(char::is_ascii_hexdigit).take(8).collect();
    format!("756d6675-6c61-4f6e-8000-0000{id:0>8}")
}

fn mac(id: &str) -> String {
    let id: String = format!("{:0>8}", id.chars().filter(char::is_ascii_hexdigit).take(8).collect::<String>());
    format!("02:75:{}:{}:{}:{}", &id[0..2], &id[2..4], &id[4..6], &id[6..8])
}

fn scopes(d: &Device) -> Vec<String> {
    vec![
        "onvif://www.onvif.org/type/video_encoder".into(),
        "onvif://www.onvif.org/Profile/Streaming".into(),
        HARDWARE_SCOPE.into(),
        format!("onvif://www.onvif.org/name/{}", scope_escape(&d.cfg.name)),
        "onvif://www.onvif.org/location/umfula".into(),
    ]
}

/// Percent-encoding for a scope item (no spaces allowed in a scope list).
fn scope_escape(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// A stream name as one URL path segment.
pub(super) fn url_path(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&apos;")
}

const NS: &str = "xmlns:s=\"http://www.w3.org/2003/05/soap-envelope\" \
    xmlns:tds=\"http://www.onvif.org/ver10/device/wsdl\" \
    xmlns:trt=\"http://www.onvif.org/ver10/media/wsdl\" \
    xmlns:tt=\"http://www.onvif.org/ver10/schema\" \
    xmlns:ter=\"http://www.onvif.org/ver10/error\"";

fn envelope(body: &str) -> String {
    format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<s:Envelope {NS}><s:Body>{body}</s:Body></s:Envelope>")
}

fn fault_reply(code: &str, sub: &str, reason: &str) -> Reply {
    let body = format!(
        "<s:Fault><s:Code><s:Value>s:{code}</s:Value><s:Subcode><s:Value>{sub}</s:Value></s:Subcode></s:Code>\
         <s:Reason><s:Text xml:lang=\"en\">{}</s:Text></s:Reason></s:Fault>",
        xml(reason)
    );
    // ONVIF Core: a SOAP fault goes with HTTP 400 for sender faults, 500 otherwise.
    Reply(if code == "Sender" { 400 } else { 500 }, envelope(&body))
}

/// Seconds since 1970 as (year, month, day, hour, minute, second) in UTC.
fn utc_now() -> (i64, u32, u32, u64, u64, u64) {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let (days, rem) = ((secs / 86_400) as i64, secs % 86_400);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d, rem / 3600, rem % 3600 / 60, rem % 60)
}

// --- WS-Discovery -------------------------------------------------------

struct Probe {
    message_id: String,
    wants_cameras: bool,
}

fn parse_probe(bytes: &[u8]) -> Option<Probe> {
    let text = std::str::from_utf8(bytes).ok()?;
    let doc = roxmltree::Document::parse(text).ok()?;
    let probe = doc.descendants().find(|n| n.has_tag_name("Probe"))?;
    let message_id = doc.descendants().find(|n| n.has_tag_name("MessageID"))?.text()?.trim().to_string();
    let types = probe
        .children()
        .find(|n| n.has_tag_name("Types"))
        .and_then(|n| n.text())
        .unwrap_or("")
        .trim()
        .to_string();
    let wants_cameras = types.is_empty()
        || types
            .split_whitespace()
            .any(|t| t.ends_with(":NetworkVideoTransmitter") || t.ends_with(":Device") || t == "NetworkVideoTransmitter");
    Some(Probe { message_id, wants_cameras })
}

const WSD_NS: &str = "xmlns:s=\"http://www.w3.org/2003/05/soap-envelope\" \
    xmlns:a=\"http://schemas.xmlsoap.org/ws/2004/08/addressing\" \
    xmlns:d=\"http://schemas.xmlsoap.org/ws/2005/04/discovery\" \
    xmlns:dn=\"http://www.onvif.org/ver10/network/wsdl\" \
    xmlns:tds=\"http://www.onvif.org/ver10/device/wsdl\"";

fn message_id() -> String {
    let r: u128 = rand::random();
    let h = format!("{r:032x}");
    format!("urn:uuid:{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

fn wsd(action: &str, relates_to: Option<&str>, to: &str, body: &str) -> String {
    let relates = relates_to.map(|r| format!("<a:RelatesTo>{}</a:RelatesTo>", xml(r))).unwrap_or_default();
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<s:Envelope {WSD_NS}><s:Header>\
         <a:MessageID>{}</a:MessageID>{relates}<a:To>{to}</a:To>\
         <a:Action>http://schemas.xmlsoap.org/ws/2005/04/discovery/{action}</a:Action>\
         </s:Header><s:Body>{body}</s:Body></s:Envelope>",
        message_id()
    )
}

fn match_body(d: &Device, xaddr: &str) -> String {
    format!(
        "<a:EndpointReference><a:Address>urn:uuid:{}</a:Address></a:EndpointReference>\
         <d:Types>dn:NetworkVideoTransmitter tds:Device</d:Types><d:Scopes>{}</d:Scopes>\
         <d:XAddrs>{}</d:XAddrs><d:MetadataVersion>1</d:MetadataVersion>",
        uuid(&d.cfg.id),
        xml(&scopes(d).join(" ")),
        xml(xaddr)
    )
}

fn probe_match(d: &Device, xaddr: &str, relates_to: &str) -> String {
    wsd(
        "ProbeMatches",
        Some(relates_to),
        "http://schemas.xmlsoap.org/ws/2004/08/addressing/role/anonymous",
        &format!("<d:ProbeMatches><d:ProbeMatch>{}</d:ProbeMatch></d:ProbeMatches>", match_body(d, xaddr)),
    )
}

fn hello(d: &Device, xaddr: &str) -> String {
    wsd("Hello", None, "urn:schemas-xmlsoap-org:ws:2005:04:discovery", &format!("<d:Hello>{}</d:Hello>", match_body(d, xaddr)))
}

fn bye(d: &Device) -> String {
    wsd(
        "Bye",
        None,
        "urn:schemas-xmlsoap-org:ws:2005:04:discovery",
        &format!("<d:Bye><a:EndpointReference><a:Address>urn:uuid:{}</a:Address></a:EndpointReference></d:Bye>", uuid(&d.cfg.id)),
    )
}

/// UDP 3702, shared with anything else on the host that listens there, in
/// the WS-Discovery multicast group.
fn wsd_socket() -> std::io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    s.set_reuse_address(true)?;
    #[cfg(unix)]
    s.set_reuse_port(true)?;
    s.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, WSD_PORT)).into())?;
    s.join_multicast_v4(&WSD_ADDR, &Ipv4Addr::UNSPECIFIED)?;
    s.set_nonblocking(true)?;
    UdpSocket::from_std(s.into())
}

fn xaddr(ip: IpAddr, port: u16) -> String {
    let host = match ip {
        IpAddr::V6(v6) => format!("[{v6}]"),
        v4 => v4.to_string(),
    };
    format!("http://{host}:{port}/onvif/device_service")
}

fn local_ip_towards(peer: IpAddr) -> std::io::Result<IpAddr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0")?;
    s.connect(SocketAddr::new(peer, 9))?;
    Ok(s.local_addr()?.ip())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device() -> Device {
        Device {
            cfg: ClientConfig {
                id: "0a1b2c3d".into(),
                name: "Front door".into(),
                stream: "cam".into(),
                output: "onvif".into(),
                address: None,
                sub: Some("cam_sub".into()),
                format: None,
                hksv3: false,
                privacy_topic: None,
                created: 0,
            },
            login: Login { username: "umfula".into(), password: "secret".into(), port: 8600 },
            server: None,
        }
    }

    #[test]
    fn digest_login() {
        use base64::Engine;
        use sha1::Digest;
        let b64 = base64::engine::general_purpose::STANDARD;
        let nonce = b"0123456789abcdef";
        let created = "2026-12-01T19:00:00Z";
        let mut h = sha1::Sha1::new();
        h.update(nonce);
        h.update(created.as_bytes());
        h.update(b"secret");
        let digest = b64.encode(h.finalize());
        let req = |user: &str, pw: &str| {
            format!(
                "<s:Envelope xmlns:s=\"http://www.w3.org/2003/05/soap-envelope\" xmlns:wsse=\"http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-secext-1.0.xsd\" xmlns:wsu=\"x\">\
                 <s:Header><wsse:Security><wsse:UsernameToken><wsse:Username>{user}</wsse:Username>\
                 <wsse:Password Type=\"http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-username-token-profile-1.0#PasswordDigest\">{pw}</wsse:Password>\
                 <wsse:Nonce>{}</wsse:Nonce><wsu:Created>{created}</wsu:Created></wsse:UsernameToken></wsse:Security></s:Header>\
                 <s:Body><GetProfiles xmlns=\"http://www.onvif.org/ver10/media/wsdl\"/></s:Body></s:Envelope>",
                b64.encode(nonce)
            )
        };
        let d = device();
        let ok = req("umfula", &digest);
        assert!(authorised(&roxmltree::Document::parse(&ok).unwrap(), &d.login));
        let bad = req("umfula", "AAAA");
        assert!(!authorised(&roxmltree::Document::parse(&bad).unwrap(), &d.login));
        let other = req("admin", &digest);
        assert!(!authorised(&roxmltree::Document::parse(&other).unwrap(), &d.login));
    }

    #[test]
    fn probe_parsing() {
        let p = r#"<?xml version="1.0"?><e:Envelope xmlns:e="http://www.w3.org/2003/05/soap-envelope" xmlns:w="http://schemas.xmlsoap.org/ws/2004/08/addressing" xmlns:d="http://schemas.xmlsoap.org/ws/2005/04/discovery" xmlns:dn="http://www.onvif.org/ver10/network/wsdl"><e:Header><w:MessageID>uuid:1234</w:MessageID><w:To>urn:schemas-xmlsoap-org:ws:2005:04:discovery</w:To><w:Action>http://schemas.xmlsoap.org/ws/2005/04/discovery/Probe</w:Action></e:Header><e:Body><d:Probe><d:Types>dn:NetworkVideoTransmitter</d:Types></d:Probe></e:Body></e:Envelope>"#;
        let probe = parse_probe(p.as_bytes()).unwrap();
        assert_eq!(probe.message_id, "uuid:1234");
        assert!(probe.wants_cameras);
        let printer = p.replace("dn:NetworkVideoTransmitter", "pr:Printer");
        assert!(!parse_probe(printer.as_bytes()).unwrap().wants_cameras);
        // Our answer is well-formed and carries the skip scope.
        let m = probe_match(&device(), &xaddr("192.0.2.1".parse().unwrap(), 8600), "uuid:1234");
        let doc = roxmltree::Document::parse(&m).unwrap();
        let scopes = doc.descendants().find(|n| n.has_tag_name("Scopes")).unwrap().text().unwrap();
        assert!(scopes.split(' ').any(|s| s == HARDWARE_SCOPE));
        assert!(scopes.contains("name/Front%20door"));
        assert_eq!(uuid("0a1b2c3d"), "756d6675-6c61-4f6e-8000-00000a1b2c3d");
        assert_eq!(mac("0a1b2c3d"), "02:75:0a:1b:2c:3d");
    }

    #[test]
    fn date_is_sane() {
        let (y, m, d, h, mi, s) = utc_now();
        assert!(y >= 2026 && (1..=12).contains(&m) && (1..=31).contains(&d) && h < 24 && mi < 60 && s < 60);
    }
}
