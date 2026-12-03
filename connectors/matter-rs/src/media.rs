//! Frames from umfula's media socket (`src/media.rs` in umfula): `OPEN <stream>`, then INFO;
//! `PLAY`, then FRAME messages until the connection closes. Talk: `TALK <stream>`, then INFO (or END: no
//! backchannel), then TALK messages from the connector (one Opus packet each). A message is a 16-byte header (type
//! u8, flags u8, 0 u16, length u32 BE, timestamp in microseconds i64 BE) and its payload.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;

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
}

/// The largest size the controller allocated last (live view asks just before it starts).
pub static WANTED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

impl Media {
    /// The stream to send: the camera's smaller stream only when the controller allocated no more than its
    /// size, else the main stream. Controllers allocate a cap (matter.js asks for 1280x720) and show what
    /// comes; Home Assistant had the main stream before 0.18.0 and keeps it.
    pub fn for_view(&self) -> Media {
        let wanted = WANTED.load(std::sync::atomic::Ordering::Relaxed);
        let (w, h) = ((wanted >> 16) as u16, wanted as u16);
        match &self.sub {
            Some((name, (sw, sh))) if wanted != 0 && w <= *sw && h <= *sh => {
                Media { stream: name.clone(), sub: None, ..self.clone() }
            }
            _ => self.clone(),
        }
    }
}

/// One access unit, Annex-B.
pub struct Frame {
    pub ts_us: i64,
    pub key: bool,
    pub data: Vec<u8>,
}

fn read_msg(s: &mut UnixStream) -> std::io::Result<(u8, u8, i64, Vec<u8>)> {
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
        let mut me = Self { socket, stream, sub: None };
        if let Some(name) = sub_name {
            let probe = Media { stream: name.clone(), sub: None, ..me.clone() };
            if let Some(size) = probe.info().ok().as_deref().and_then(size) {
                me.sub = Some((name, size));
            }
        }
        Some(me)
    }

    /// The stream's description (`codec=h264 width=W height=H`); does not start the stream.
    pub fn info(&self) -> std::io::Result<String> {
        let mut s = UnixStream::connect(&self.socket)?;
        s.write_all(format!("OPEN {}\n", self.stream).as_bytes())?;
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
        let mut s = UnixStream::connect(&self.socket)?;
        s.write_all(format!("OPEN {}{}\n", self.stream, if opus { " opus" } else { "" }).as_bytes())?;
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
        let mut s = UnixStream::connect(&self.socket)?;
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
    pub fn follow_motion(&self, mut f: impl FnMut(Option<bool>) -> bool, keep: impl Fn() -> bool) -> std::io::Result<()> {
        let mut s = UnixStream::connect(&self.socket)?;
        s.write_all(format!("MOTION {}\n", self.stream).as_bytes())?;
        s.set_read_timeout(Some(std::time::Duration::from_secs(2)))?;
        loop {
            match read_msg(&mut s) {
                Ok((MOTION, _, _, body)) => {
                    let state = match body.as_slice() {
                        b"on" => Some(true),
                        b"off" => Some(false),
                        _ => None,
                    };
                    if !f(state) {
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
        let mut s = UnixStream::connect(&self.socket)?;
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
