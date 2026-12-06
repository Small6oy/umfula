//! Frames from umfula's media socket (`src/media.rs` in umfula): `OPEN <stream>`, then INFO;
//! `PLAY`, then FRAME messages until the connection closes. Talk: `TALK <stream>`, then INFO (or END: no
//! backchannel), then TALK messages from the connector (one Opus packet each). A message is a 16-byte header (type
//! u8, flags u8, 0 u16, length u32 BE, timestamp in microseconds i64 BE) and its payload.

use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::net::UnixStream as Conn;
#[cfg(not(unix))]
use std::net::TcpStream as Conn;
use std::path::PathBuf;

/// Connects to umfula's media socket: a Unix socket path, or on Windows `tcp:127.0.0.1:<port>#<token>`, where
/// the first line sent must be the token.
fn connect(socket: &std::path::Path) -> std::io::Result<Conn> {
    #[cfg(unix)]
    {
        Conn::connect(socket)
    }
    #[cfg(not(unix))]
    {
        let bad = || std::io::Error::other(format!("bad UMFULA_SOCK {}", socket.display()));
        let s = socket.to_str().ok_or_else(bad)?;
        let (addr, token) = s.strip_prefix("tcp:").and_then(|r| r.split_once('#')).ok_or_else(bad)?;
        let mut c = Conn::connect(addr)?;
        c.set_nodelay(true)?;
        c.write_all(format!("{token}\n").as_bytes())?;
        Ok(c)
    }
}

const INFO: u8 = 1;
const FRAME: u8 = 2;
const END: u8 = 3;
const PICTURE: u8 = 4;
const NOPICTURE: u8 = 5;

/// Where this connector's video comes from.
#[derive(Clone, Debug)]
pub struct Media {
    pub socket: PathBuf,
    pub stream: String,
    /// The camera's smaller stream, for small views, and its size.
    pub sub: Option<(String, (u16, u16))>,
    /// The main stream's size, when known.
    pub main_size: Option<(u16, u16)>,
    /// The form asked of umfula (`OPEN <stream> as=<spec>`, e.g. `h264.720p.2000k.abr`): the
    /// size and bitrate the controller allocated. None: the stream as the camera sends it.
    pub spec: Option<String>,
    /// The allocated video bitrate in kbit/s (0: none).
    pub kbps: u32,
}

/// What a controller allocated (VideoStreamAllocate): the largest picture and bitrate it takes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Ask {
    pub width: u16,
    pub height: u16,
    pub kbps: u32,
}

/// The last allocation for live view, and for recording (stream usage), so neither overrides the other.
pub static LIVE_ASK: std::sync::Mutex<Option<Ask>> = std::sync::Mutex::new(None);
pub static REC_ASK: std::sync::Mutex<Option<Ask>> = std::sync::Mutex::new(None);

/// The picture height that fits `ask` at the source's shape (16:9 when not known), even, at least 120.
fn fit_height(ask: Ask, source: Option<(u16, u16)>) -> u32 {
    let (sw, sh) = source.map(|(w, h)| (w as u32, h as u32)).unwrap_or((16, 9));
    let (w, h) = (ask.width.max(1) as u32, ask.height.max(1) as u32);
    (h.min(w * sh / sw.max(1)) & !1).max(120)
}

impl Media {
    /// Live view: what the controller allocated, made by umfula from the smaller stream when that is
    /// big enough, else from the main one; H.264 at the allocated size and bitrate (`abr`). Without an
    /// allocation: the main stream as it is.
    pub fn for_view(&self) -> Media {
        self.shaped(*LIVE_ASK.lock().unwrap(), true)
    }

    /// Recording (push transport): the recording allocation's size and bitrate, from the main stream,
    /// left as it is when it already fits.
    pub fn for_recording(&self) -> Media {
        self.shaped(*REC_ASK.lock().unwrap(), false)
    }

    fn shaped(&self, ask: Option<Ask>, live: bool) -> Media {
        let Some(ask) = ask.filter(|a| a.width > 0 && a.height > 0) else { return self.clone() };
        let fit = fit_height(ask, self.main_size);
        let base = match &self.sub {
            Some((name, (_, sh))) if live && *sh as u32 >= fit => name.clone(),
            _ => self.stream.clone(),
        };
        let mut spec = format!("h264.{fit}p");
        if ask.kbps > 0 {
            spec.push_str(&format!(".{}k", ask.kbps.clamp(64, 100_000)));
        }
        if live {
            spec.push_str(".abr");
        }
        Media { stream: base, sub: None, spec: Some(spec), kbps: ask.kbps, ..self.clone() }
    }

    /// The OPEN line for this media (video, or with `opus` the sound, which takes no form).
    fn open_line(&self, opus: bool) -> String {
        match (&self.spec, opus) {
            (_, true) => format!("OPEN {} opus\n", self.stream),
            (Some(spec), false) => format!("OPEN {} as={spec}\n", self.stream),
            (None, false) => format!("OPEN {}\n", self.stream),
        }
    }
}

#[cfg(test)]
mod shape_tests {
    use super::*;

    fn media() -> Media {
        Media {
            socket: "/x".into(),
            stream: "cam".into(),
            sub: Some(("cam_sub".into(), (640, 360))),
            main_size: Some((2560, 1440)),
            spec: None,
            kbps: 0,
        }
    }

    #[test]
    fn allocations_shape_the_stream() {
        let m = media();
        assert!(m.shaped(None, true).spec.is_none(), "no allocation: as it is");
        // matter.js / Home Assistant: a 1280x720 cap.
        let v = m.shaped(Some(Ask { width: 1280, height: 720, kbps: 2000 }), true);
        assert_eq!((v.stream.as_str(), v.spec.as_deref()), ("cam", Some("h264.720p.2000k.abr")));
        assert_eq!(v.open_line(false), "OPEN cam as=h264.720p.2000k.abr\n");
        assert_eq!(v.open_line(true), "OPEN cam opus\n");
        // Small: from the smaller stream.
        let v = m.shaped(Some(Ask { width: 640, height: 480, kbps: 0 }), true);
        assert_eq!((v.stream.as_str(), v.spec.as_deref()), ("cam_sub", Some("h264.360p.abr")));
        // Recording: main, capped, not adaptive.
        let r = m.shaped(Some(Ask { width: 1920, height: 1080, kbps: 3000 }), false);
        assert_eq!((r.stream.as_str(), r.spec.as_deref()), ("cam", Some("h264.1080p.3000k")));
    }
}

/// One access unit, Annex-B.
pub struct Frame {
    pub ts_us: i64,
    pub key: bool,
    pub data: Vec<u8>,
}

/// A MOTION message: `on`, `off` or `none`, `on` with the moving objects' boxes after a space
/// (`x0,y0,x1,y1;...`, 0-1 of the frame).
fn motion_message(body: &[u8]) -> (Option<bool>, Vec<[f32; 4]>) {
    let text = String::from_utf8_lossy(body);
    let (word, rest) = text.split_once(' ').unwrap_or((&text, ""));
    let state = match word {
        "on" => Some(true),
        "off" => Some(false),
        _ => None,
    };
    let boxes = rest
        .split(';')
        .filter_map(|b| {
            let v: Vec<f32> = b.split(',').filter_map(|n| n.trim().parse().ok()).collect();
            <[f32; 4]>::try_from(v).ok()
        })
        .collect();
    (state, boxes)
}

fn read_msg(s: &mut Conn) -> std::io::Result<(u8, u8, i64, Vec<u8>)> {
    let mut h = [0u8; 16];
    s.read_exact(&mut h)?;
    let len = u32::from_be_bytes(h[4..8].try_into().unwrap()) as usize;
    if len > 32 << 20 {
        return Err(std::io::Error::other("message too long"));
    }
    let ts = i64::from_be_bytes(h[8..16].try_into().unwrap());
    let mut body = vec![0u8; len];
    s.read_exact(&mut body)?;
    Ok((h[0], h[1], ts, body))
}

impl Media {
    /// From `UMFULA_SOCK` and `UMFULA_RINGS` (`main=<stream>,sub=<stream>`), as umfula sets them.
    pub fn from_env() -> Option<Self> {
        let socket = PathBuf::from(std::env::var_os("UMFULA_SOCK")?);
        let rings = std::env::var("UMFULA_RINGS").ok()?;
        let stream = rings.split(',').find_map(|r| r.strip_prefix("main="))?.to_string();
        let sub_name = rings.split(',').find_map(|r| r.strip_prefix("sub=")).map(str::to_string);
        let mut me = Self { socket, stream, sub: None, main_size: None, spec: None, kbps: 0 };
        me.main_size = me.info().ok().as_deref().and_then(size);
        if let Some(name) = sub_name {
            let probe = Media { stream: name.clone(), sub: None, ..me.clone() };
            if let Some(size) = probe.info().ok().as_deref().and_then(size) {
                me.sub = Some((name, size));
            }
        }
        Some(me)
    }

    /// The stream's description (`codec=h264 width=W height=H`, of the asked form); does not start the stream.
    pub fn info(&self) -> std::io::Result<String> {
        let mut s = connect(&self.socket)?;
        s.write_all(self.open_line(false).as_bytes())?;
        match read_msg(&mut s)? {
            (INFO, _, _, body) => Ok(String::from_utf8_lossy(&body).trim().to_string()),
            (_, _, _, body) => Err(std::io::Error::other(String::from_utf8_lossy(&body).to_string())),
        }
    }

    /// Plays the stream's video (or with `opus`, its sound as Opus, 48 kHz mono) into `tx` on a
    /// thread of its own, until `tx` is closed or the stream ends.
    pub fn play(&self, tx: async_channel::Sender<Frame>, opus: bool) {
        let me = self.clone();
        std::thread::spawn(move || {
            if let Err(e) = me.pump(&tx, opus) {
                log::info!("umfula-matter: {} of {} ended: {e}", if opus { "sound" } else { "video" }, me.stream);
            }
        });
    }

    fn pump(&self, tx: &async_channel::Sender<Frame>, opus: bool) -> std::io::Result<()> {
        let mut s = connect(&self.socket)?;
        s.write_all(self.open_line(opus).as_bytes())?;
        let (kind, _, _, body) = read_msg(&mut s)?;
        if kind != INFO {
            return Err(std::io::Error::other(String::from_utf8_lossy(&body).to_string()));
        }
        s.write_all(b"PLAY\n")?;
        loop {
            let (kind, flags, ts_us, data) = read_msg(&mut s)?;
            match kind {
                FRAME => {
                    if tx.send_blocking(Frame { ts_us, key: flags & 1 == 1, data }).is_err() {
                        // The session is over: closing the socket stops the stream in umfula.
                        return Ok(());
                    }
                }
                END => return Err(std::io::Error::other(String::from_utf8_lossy(&data).to_string())),
                _ => {}
            }
        }
    }
}

/// Talk, connector to umfula: one Opus packet for the camera's speaker.
const TALK: u8 = 6;
/// umfula to connector: the stream's motion (`on`, `off`, `none`).
const MOTION: u8 = 7;

/// The controller muted the speaker (`SpeakerMuted`): talk audio is dropped.
pub static SPEAKER_MUTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The controller turned on a soft privacy mode (Camera AV Stream Management): no recordings, no live view.
pub static PRIVATE_RECORDING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
pub static PRIVATE_LIVESTREAM: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

impl Media {
    /// Sends the controller's voice to the camera's speaker through umfula (`TALK <stream>`, then TALK
    /// messages: one Opus packet each, timestamp in microseconds) on a thread of its own, until `rx`
    /// closes or umfula ends it (the camera has no backchannel). Closing the connection ends the
    /// camera's backchannel session.
    pub fn talk(&self, rx: async_channel::Receiver<(i64, Vec<u8>)>) {
        let me = self.clone();
        std::thread::spawn(move || {
            match me.talk_pump(&rx) {
                Ok(n) => log::info!("umfula-matter: talk to {} ended, {n} packets", me.stream),
                Err(e) => log::warn!("umfula-matter: talk to {} failed: {e}", me.stream),
            }
            rx.close();
        });
    }

    fn talk_pump(&self, rx: &async_channel::Receiver<(i64, Vec<u8>)>) -> std::io::Result<u64> {
        let mut s = connect(&self.socket)?;
        s.write_all(format!("TALK {}\n", self.stream).as_bytes())?;
        let (kind, _, _, body) = read_msg(&mut s)?;
        if kind != INFO {
            return Err(std::io::Error::other(String::from_utf8_lossy(&body).to_string()));
        }
        log::info!("umfula-matter: talking to {} ({})", self.stream, String::from_utf8_lossy(&body).trim());
        let mut sent = 0u64;
        while let Ok((ts_us, data)) = rx.recv_blocking() {
            let mut h = [0u8; 16];
            h[0] = TALK;
            h[4..8].copy_from_slice(&(data.len() as u32).to_be_bytes());
            h[8..16].copy_from_slice(&ts_us.to_be_bytes());
            s.write_all(&h)?;
            s.write_all(&data)?;
            sent += 1;
        }
        Ok(sent)
    }
}

impl Media {
    /// Follows the stream's motion (`MOTION <stream>`): `f` gets each state (Some(moving), None = no motion
    /// source) and says whether to go on; `keep` is asked every 2 s even when nothing changes.
    pub fn follow_motion(&self, mut f: impl FnMut(Option<bool>, Vec<[f32; 4]>) -> bool, keep: impl Fn() -> bool) -> std::io::Result<()> {
        let mut s = connect(&self.socket)?;
        s.write_all(format!("MOTION {} boxes\n", self.stream).as_bytes())?;
        s.set_read_timeout(Some(std::time::Duration::from_secs(2)))?;
        loop {
            match read_msg(&mut s) {
                Ok((MOTION, _, _, body)) => {
                    let (state, boxes) = motion_message(&body);
                    if !f(state, boxes) {
                        return Ok(());
                    }
                }
                Ok((END, _, _, body)) => return Err(std::io::Error::other(String::from_utf8_lossy(&body).to_string())),
                Ok(_) => {}
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                    if !keep() {
                        return Ok(());
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// One JPEG of the stream now, `width` wide at most (umfula scales it; 0 = the camera's size).
    pub fn snapshot(&self, width: u16, quality: u8) -> std::io::Result<Vec<u8>> {
        let mut s = connect(&self.socket)?;
        s.set_read_timeout(Some(std::time::Duration::from_secs(10)))?;
        s.write_all(format!("OPEN {}\n", self.stream).as_bytes())?;
        let (kind, _, _, body) = read_msg(&mut s)?;
        if kind != INFO {
            return Err(std::io::Error::other(String::from_utf8_lossy(&body).to_string()));
        }
        s.write_all(format!("SNAP {width} {quality}\n").as_bytes())?;
        loop {
            match read_msg(&mut s)? {
                (PICTURE, _, _, jpeg) => return Ok(jpeg),
                (NOPICTURE, _, _, why) | (END, _, _, why) => return Err(std::io::Error::other(String::from_utf8_lossy(&why).to_string())),
                _ => {}
            }
        }
    }
}

/// `codec=h264 width=2560 height=1440` -> (2560, 1440)
pub fn size(info: &str) -> Option<(u16, u16)> {
    let get = |k: &str| info.split_whitespace().find_map(|p| p.strip_prefix(k)).and_then(|v| v.parse::<u16>().ok());
    Some((get("width=")?, get("height=")?)).filter(|(w, h)| *w > 0 && *h > 0)
}
