//! The HomeKit accessory server for one client: TCP connections from
//! controllers, pairing, the encrypted HTTP dialect HomeKit speaks, reads and
//! writes of characteristics, and event notifications.

use std::collections::HashSet;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;
use tracing::{debug, info};

use super::kv::{Pairing, Store};
use super::pairing::{Identity, PairSetup, PairVerify, Sealer};

/// HomeKit's status codes for a single characteristic.
pub mod status {
    pub const INSUFFICIENT_PRIVILEGES: i32 = -70401;
    pub const BUSY: i32 = -70403;
    pub const READ_ONLY: i32 = -70404;
    pub const WRITE_ONLY: i32 = -70405;
    pub const NO_NOTIFICATIONS: i32 = -70406;
    pub const NOT_FOUND: i32 = -70409;
    pub const INVALID_VALUE: i32 = -70410;
    pub const UNABLE: i32 = -70402;
}

/// One characteristic of the accessory, as `/accessories` lists it.
#[derive(Clone, Debug)]
pub struct Characteristic {
    pub iid: u64,
    /// Short Apple type ("14") or a full UUID.
    pub ty: &'static str,
    pub format: &'static str,
    /// "pr" read, "pw" write, "ev" events, "tw" timed write, "wr" write response, "hd" hidden.
    pub perms: &'static [&'static str],
    /// (min, max, step) for numbers.
    pub range: Option<(i64, i64, i64)>,
}

impl Characteristic {
    pub const fn new(iid: u64, ty: &'static str, format: &'static str, perms: &'static [&'static str]) -> Self {
        Self { iid, ty, format, perms, range: None }
    }

    pub const fn range(mut self, min: i64, max: i64, step: i64) -> Self {
        self.range = Some((min, max, step));
        self
    }

    fn can(&self, perm: &str) -> bool {
        self.perms.contains(&perm)
    }
}

#[derive(Clone, Debug)]
pub struct Service {
    pub iid: u64,
    pub ty: &'static str,
    pub primary: bool,
    pub linked: Vec<u64>,
    pub characteristics: Vec<Characteristic>,
}

/// The connection a read or write comes from.
pub struct Ctx<'a> {
    pub session: u64,
    /// The key material of this connection (the data stream derives its keys from it).
    pub shared: &'a [u8; 32],
    pub peer: SocketAddr,
    pub local: SocketAddr,
}

pub type Picture<'a> = Pin<Box<dyn Future<Output = Result<Vec<u8>, String>> + Send + 'a>>;

/// What the server serves. Values are JSON as HomeKit carries them (TLV8 as
/// base64 text).
pub trait Accessory: Send + Sync + 'static {
    fn services(&self) -> Vec<Service>;
    fn read(&self, iid: u64, ctx: &Ctx) -> Result<Value, i32>;
    /// Ok(Some(value)) when the write has a response value.
    fn write(&self, iid: u64, value: &Value, ctx: &Ctx) -> Result<Option<Value>, i32>;
    /// The connection is gone: what it had started (a live view) ends.
    fn session_closed(&self, session: u64);
    /// A still picture for `/resource`; `reason` is 0 periodic, 1 event, -1 not given.
    fn snapshot(&self, width: u32, height: u32, reason: i32) -> Picture<'_>;
    fn identify(&self) {}
    /// The last controller was removed.
    fn unpaired(&self) {}
}

/// A characteristic changed: tell the subscribed connections, except the one
/// that made the change.
#[derive(Clone, Copy, Debug)]
pub struct Event {
    pub iid: u64,
    pub except: Option<u64>,
}

pub struct Server {
    pub store: Store,
    pub identity: Identity,
    pub accessory: Arc<dyn Accessory>,
    pub events: broadcast::Sender<Event>,
    /// Controllers whose pairing was removed: their connections close.
    removed: broadcast::Sender<Vec<u8>>,
    /// Called when the accessory becomes paired or unpaired (the mDNS record changes).
    pub pairing_changed: Box<dyn Fn() + Send + Sync>,
    next_session: AtomicU64,
    services: Vec<Service>,
}

const AID: u64 = 1;

impl Server {
    pub fn new(
        store: Store,
        identity: Identity,
        accessory: Arc<dyn Accessory>,
        events: broadcast::Sender<Event>,
        pairing_changed: Box<dyn Fn() + Send + Sync>,
    ) -> Arc<Self> {
        let services = accessory.services();
        Arc::new(Self { store, identity, accessory, events, removed: broadcast::channel(8).0, pairing_changed, next_session: AtomicU64::new(1), services })
    }

    /// Accepts controllers until the task is dropped.
    pub async fn serve(self: Arc<Self>, listener: TcpListener) {
        loop {
            let Ok((conn, peer)) = listener.accept().await else {
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            };
            let _ = conn.set_nodelay(true);
            let this = self.clone();
            tokio::spawn(async move {
                let session = this.next_session.fetch_add(1, Ordering::Relaxed);
                debug!(%peer, session, "HomeKit connection opened");
                let mut c = Connection::new(this.clone(), conn, peer, session);
                let why = c.run().await;
                debug!(%peer, session, "HomeKit connection closed: {why}");
                this.accessory.session_closed(session);
            });
        }
    }

    fn find(&self, iid: u64) -> Option<&Characteristic> {
        self.services.iter().flat_map(|s| &s.characteristics).find(|c| c.iid == iid)
    }

    /// The whole attribute database, with current values.
    fn accessories(&self, ctx: &Ctx) -> Value {
        let services: Vec<Value> = self
            .services
            .iter()
            .map(|s| {
                let chars: Vec<Value> = s
                    .characteristics
                    .iter()
                    .map(|c| {
                        let mut v = json!({ "iid": c.iid, "type": c.ty, "format": c.format, "perms": c.perms });
                        if c.can("pr") {
                            v["value"] = self.accessory.read(c.iid, ctx).unwrap_or(Value::Null);
                        }
                        if let Some((min, max, step)) = c.range {
                            v["minValue"] = json!(min);
                            v["maxValue"] = json!(max);
                            v["minStep"] = json!(step);
                        }
                        v
                    })
                    .collect();
                let mut v = json!({ "iid": s.iid, "type": s.ty, "characteristics": chars });
                if s.primary {
                    v["primary"] = json!(true);
                }
                if !s.linked.is_empty() {
                    v["linked"] = json!(s.linked);
                }
                v
            })
            .collect();
        json!({ "accessories": [{ "aid": AID, "services": services }] })
    }
}

struct Verified {
    out: Sealer,
    inp: Sealer,
    shared: [u8; 32],
    controller: Pairing,
}

struct Connection {
    server: Arc<Server>,
    conn: TcpStream,
    peer: SocketAddr,
    local: SocketAddr,
    session: u64,
    setup: PairSetup,
    verify: PairVerify,
    verified: Option<Verified>,
    subscribed: HashSet<u64>,
    /// A timed write was prepared: (pid, until).
    prepared: Option<(u64, Instant)>,
    /// Bytes from the socket not yet opened, and opened bytes not yet parsed.
    raw: Vec<u8>,
    plain: Vec<u8>,
}

pub(super) struct Request {
    method: String,
    path: String,
    query: String,
    body: Vec<u8>,
}

struct Response {
    status: &'static str,
    content_type: &'static str,
    body: Vec<u8>,
}

const TLV: &str = "application/pairing+tlv8";
const JSON: &str = "application/hap+json";

impl Response {
    fn json(status: &'static str, v: &Value) -> Self {
        Self { status, content_type: JSON, body: v.to_string().into_bytes() }
    }

    fn empty(status: &'static str) -> Self {
        Self { status, content_type: "", body: Vec::new() }
    }

    fn status_only(status: &'static str, code: i32) -> Self {
        Self::json(status, &json!({ "status": code }))
    }

    fn bytes(&self, protocol: &str) -> Vec<u8> {
        let mut head = format!("{protocol} {}\r\n", self.status);
        if !self.content_type.is_empty() {
            head.push_str(&format!("Content-Type: {}\r\n", self.content_type));
        }
        if !self.body.is_empty() || !self.content_type.is_empty() {
            head.push_str(&format!("Content-Length: {}\r\n", self.body.len()));
        }
        head.push_str("\r\n");
        let mut out = head.into_bytes();
        out.extend(&self.body);
        out
    }
}

/// One whole request off the front of `buf`, when it is all there.
pub(super) fn take_request(buf: &mut Vec<u8>) -> Result<Option<Request>, &'static str> {
    let mut headers = [httparse::EMPTY_HEADER; 32];
    let mut req = httparse::Request::new(&mut headers);
    let head = match req.parse(buf) {
        Ok(httparse::Status::Complete(n)) => n,
        Ok(httparse::Status::Partial) => return if buf.len() > 64 * 1024 { Err("request head too long") } else { Ok(None) },
        Err(_) => return Err("not HTTP"),
    };
    let len: usize = req
        .headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case("content-length"))
        .and_then(|h| std::str::from_utf8(h.value).ok())
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0);
    if len > 256 * 1024 {
        return Err("request body too long");
    }
    if buf.len() < head + len {
        return Ok(None);
    }
    let target = req.path.unwrap_or("/");
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let out = Request { method: req.method.unwrap_or("").to_string(), path: path.to_string(), query: query.to_string(), body: buf[head..head + len].to_vec() };
    buf.drain(..head + len);
    Ok(Some(out))
}

impl Connection {
    fn new(server: Arc<Server>, conn: TcpStream, peer: SocketAddr, session: u64) -> Self {
        let local = conn.local_addr().unwrap_or(peer);
        Self {
            server,
            conn,
            peer,
            local,
            session,
            setup: PairSetup::default(),
            verify: PairVerify::default(),
            verified: None,
            subscribed: HashSet::new(),
            prepared: None,
            raw: Vec::new(),
            plain: Vec::new(),
        }
    }

    async fn send(&mut self, bytes: Vec<u8>) -> std::io::Result<()> {
        let wire = match self.verified.as_mut() {
            Some(v) => v.out.seal(&bytes),
            None => bytes,
        };
        self.conn.write_all(&wire).await
    }

    async fn run(&mut self) -> String {
        let mut events = self.server.events.subscribe();
        let mut removed = self.server.removed.subscribe();
        let mut chunk = vec![0u8; 4096];
        loop {
            tokio::select! {
                n = self.conn.read(&mut chunk) => {
                    let n = match n {
                        Ok(0) => return "closed by the controller".into(),
                        Ok(n) => n,
                        Err(e) => return format!("read: {e}"),
                    };
                    match self.verified.as_mut() {
                        Some(v) => {
                            self.raw.extend(&chunk[..n]);
                            if v.inp.open(&mut self.raw, &mut self.plain).is_err() {
                                return "a frame did not decrypt".into();
                            }
                        }
                        None => self.plain.extend(&chunk[..n]),
                    }
                    loop {
                        let req = match take_request(&mut self.plain) {
                            Ok(Some(r)) => r,
                            Ok(None) => break,
                            Err(e) => return e.into(),
                        };
                        // The answer to the last pair-verify message still goes out in the clear.
                        let what = tracing::enabled!(tracing::Level::DEBUG).then(|| describe(&req));
                        let (resp, now_verified) = self.handle(req).await;
                        if let Some(what) = what {
                            debug!(peer = %self.peer, port = self.local.port(), session = self.session, "HomeKit request: {what}: {}{}", resp.status, refusals(&resp));
                        }
                        if let Err(e) = self.send(resp.bytes("HTTP/1.1")).await {
                            return format!("write: {e}");
                        }
                        if let Some(v) = now_verified {
                            // Anything the controller sent after its last pair-verify message is already encrypted.
                            self.raw = std::mem::take(&mut self.plain);
                            self.verified = Some(v);
                            let v = self.verified.as_mut().unwrap();
                            if v.inp.open(&mut self.raw, &mut self.plain).is_err() {
                                return "a frame did not decrypt".into();
                            }
                        }
                    }
                }
                ev = events.recv() => {
                    let mut iids: Vec<u64> = Vec::new();
                    let mut take = |e: Result<Event, broadcast::error::RecvError>| if let Ok(e) = e
                        && e.except != Some(self.session) && self.subscribed.contains(&e.iid) && !iids.contains(&e.iid) {
                        iids.push(e.iid);
                    };
                    take(ev);
                    // Changes that came together go out in one message.
                    while let Ok(e) = events.try_recv() {
                        take(Ok(e));
                    }
                    if iids.is_empty() || self.verified.is_none() {
                        continue;
                    }
                    let list: Vec<Value> = {
                        let ctx = self.ctx();
                        iids.iter().filter_map(|iid| Some(json!({ "aid": AID, "iid": iid, "value": self.server.accessory.read(*iid, &ctx).ok()? }))).collect()
                    };
                    let msg = Response::json("200 OK", &json!({ "characteristics": list })).bytes("EVENT/1.0");
                    if let Err(e) = self.send(msg).await {
                        return format!("write: {e}");
                    }
                }
                gone = removed.recv() => {
                    if let (Ok(id), Some(v)) = (gone, &self.verified) && id == v.controller.id {
                        return "its pairing was removed".into();
                    }
                }
            }
        }
    }

    fn ctx(&self) -> Ctx<'_> {
        static NONE: [u8; 32] = [0; 32];
        let v = self.verified.as_ref();
        Ctx { session: self.session, shared: v.map(|v| &v.shared).unwrap_or(&NONE), peer: self.peer, local: self.local }
    }

    async fn handle(&mut self, req: Request) -> (Response, Option<Verified>) {
        let server = self.server.clone();
        let tlv = |body: Vec<u8>| Response { status: "200 OK", content_type: TLV, body };
        match (req.method.as_str(), req.path.as_str()) {
            ("POST", "/pair-setup") if self.verified.is_none() => {
                // The SRP arithmetic takes a moment: keep it off the async threads.
                let mut setup = std::mem::take(&mut self.setup);
                let (store, identity) = (server.store.clone(), server.identity.clone());
                let joined = tokio::task::spawn_blocking(move || {
                    let r = setup.handle(&req.body, &store, &identity);
                    (setup, r)
                })
                .await;
                let Ok((setup, (body, paired))) = joined else { return (Response::empty("500 Internal Server Error"), None) };
                self.setup = setup;
                if paired {
                    info!(peer = %self.peer, "HomeKit: paired with a controller");
                    (server.pairing_changed)();
                }
                (tlv(body), None)
            }
            ("POST", "/pair-verify") if self.verified.is_none() => {
                let (body, verified) = self.verify.handle(&req.body, &server.store, &server.identity);
                let verified = verified.map(|v| {
                    debug!(peer = %self.peer, session = self.session, controller = %String::from_utf8_lossy(&v.controller.id), "HomeKit controller verified");
                    let (out, inp) = Sealer::pair(&v.shared);
                    Verified { out, inp, shared: v.shared, controller: v.controller }
                });
                (tlv(body), verified)
            }
            ("POST", "/identify") if !server.store.is_paired() => {
                server.accessory.identify();
                (Response::empty("204 No Content"), None)
            }
            ("POST", "/identify") => (Response::status_only("400 Bad Request", status::INSUFFICIENT_PRIVILEGES), None),
            _ if self.verified.is_none() => (Response::status_only("470 Connection Authorization Required", status::INSUFFICIENT_PRIVILEGES), None),
            ("GET", "/accessories") => (Response::json("200 OK", &server.accessories(&self.ctx())), None),
            ("GET", "/characteristics") => (self.get_characteristics(&req.query), None),
            ("PUT", "/characteristics") => (self.put_characteristics(&req.body), None),
            ("PUT", "/prepare") => {
                let v: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
                match (v["ttl"].as_u64(), v["pid"].as_u64()) {
                    (Some(ttl), Some(pid)) => {
                        self.prepared = Some((pid, Instant::now() + Duration::from_millis(ttl)));
                        (Response::status_only("200 OK", 0), None)
                    }
                    _ => (Response::status_only("400 Bad Request", status::INVALID_VALUE), None),
                }
            }
            ("POST", "/pairings") => {
                let by = self.verified.as_ref().unwrap().controller.clone();
                let (body, change) = super::pairing::pairings(&req.body, &server.store, &by);
                for id in change.removed {
                    let _ = server.removed.send(id);
                }
                if change.unpaired {
                    info!("HomeKit: the last controller was removed, the camera can be paired again");
                    server.accessory.unpaired();
                    (server.pairing_changed)();
                }
                (tlv(body), None)
            }
            ("POST", "/resource") => {
                let v: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
                if v["resource-type"] != "image" {
                    return (Response::status_only("400 Bad Request", status::INVALID_VALUE), None);
                }
                let (w, h) = (v["image-width"].as_u64().unwrap_or(0) as u32, v["image-height"].as_u64().unwrap_or(0) as u32);
                let reason = v["reason"].as_i64().map(|r| r as i32).unwrap_or(-1);
                match server.accessory.snapshot(w, h, reason).await {
                    Ok(jpeg) => (Response { status: "200 OK", content_type: "image/jpeg", body: jpeg }, None),
                    Err(e) => {
                        debug!(peer = %self.peer, "HomeKit snapshot: {e}");
                        (Response::status_only("503 Service Unavailable", status::UNABLE), None)
                    }
                }
            }
            _ => (Response::empty("404 Not Found"), None),
        }
    }

    fn get_characteristics(&mut self, query: &str) -> Response {
        let mut ids: Vec<(u64, u64)> = Vec::new();
        let (mut meta, mut perms, mut ty, mut ev) = (false, false, false, false);
        for kv in query.split('&') {
            let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
            let on = v == "1" || v == "true";
            match k {
                "id" => {
                    for pair in v.split(',') {
                        let Some((a, i)) = pair.split_once('.') else { return Response::status_only("400 Bad Request", status::INVALID_VALUE) };
                        let (Ok(a), Ok(i)) = (a.parse(), i.parse()) else { return Response::status_only("400 Bad Request", status::INVALID_VALUE) };
                        ids.push((a, i));
                    }
                }
                "meta" => meta = on,
                "perms" => perms = on,
                "type" => ty = on,
                "ev" => ev = on,
                _ => {}
            }
        }
        if ids.is_empty() {
            return Response::status_only("400 Bad Request", status::INVALID_VALUE);
        }
        let ctx = self.ctx();
        let mut failed = false;
        let mut list: Vec<Value> = Vec::new();
        for (aid, iid) in ids {
            let mut v = json!({ "aid": aid, "iid": iid });
            let result = match self.server.find(iid).filter(|_| aid == AID) {
                None => Err(status::NOT_FOUND),
                Some(c) if !c.can("pr") => Err(status::WRITE_ONLY),
                Some(c) => self.server.accessory.read(iid, &ctx).map(|value| (c, value)),
            };
            match result {
                Ok((c, value)) => {
                    v["value"] = value;
                    if meta {
                        v["format"] = json!(c.format);
                        if let Some((min, max, step)) = c.range {
                            v["minValue"] = json!(min);
                            v["maxValue"] = json!(max);
                            v["minStep"] = json!(step);
                        }
                    }
                    if perms {
                        v["perms"] = json!(c.perms);
                    }
                    if ty {
                        v["type"] = json!(c.ty);
                    }
                    if ev {
                        v["ev"] = json!(self.subscribed.contains(&iid));
                    }
                }
                Err(code) => {
                    failed = true;
                    v["status"] = json!(code);
                }
            }
            list.push(v);
        }
        if failed {
            for v in &mut list {
                if v.get("status").is_none() {
                    v["status"] = json!(0);
                }
            }
            return Response::json("207 Multi-Status", &json!({ "characteristics": list }));
        }
        Response::json("200 OK", &json!({ "characteristics": list }))
    }

    fn put_characteristics(&mut self, body: &[u8]) -> Response {
        let Ok(req) = serde_json::from_slice::<Value>(body) else { return Response::status_only("400 Bad Request", status::INVALID_VALUE) };
        let Some(items) = req["characteristics"].as_array() else { return Response::status_only("400 Bad Request", status::INVALID_VALUE) };
        // A timed write is good once, and only in time.
        let timed_ok = match (req["pid"].as_u64(), self.prepared.take()) {
            (Some(pid), Some((prepared, until))) => pid == prepared && Instant::now() <= until,
            _ => false,
        };
        let mut failed = false;
        let mut with_value = false;
        let mut list: Vec<Value> = Vec::new();
        for item in items {
            let (aid, iid) = (item["aid"].as_u64().unwrap_or(0), item["iid"].as_u64().unwrap_or(0));
            let mut out = json!({ "aid": aid, "iid": iid });
            let mut code = 0;
            match self.server.find(iid).filter(|_| aid == AID).cloned() {
                None => code = status::NOT_FOUND,
                Some(c) => {
                    if let Some(on) = item.get("ev").and_then(|e| e.as_bool().or_else(|| e.as_u64().map(|n| n != 0))) {
                        if !c.can("ev") {
                            code = status::NO_NOTIFICATIONS;
                        } else if on {
                            self.subscribed.insert(iid);
                        } else {
                            self.subscribed.remove(&iid);
                        }
                    }
                    if code == 0 && let Some(value) = item.get("value") {
                        if !c.can("pw") {
                            code = status::READ_ONLY;
                        } else if c.can("tw") && !timed_ok {
                            code = status::INVALID_VALUE;
                        } else {
                            match normalise(&c, value) {
                                None => code = status::INVALID_VALUE,
                                Some(value) => match self.server.accessory.write(iid, &value, &self.ctx()) {
                                    Ok(Some(response)) if item["r"].as_bool().unwrap_or(false) || c.can("wr") => {
                                        out["value"] = response;
                                        with_value = true;
                                    }
                                    Ok(_) => {}
                                    Err(e) => code = e,
                                },
                            }
                        }
                    }
                }
            }
            failed |= code != 0;
            out["status"] = json!(code);
            list.push(out);
        }
        if failed || with_value {
            return Response::json("207 Multi-Status", &json!({ "characteristics": list }));
        }
        Response::empty("204 No Content")
    }
}

/// A request for the log: which characteristics it reads, writes or subscribes to, never the values.
fn describe(req: &Request) -> String {
    let mut s = format!("{} {}", req.method, req.path);
    if !req.query.is_empty() {
        s.push_str(&format!("?{}", req.query));
    }
    if (req.method.as_str(), req.path.as_str()) == ("PUT", "/characteristics") {
        let v: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
        for c in v["characteristics"].as_array().into_iter().flatten() {
            let kind = if c.get("value").is_some() { "write" } else { "events" };
            s.push_str(&format!(" {kind} {}", c["iid"]));
        }
    }
    s
}

/// The characteristics an answer refuses, with their status codes.
fn refusals(resp: &Response) -> String {
    if resp.content_type != JSON {
        return String::new();
    }
    let v: Value = serde_json::from_slice(&resp.body).unwrap_or(Value::Null);
    let list = v["characteristics"].as_array().into_iter().flatten();
    list.filter(|c| c["status"].as_i64().is_some_and(|s| s != 0)).map(|c| format!(", {} refused ({})", c["iid"], c["status"])).collect()
}

/// Checks a written value against the characteristic's format and range.
/// Controllers send booleans as true/false or 1/0; handlers get them as given
/// for numbers and as a JSON bool for booleans.
fn normalise(c: &Characteristic, v: &Value) -> Option<Value> {
    match c.format {
        "bool" => match v {
            Value::Bool(b) => Some(json!(*b)),
            Value::Number(n) => match n.as_i64() {
                Some(0) => Some(json!(false)),
                Some(1) => Some(json!(true)),
                _ => None,
            },
            _ => None,
        },
        "uint8" | "uint16" | "uint32" | "int" => {
            let n = match v {
                Value::Bool(b) => *b as i64,
                Value::Number(n) => n.as_i64().or_else(|| n.as_f64().filter(|f| f.fract() == 0.0).map(|f| f as i64))?,
                _ => return None,
            };
            let (min, max) = match (c.range, c.format) {
                (Some((min, max, _)), _) => (min, max),
                (None, "uint8") => (0, 255),
                (None, "uint16") => (0, 65535),
                (None, "uint32") => (0, u32::MAX as i64),
                _ => (i32::MIN as i64, i32::MAX as i64),
            };
            (min..=max).contains(&n).then(|| json!(n))
        }
        "string" | "tlv8" | "data" => v.is_string().then(|| v.clone()),
        _ => Some(v.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_are_logged_without_their_values() {
        let body = br#"{"characteristics":[{"aid":1,"iid":54,"value":"c2VjcmV0"},{"aid":1,"iid":50,"ev":true}]}"#;
        let req = Request { method: "PUT".into(), path: "/characteristics".into(), query: String::new(), body: body.to_vec() };
        assert_eq!(describe(&req), "PUT /characteristics write 54 events 50");
        let resp = Response::json("207 Multi-Status", &json!({ "characteristics": [{ "iid": 54, "status": -70410 }, { "iid": 50, "status": 0 }] }));
        assert_eq!(refusals(&resp), ", 54 refused (-70410)");
    }

    #[test]
    fn requests_are_taken_whole() {
        let mut buf = b"PUT /characteristics HTTP/1.1\r\nContent-Length: 4\r\n\r\nab".to_vec();
        assert!(take_request(&mut buf).unwrap().is_none());
        buf.extend(b"cdGET /characteristics?id=1.2,1.3&ev=1 HTTP/1.1\r\n\r\n");
        let r = take_request(&mut buf).unwrap().unwrap();
        assert_eq!((r.method.as_str(), r.path.as_str(), r.body.as_slice()), ("PUT", "/characteristics", &b"abcd"[..]));
        let r = take_request(&mut buf).unwrap().unwrap();
        assert_eq!((r.path.as_str(), r.query.as_str()), ("/characteristics", "id=1.2,1.3&ev=1"));
        assert!(buf.is_empty());
        assert!(take_request(&mut b"\x16\x03\x01 nonsense\r\n\r\n".to_vec()).is_err());
    }

    #[test]
    fn written_values_are_checked() {
        let b = Characteristic::new(2, "14", "bool", &["pw"]);
        assert_eq!(normalise(&b, &json!(1)), Some(json!(true)));
        assert_eq!(normalise(&b, &json!(false)), Some(json!(false)));
        assert_eq!(normalise(&b, &json!(2)), None);
        let n = Characteristic::new(55, "B0", "uint8", &["pr", "pw"]).range(0, 1, 1);
        assert_eq!(normalise(&n, &json!(1)), Some(json!(1)));
        assert_eq!(normalise(&n, &json!(true)), Some(json!(1)));
        assert_eq!(normalise(&n, &json!(2)), None);
        assert_eq!(normalise(&n, &json!("1")), None);
        let t = Characteristic::new(54, "118", "tlv8", &["pr", "pw"]);
        assert_eq!(normalise(&t, &json!("AQEA")), Some(json!("AQEA")));
        assert_eq!(normalise(&t, &json!(5)), None);
    }

    #[test]
    fn responses_have_their_length() {
        let r = Response::empty("204 No Content").bytes("HTTP/1.1");
        assert_eq!(r, b"HTTP/1.1 204 No Content\r\n\r\n");
        let r = Response::json("200 OK", &json!({ "status": 0 })).bytes("EVENT/1.0");
        assert!(r.starts_with(b"EVENT/1.0 200 OK\r\nContent-Type: application/hap+json\r\nContent-Length: 12\r\n\r\n"));
    }
}
