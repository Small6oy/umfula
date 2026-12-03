//! HomeKit Data Stream: the second, TCP connection a controller opens to
//! fetch recordings (HomeKit Secure Video).
//!
//! A controller first writes Setup Data Stream Transport on its accessory
//! connection; both sides derive keys from that connection's secret and the
//! salts they exchange. It then connects to the port we answered with. Every
//! frame is `1, length (3 bytes), sealed payload, tag`; a payload is a header
//! and a message, both OPACK dictionaries.
//!
//! The listening port is opened with the first setup, so a camera that is
//! never asked for recordings has none.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use hkdf::Hkdf;
use sha2::Sha512;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc};
use tracing::{debug, info, warn};

use super::camera::Camera;
use super::opack::{self, Value};
use super::recorder::Recorder;
use super::server::{Ctx, status};
use super::tlv;

/// A set-up stream must be connected within this time.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_PREPARED: usize = 4;
const MAX_CONNECTIONS: usize = 4;
pub const MAX_PAYLOAD: usize = 0xF_FFFF;

// Status in a response header.
const OK: i64 = 0;
const MISSING_PROTOCOL: i64 = 5;
const PROTOCOL_ERROR: i64 = 6;

// Why a recording stream is refused or closed (the `reason`/`status` of dataSend).
pub const REASON_NORMAL: i64 = 0;
pub const REASON_NOT_ALLOWED: i64 = 1;
pub const REASON_BUSY: i64 = 2;
pub const REASON_FAILURE: i64 = 5;
pub const REASON_INVALID_CONFIGURATION: i64 = 9;

struct Prepared {
    session: u64,
    /// Controller to accessory, accessory to controller.
    c2a: [u8; 32],
    a2c: [u8; 32],
    until: Instant,
}

#[derive(Default)]
struct Inner {
    port: Option<u16>,
    listener: Option<tokio::task::JoinHandle<()>>,
    prepared: Vec<Prepared>,
    connections: usize,
}

pub struct DataStreams {
    camera: Weak<Camera>,
    me: Weak<DataStreams>,
    inner: Mutex<Inner>,
    /// Accessory connections that closed: their data streams close too.
    closed_sessions: broadcast::Sender<u64>,
    pub recorder: Arc<Recorder>,
    next_id: AtomicU64,
    label: String,
}

/// One connected data stream, as the recorder sees it.
pub struct Conn {
    pub id: u64,
    tx: mpsc::Sender<Vec<u8>>,
    closed: AtomicBool,
}

impl Conn {
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed) || self.tx.is_closed()
    }

    async fn send(&self, header: Value, message: Option<Value>) -> bool {
        let h = header.encode();
        let m = message.unwrap_or(Value::Dict(Vec::new())).encode();
        if h.len() > 255 || 1 + h.len() + m.len() > MAX_PAYLOAD {
            return false;
        }
        let mut payload = Vec::with_capacity(1 + h.len() + m.len());
        payload.push(h.len() as u8);
        payload.extend(h);
        payload.extend(m);
        // The channel holds one message: a slow link holds the sender back here.
        self.tx.send(payload).await.is_ok()
    }

    pub async fn event(&self, protocol: &str, topic: &str, message: Value) -> bool {
        self.send(Value::dict(vec![("protocol", Value::Str(protocol.into())), ("event", Value::Str(topic.into()))]), Some(message)).await
    }

    async fn response(&self, protocol: &str, topic: &str, id: i64, status: i64, message: Option<Value>) -> bool {
        let header = Value::dict(vec![
            ("protocol", Value::Str(protocol.into())),
            ("response", Value::Str(topic.into())),
            ("id", Value::Int(id)),
            ("status", Value::Int(status)),
        ]);
        self.send(header, message).await
    }
}

fn derive(shared: &[u8; 32], salt: &[u8], info: &str) -> [u8; 32] {
    let mut out = [0u8; 32];
    Hkdf::<Sha512>::new(Some(salt), shared).expand(info.as_bytes(), &mut out).expect("32 bytes fit");
    out
}

fn nonce(counter: u64) -> Nonce {
    let mut n = [0u8; 12];
    n[4..].copy_from_slice(&counter.to_le_bytes());
    Nonce::from(n)
}

fn seal(key: &[u8; 32], counter: u64, payload: &[u8]) -> Vec<u8> {
    let len = payload.len();
    let mut frame = vec![1, (len >> 16) as u8, (len >> 8) as u8, len as u8];
    let sealed = ChaCha20Poly1305::new(Key::from_slice(key)).encrypt(&nonce(counter), Payload { msg: payload, aad: &frame }).expect("sealing");
    frame.extend(sealed);
    frame
}

fn open(key: &[u8; 32], counter: u64, header: &[u8], sealed: &[u8]) -> Option<Vec<u8>> {
    ChaCha20Poly1305::new(Key::from_slice(key)).decrypt(&nonce(counter), Payload { msg: sealed, aad: header }).ok()
}

impl DataStreams {
    pub fn new(camera: Weak<Camera>, label: String, clips: Option<Arc<super::ingest::Clips>>) -> Arc<Self> {
        Arc::new_cyclic(|me: &Weak<DataStreams>| Self {
            recorder: Recorder::new(camera.clone(), label.clone(), clips),
            camera,
            me: me.clone(),
            inner: Mutex::default(),
            closed_sessions: broadcast::channel(8).0,
            next_id: AtomicU64::new(1),
            label,
        })
    }

    /// Answers a write to Setup Data Stream Transport: the port to connect
    /// to and our half of the key salt.
    pub fn setup(&self, request: &[u8], ctx: &Ctx) -> Result<Vec<u8>, i32> {
        let items = tlv::parse(request).ok_or(status::INVALID_VALUE)?;
        let (command, transport) = (tlv::get_u8(&items, 1), tlv::get_u8(&items, 2));
        let controller_salt = tlv::get(&items, 3).filter(|s| s.len() == 32);
        let (Some(0), Some(0), Some(controller_salt)) = (command, transport, controller_salt) else {
            warn!(client = %self.label, "HomeKit data stream: unsupported setup (command {command:?}, transport {transport:?})");
            // Generic error
            return Ok(vec![1, 1, 1]);
        };
        let mut inner = self.inner.lock().unwrap();
        let now = Instant::now();
        inner.prepared.retain(|p| p.until > now);
        if inner.prepared.len() >= MAX_PREPARED {
            warn!(client = %self.label, "HomeKit data stream: too many streams waiting to connect");
            // Busy
            return Ok(vec![1, 1, 2]);
        }
        let port = match inner.port {
            Some(p) => p,
            None => {
                let listener = std::net::TcpListener::bind("[::]:0").or_else(|_| std::net::TcpListener::bind("0.0.0.0:0")).map_err(|_| status::UNABLE)?;
                listener.set_nonblocking(true).map_err(|_| status::UNABLE)?;
                let port = listener.local_addr().map_err(|_| status::UNABLE)?.port();
                let listener = TcpListener::from_std(listener).map_err(|_| status::UNABLE)?;
                let me = self.me.clone();
                inner.listener = Some(tokio::spawn(accept(me, listener)));
                inner.port = Some(port);
                info!(client = %self.label, port, "HomeKit data stream: listening (recordings)");
                port
            }
        };
        let accessory_salt: [u8; 32] = rand::random();
        let mut salt = controller_salt.to_vec();
        salt.extend(accessory_salt);
        inner.prepared.push(Prepared {
            session: ctx.session,
            a2c: derive(ctx.shared, &salt, "HDS-Read-Encryption-Key"),
            c2a: derive(ctx.shared, &salt, "HDS-Write-Encryption-Key"),
            until: now + CONNECT_TIMEOUT,
        });
        let mut params = tlv::Writer::new();
        params.u16(1, port);
        let mut w = tlv::Writer::new();
        w.u8(1, 0).put(2, &params.0).put(3, &accessory_salt);
        Ok(w.done())
    }

    /// The accessory connection `session` closed.
    pub fn session_closed(&self, session: u64) {
        self.inner.lock().unwrap().prepared.retain(|p| p.session != session);
        let _ = self.closed_sessions.send(session);
    }

    pub fn stop_recordings(&self, why: &str) {
        self.recorder.stop(None, Some(REASON_NOT_ALLOWED), why);
    }

    /// The first frame of a new connection says which set-up stream it is:
    /// the one whose key opens it.
    fn claim(&self, header: &[u8], sealed: &[u8]) -> Option<(Prepared, Vec<u8>)> {
        let mut inner = self.inner.lock().unwrap();
        let now = Instant::now();
        inner.prepared.retain(|p| p.until > now);
        let (i, plain) = inner.prepared.iter().enumerate().find_map(|(i, p)| Some((i, open(&p.c2a, 0, header, sealed)?)))?;
        Some((inner.prepared.remove(i), plain))
    }
}

impl Drop for DataStreams {
    fn drop(&mut self) {
        if let Some(t) = self.inner.lock().unwrap().listener.take() {
            t.abort();
        }
    }
}

async fn accept(streams: Weak<DataStreams>, listener: TcpListener) {
    loop {
        let Ok((conn, peer)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        };
        let Some(ds) = streams.upgrade() else { return };
        {
            let mut inner = ds.inner.lock().unwrap();
            if inner.connections >= MAX_CONNECTIONS {
                debug!(client = %ds.label, %peer, "HomeKit data stream: too many connections");
                continue;
            }
            inner.connections += 1;
        }
        let _ = conn.set_nodelay(true);
        // A small send buffer: the recorder is held back as soon as the link is slower than the video.
        let _ = socket2::SockRef::from(&conn).set_send_buffer_size(256 * 1024);
        tokio::spawn(async move {
            let why = serve(&ds, conn).await;
            debug!(client = %ds.label, %peer, "HomeKit data stream closed: {why}");
            ds.inner.lock().unwrap().connections -= 1;
        });
    }
}

async fn read_frame(rd: &mut (impl AsyncReadExt + Unpin)) -> Result<([u8; 4], Vec<u8>), String> {
    let mut header = [0u8; 4];
    rd.read_exact(&mut header).await.map_err(|_| "closed by the controller".to_string())?;
    if header[0] != 1 {
        return Err(format!("unknown frame type {}", header[0]));
    }
    let len = (header[1] as usize) << 16 | (header[2] as usize) << 8 | header[3] as usize;
    let mut sealed = vec![0u8; len + 16];
    rd.read_exact(&mut sealed).await.map_err(|_| "closed in the middle of a frame".to_string())?;
    Ok((header, sealed))
}

async fn serve(ds: &Arc<DataStreams>, conn: TcpStream) -> String {
    let (mut rd, mut wr) = conn.into_split();
    let first = match tokio::time::timeout(HELLO_TIMEOUT, read_frame(&mut rd)).await {
        Ok(Ok(f)) => f,
        Ok(Err(e)) => return e,
        Err(_) => return "nothing was sent in time".into(),
    };
    let Some((keys, first_plain)) = ds.claim(&first.0, &first.1) else {
        return "no set-up stream matches its first frame".into();
    };
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(1);
    let conn = Arc::new(Conn { id: ds.next_id.fetch_add(1, Ordering::Relaxed), tx, closed: AtomicBool::new(false) });
    let writer = {
        let (conn, a2c) = (conn.clone(), keys.a2c);
        tokio::spawn(async move {
            let mut counter = 0u64;
            while let Some(payload) = rx.recv().await {
                let frame = seal(&a2c, counter, &payload);
                counter += 1;
                if !matches!(tokio::time::timeout(WRITE_TIMEOUT, wr.write_all(&frame)).await, Ok(Ok(()))) {
                    break;
                }
            }
            conn.closed.store(true, Ordering::Relaxed);
            let _ = wr.shutdown().await;
        })
    };
    let mut sessions = ds.closed_sessions.subscribe();
    let mut counter = 1u64;
    let mut ready = false;
    let mut pending = Some(first_plain);
    let why = loop {
        let plain = match pending.take() {
            Some(p) => p,
            None => {
                let frame = tokio::select! {
                    f = read_frame(&mut rd) => f,
                    s = sessions.recv() => {
                        if matches!(s, Ok(id) if id == keys.session) {
                            break "its accessory connection closed".to_string();
                        }
                        continue;
                    }
                    _ = tokio::time::sleep(HELLO_TIMEOUT), if !ready => break "no hello in time".to_string(),
                };
                let (header, sealed) = match frame {
                    Ok(f) => f,
                    Err(e) => break e,
                };
                let Some(p) = open(&keys.c2a, counter, &header, &sealed) else { break "a frame did not decrypt".to_string() };
                counter += 1;
                p
            }
        };
        if conn.is_closed() {
            break "writing to the controller failed".to_string();
        }
        let Some((header, message)) = split(&plain) else { break "a message could not be read".to_string() };
        let protocol = header.get("protocol").and_then(Value::as_str).unwrap_or("");
        let id = header.get("id").and_then(Value::as_i64).unwrap_or(0);
        let (request, event) = (header.get("request").and_then(Value::as_str), header.get("event").and_then(Value::as_str));
        if !ready {
            if (protocol, request) != ("control", Some("hello")) {
                break "its first message was not hello".to_string();
            }
            ready = true;
            info!(client = %ds.label, "HomeKit data stream connected");
            conn.response("control", "hello", id, OK, None).await;
            continue;
        }
        match (protocol, request, event) {
            ("dataSend", Some("open"), _) if message.get("type").and_then(Value::as_str) == Some("ipcamera.snapshot") => {
                send_snapshot(ds, &conn, id, &message).await
            }
            ("dataSend", Some("open"), _) => open_recording(ds, &conn, id, &message).await,
            ("dataSend", _, Some(topic @ ("close" | "ack"))) => {
                let reason = message.get("reason").and_then(Value::as_i64).unwrap_or(-1);
                debug!(client = %ds.label, "HomeKit data stream: {topic}, reason {reason}");
                ds.recorder.stop(Some(conn.id), None, if topic == "close" { "the controller closed it" } else { "the controller has it all" });
            }
            (_, Some(topic), _) => {
                debug!(client = %ds.label, "HomeKit data stream: request {protocol}/{topic} is not supported");
                conn.response(protocol, topic, id, MISSING_PROTOCOL, None).await;
            }
            _ => {}
        }
    };
    ds.recorder.stop(Some(conn.id), None, "its data stream closed");
    conn.closed.store(true, Ordering::Relaxed);
    writer.abort();
    why
}

/// Header and message of a payload.
pub(super) fn split(plain: &[u8]) -> Option<(Value, Value)> {
    let hl = *plain.first()? as usize;
    let header = opack::decode(plain.get(1..1 + hl)?)?.0;
    let rest = &plain[1 + hl..];
    let message = if rest.is_empty() { Value::Dict(Vec::new()) } else { opack::decode(rest)?.0 };
    matches!(header, Value::Dict(_)).then_some((header, message))
}

/// `dataSend/open`: the controller asks for a recording, because it saw motion.
async fn open_recording(ds: &Arc<DataStreams>, conn: &Arc<Conn>, id: i64, message: &Value) {
    let target = message.get("target").and_then(Value::as_str).unwrap_or("");
    let kind = message.get("type").and_then(Value::as_str).unwrap_or("");
    let stream_id = message.get("streamId").and_then(Value::as_i64).unwrap_or(-1);
    let refuse = |reason: i64| Some(Value::dict(vec![("status", Value::Int(reason))]));
    let reason = match ds.camera.upgrade() {
        _ if target != "controller" || kind != "ipcamera.recording" => Some(REASON_FAILURE),
        None => Some(REASON_FAILURE),
        Some(cam) => {
            let rec = cam.recording();
            if !rec.active || !cam.homekit_active() {
                Some(REASON_NOT_ALLOWED)
            } else if ds.recorder.busy() {
                Some(REASON_BUSY)
            } else if rec.selected.is_empty() && !cam.client().hksv3 {
                Some(REASON_INVALID_CONFIGURATION)
            } else {
                None
            }
        }
    };
    if let Some(reason) = reason {
        info!(client = %ds.label, "HomeKit recording refused (reason {reason}; target {target}, type {kind})");
        conn.response("dataSend", "open", id, PROTOCOL_ERROR, refuse(reason)).await;
        return;
    }
    conn.response("dataSend", "open", id, OK, Some(Value::dict(vec![("status", Value::Int(OK))]))).await;
    ds.recorder.start(conn.clone(), stream_id);
}

/// `dataSend/open` of type `ipcamera.snapshot` (HKSV3 cameras get their snapshots only this way): the
/// answer, then one data event with the JPEG, ending the stream.
async fn send_snapshot(ds: &Arc<DataStreams>, conn: &Arc<Conn>, id: i64, message: &Value) {
    use super::server::Accessory;
    let stream_id = message.get("streamId").and_then(Value::as_i64).unwrap_or(1);
    let meta = message.get("metadata");
    let dim = |k: &str| meta.and_then(|m| m.get(k)).or_else(|| message.get(k)).and_then(Value::as_i64);
    let (w, h) = (dim("imageWidth").unwrap_or(1280).clamp(160, 3840) as u32, dim("imageHeight").unwrap_or(720).clamp(90, 2160) as u32);
    let Some(cam) = ds.camera.upgrade() else {
        conn.response("dataSend", "open", id, PROTOCOL_ERROR, Some(Value::dict(vec![("status", Value::Int(REASON_FAILURE))]))).await;
        return;
    };
    let jpeg = match cam.snapshot(w, h, -1).await {
        Ok(j) => j,
        Err(e) => {
            debug!(client = %ds.label, "HomeKit snapshot ({w}x{h}) over the data stream failed: {e}");
            conn.response("dataSend", "open", id, PROTOCOL_ERROR, Some(Value::dict(vec![("status", Value::Int(REASON_FAILURE))]))).await;
            return;
        }
    };
    conn.response("dataSend", "open", id, OK, Some(Value::dict(vec![("status", Value::Int(OK))]))).await;
    let meta = Value::dict(vec![
        ("dataSequenceNumber", Value::Int(1)),
        ("dataChunkSequenceNumber", Value::Int(1)),
        ("isLastDataChunk", Value::Bool(true)),
        ("dataTotalSize", Value::Int(jpeg.len() as i64)),
    ]);
    let msg = Value::dict(vec![
        ("streamId", Value::Int(stream_id)),
        ("packets", Value::Array(vec![Value::dict(vec![("data", Value::Data(jpeg)), ("metadata", meta)])])),
        ("endOfStream", Value::Bool(true)),
    ]);
    conn.event("dataSend", "data", msg).await;
    debug!(client = %ds.label, "HomeKit snapshot {w}x{h} sent over the data stream");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_seal_and_open() {
        let key = [3u8; 32];
        let frame = seal(&key, 7, b"\x01\xe0\xe0");
        assert_eq!(&frame[..4], &[1, 0, 0, 3]);
        assert_eq!(frame.len(), 4 + 3 + 16);
        assert_eq!(open(&key, 7, &frame[..4], &frame[4..]).unwrap(), b"\x01\xe0\xe0");
        assert!(open(&key, 8, &frame[..4], &frame[4..]).is_none(), "the counter is part of it");
        assert!(open(&[4u8; 32], 7, &frame[..4], &frame[4..]).is_none());
    }

    #[test]
    fn payloads_split_into_header_and_message() {
        let h = Value::dict(vec![("protocol", Value::Str("control".into())), ("request", Value::Str("hello".into())), ("id", Value::Int(1))]).encode();
        let mut p = vec![h.len() as u8];
        p.extend(&h);
        let (header, message) = split(&p).unwrap();
        assert_eq!(header.get("request").and_then(Value::as_str), Some("hello"));
        assert_eq!(message, Value::Dict(vec![]));
        p.extend(Value::dict(vec![("streamId", Value::Int(4))]).encode());
        assert_eq!(split(&p).unwrap().1.get("streamId").and_then(Value::as_i64), Some(4));
        assert!(split(&[200, 1, 2]).is_none());
    }

    /// Both sides get the same keys from the accessory connection's secret and the two salts.
    #[test]
    fn keys_depend_on_direction_and_salt() {
        let shared = [9u8; 32];
        let a = derive(&shared, &[1; 64], "HDS-Read-Encryption-Key");
        assert_ne!(a, derive(&shared, &[1; 64], "HDS-Write-Encryption-Key"));
        assert_ne!(a, derive(&shared, &[2; 64], "HDS-Read-Encryption-Key"));
        assert_eq!(a, derive(&shared, &[1; 64], "HDS-Read-Encryption-Key"));
    }
}
