//! The client and report for bench.sh (umfula against go2rtc). Standard library plus serde_json only.
//!
//! ```sh
//! cargo build --release --example bench           # target/release/examples/bench, used by bench.sh
//! bench client rtsp://127.0.0.1:8597/front-door 40
//! bench report <name> <clients> <u0> <u1> <g0> <g1> <t0> <t1> <umem> <gmem> <uanon> <ganon>
//! ```
//!
//! `client` is a minimal RTSP/TCP client: it plays all tracks for N seconds and prints one JSON line with packets,
//! bytes, frames and lost packets per media kind, and the time to the first video packet.
//! `report` sums the clients' JSON files in out/ for one scenario and adds the containers' CPU and memory.

use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::process::exit;
use std::time::{Duration, Instant};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("client") if args.len() == 3 => {
            let secs: f64 = args[2].parse().unwrap_or_else(|_| fail("seconds must be a number"));
            client(&args[1], secs)
        }
        Some("report") if args.len() == 13 => report(&args[1..]),
        _ => {
            eprintln!(
                "usage: bench client <rtsp url> <seconds>\n       \
                 bench report <name> <clients> <u0> <u1> <g0> <g1> <t0> <t1> <umem> <gmem> <uanon> <ganon>"
            );
            exit(2)
        }
    }
}

fn fail(msg: &str) -> ! {
    // The report reads a client's output file; a message instead of JSON shows up there as the error.
    println!("{msg}");
    exit(1)
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// A header's value, case-insensitive.
fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.split("\r\n").skip(1).find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.trim().eq_ignore_ascii_case(name).then(|| v.trim())
    })
}

struct Rtsp {
    s: TcpStream,
    buf: Vec<u8>,
    cseq: u32,
}

impl Rtsp {
    fn read_more(&mut self) -> usize {
        let mut d = vec![0u8; 262144];
        match self.s.read(&mut d) {
            Ok(n) => {
                self.buf.extend_from_slice(&d[..n]);
                n
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => 0,
            Err(e) => fail(&format!("read: {e}")),
        }
    }

    /// Length of the interleaved packet at the start of the buffer, if it is all there.
    fn whole_packet(&self) -> Option<usize> {
        if self.buf.len() < 4 || self.buf[0] != b'$' {
            return None;
        }
        let n = u16::from_be_bytes([self.buf[2], self.buf[3]]) as usize;
        (self.buf.len() >= 4 + n).then_some(n)
    }

    fn req(&mut self, method: &str, url: &str, extra: &str) -> (String, String) {
        self.cseq += 1;
        let msg = format!("{method} {url} RTSP/1.0\r\nCSeq: {}\r\nUser-Agent: bench\r\n{extra}\r\n", self.cseq);
        self.s.write_all(msg.as_bytes()).unwrap_or_else(|e| fail(&format!("write: {e}")));
        let end = loop {
            while let Some(n) = self.whole_packet() {
                self.buf.drain(..4 + n); // media that arrived before the reply
            }
            if self.buf.first() != Some(&b'$')
                && let Some(p) = find(&self.buf, b"\r\n\r\n") {
                    break p;
                }
            if self.read_more() == 0 {
                fail("closed");
            }
        };
        let head = String::from_utf8_lossy(&self.buf[..end]).into_owned();
        self.buf.drain(..end + 4);
        let len: usize = header(&head, "content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
        while self.buf.len() < len {
            if self.read_more() == 0 {
                fail("closed");
            }
        }
        let body = String::from_utf8_lossy(&self.buf[..len]).into_owned();
        self.buf.drain(..len);
        let status = head.split("\r\n").next().unwrap_or("");
        if !status.contains(" 200 ") {
            fail(status);
        }
        (head, body)
    }
}

#[derive(Default)]
struct Stats {
    pkts: u64,
    bytes: u64,
    lost: u64,
    frames: u64,
    last: Option<u16>,
}

fn client(url: &str, secs: f64) {
    let addr = url
        .strip_prefix("rtsp://")
        .and_then(|r| r.split('/').next())
        .filter(|a| a.contains(':'))
        .unwrap_or_else(|| fail("url must look like rtsp://host:port/path"));
    let t0 = Instant::now();
    let s = TcpStream::connect(addr).unwrap_or_else(|e| fail(&format!("connect: {e}")));
    let mut c = Rtsp { s, buf: Vec::new(), cseq: 0 };

    let (head, sdp) = c.req("DESCRIBE", url, "Accept: application/sdp\r\n");
    let base = header(&head, "content-base").map(str::to_string).unwrap_or_else(|| format!("{url}/"));
    // (kind, control) per m= section
    let mut medias: Vec<(String, Option<String>)> = Vec::new();
    for line in sdp.lines() {
        if let Some(m) = line.strip_prefix("m=") {
            medias.push((m.split_whitespace().next().unwrap_or("").to_string(), None));
        } else if let (Some(ctl), Some(last)) = (line.strip_prefix("a=control:"), medias.last_mut()) {
            last.1.get_or_insert_with(|| ctl.trim().to_string());
        }
    }
    let mut session = String::new();
    let mut kinds: BTreeMap<u8, String> = BTreeMap::new();
    for (i, (kind, ctl)) in medias.iter().enumerate() {
        let Some(ctl) = ctl else { continue };
        let u = if ctl.starts_with("rtsp://") { ctl.clone() } else { format!("{}/{ctl}", base.trim_end_matches('/')) };
        let mut extra = format!("Transport: RTP/AVP/TCP;unicast;interleaved={}-{}\r\n", 2 * i, 2 * i + 1);
        if !session.is_empty() {
            extra += &format!("Session: {session}\r\n");
        }
        let (h, _) = c.req("SETUP", &u, &extra);
        session = header(&h, "session")
            .map(|v| v.split(';').next().unwrap_or("").trim().to_string())
            .unwrap_or_else(|| fail("SETUP reply has no Session"));
        kinds.insert(2 * i as u8, kind.clone());
    }
    c.req("PLAY", url, &format!("Session: {session}\r\nRange: npt=0.000-\r\n"));

    let mut st: BTreeMap<String, Stats> = kinds.values().map(|k| (k.clone(), Stats::default())).collect();
    let mut first: Option<f64> = None;
    let t_play = Instant::now();
    let end = t_play + Duration::from_secs_f64(secs);
    c.s.set_read_timeout(Some(Duration::from_secs(5))).ok();
    'outer: while Instant::now() < end {
        while let Some(n) = c.whole_packet() {
            let ch = c.buf[1];
            if n >= 12
                && let Some(kind) = kinds.get(&ch) {
                    let pkt = &c.buf[4..4 + n];
                    let k = st.get_mut(kind).expect("stats per kind");
                    let seq = u16::from_be_bytes([pkt[2], pkt[3]]);
                    if let Some(last) = k.last {
                        k.lost += seq.wrapping_sub(last).wrapping_sub(1) as u64;
                    }
                    k.last = Some(seq);
                    k.pkts += 1;
                    k.bytes += (n - 12) as u64;
                    k.frames += (pkt[1] >> 7) as u64;
                    if kind == "video" && first.is_none() {
                        first = Some(t0.elapsed().as_secs_f64());
                    }
                }
            c.buf.drain(..4 + n);
        }
        if !c.buf.is_empty() && c.buf[0] != b'$' {
            // an RTSP message in between: drop it
            if let Some(i) = find(&c.buf, b"\r\n\r\n") {
                c.buf.drain(..i + 4);
                continue 'outer;
            }
        }
        if c.read_more() == 0 {
            break; // closed, or nothing for 5 s
        }
    }

    let mut out = serde_json::Map::new();
    out.insert("first_video_s".into(), first.map_or(Value::Null, |f| json!((f * 1000.0).round() / 1000.0)));
    out.insert("secs".into(), json!((t_play.elapsed().as_secs_f64() * 10.0).round() / 10.0));
    for (kind, k) in st {
        out.insert(kind, json!({ "pkts": k.pkts, "bytes": k.bytes, "lost": k.lost, "frames": k.frames }));
    }
    println!("{}", Value::Object(out));
}

fn num(s: &str) -> f64 {
    s.parse().unwrap_or_else(|_| fail(&format!("not a number: {s}")))
}

/// Summary of one side's clients: out/<prefix>-<name>-*.json
fn agg(prefix: &str, name: &str) -> String {
    let want = format!("{prefix}-{name}-");
    let mut files: Vec<_> = std::fs::read_dir("out")
        .map(|d| d.filter_map(Result::ok).map(|e| e.path()).collect())
        .unwrap_or_default();
    files.retain(|p| {
        let f = p.file_name().and_then(|f| f.to_str()).unwrap_or("");
        f.starts_with(&want) && f.ends_with(".json")
    });
    files.sort();
    let mut ok: Vec<Value> = Vec::new();
    let mut errs: Vec<String> = Vec::new();
    for f in &files {
        let text = std::fs::read_to_string(f).unwrap_or_default();
        match serde_json::from_str::<Value>(text.trim()) {
            Ok(v) if v.get("video").is_some() => ok.push(v),
            _ => errs.push(text.trim().chars().take(80).collect()),
        }
    }
    if ok.is_empty() {
        return format!("clients ok 0/{} {:?}", files.len(), errs.first().map(String::as_str).unwrap_or(""));
    }
    let n = ok.len() as f64;
    let field = |v: &Value, kind: &str, key: &str| v[kind][key].as_f64().unwrap_or(0.0);
    let frames = ok.iter().map(|v| field(v, "video", "frames")).sum::<f64>() as u64 / ok.len() as u64;
    let secs = ok[0]["secs"].as_f64().unwrap_or(1.0);
    let mbit = ok.iter().map(|v| field(v, "video", "bytes")).sum::<f64>() * 8.0 / n / secs / 1e6;
    let lost: f64 = ok.iter().map(|v| field(v, "video", "lost") + field(v, "audio", "lost")).sum();
    let fv: Vec<f64> = ok.iter().map(|v| v["first_video_s"].as_f64().unwrap_or(99.0)).collect();
    let (lo, hi) = fv.iter().fold((f64::MAX, f64::MIN), |(a, b), &x| (a.min(x), b.max(x)));
    format!(
        "ok {}/{}  frames/client {frames}  Mbit/s/client {mbit:.2}  lost {lost}  first video {lo:.2}-{hi:.2} s",
        ok.len(),
        files.len()
    )
}

fn report(a: &[String]) {
    let (name, clients) = (&a[0], &a[1]);
    let (u0, u1, g0, g1, t0, t1) = (num(&a[2]), num(&a[3]), num(&a[4]), num(&a[5]), num(&a[6]), num(&a[7]));
    let (um, gm, ua, ga) = (&a[8], &a[9], &a[10], &a[11]);
    let wall = t1 - t0;
    let busy = clients != "0";
    println!("## {name} ({clients} clients, {wall:.0} s)");
    println!(
        "umfula  cpu {:6.2}%  mem {um} MiB (anon {ua})  {}",
        (u1 - u0) / wall / 1e4,
        if busy { agg("u", name) } else { String::new() }
    );
    println!(
        "go2rtc  cpu {:6.2}%  mem {gm} MiB (anon {ga})  {}",
        (g1 - g0) / wall / 1e4,
        if busy { agg("g", name) } else { String::new() }
    );
}
