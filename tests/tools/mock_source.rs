//! A minimal RTSP source for testing umfula without a camera.
//!
//! Serves one Annex B H.264 or H.265 file in a loop over TCP interleaved RTP, to one client at a time. Its
//! packetiser is written independently of umfula's, so a stream that survives  mock_source -> umfula -> ffmpeg
//! checks umfula's depacketise/repacketise path end to end. Only the standard library is used.
//!
//! ```sh
//! ffmpeg -f lavfi -i testsrc2=size=640x360:rate=25 -t 4 -c:v libx265 \
//!     -x265-params keyint=25:bframes=0 -f hevc sample.h265
//! cargo run --release --example mock_source -- sample.h265 h265 18600   # rtsp://127.0.0.1:18600/test
//! ```

use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

const MTU: usize = 1200;
const FPS: u32 = 25;

#[derive(Clone, Copy, PartialEq)]
enum Codec {
    H264,
    H265,
}

/// Splits an Annex B byte string into NAL units.
fn nal_units(data: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut start: Option<usize> = None;
    let mut i = 0;
    while let Some(j) = find(&data[i..], &[0, 0, 1]).map(|p| p + i) {
        if let Some(s) = start {
            let mut end = j;
            while end > s && data[end - 1] == 0 {
                end -= 1; // the zero of a 4-byte start code
            }
            out.push(&data[s..end]);
        }
        start = Some(j + 3);
        i = j + 3;
    }
    if let Some(s) = start {
        out.push(&data[s..]);
    }
    out.retain(|n| !n.is_empty());
    out
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// Groups NAL units into frames: each frame ends at its slice NAL.
fn access_units(nals: Vec<&[u8]>, codec: Codec) -> Vec<Vec<&[u8]>> {
    let mut frames = Vec::new();
    let mut cur = Vec::new();
    for n in nals {
        cur.push(n);
        let vcl = match codec {
            Codec::H265 => (n[0] >> 1) & 0x3F < 32,
            Codec::H264 => matches!(n[0] & 0x1F, 1 | 5),
        };
        if vcl {
            frames.push(std::mem::take(&mut cur));
        }
    }
    frames
}

/// RTP payloads for one NAL unit (whole, or FU fragments).
fn packets(nal: &[u8], codec: Codec) -> Vec<Vec<u8>> {
    if nal.len() <= MTU {
        return vec![nal.to_vec()];
    }
    let (head, body, typ) = match codec {
        Codec::H265 => (vec![(nal[0] & 0x81) | (49 << 1), nal[1]], &nal[2..], (nal[0] >> 1) & 0x3F),
        Codec::H264 => (vec![(nal[0] & 0xE0) | 28], &nal[1..], nal[0] & 0x1F),
    };
    let chunks: Vec<&[u8]> = body.chunks(MTU).collect();
    let last = chunks.len() - 1;
    chunks
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let flags = if i == 0 { 0x80 } else { 0 } | if i == last { 0x40 } else { 0 };
            let mut p = head.clone();
            p.push(flags | typ);
            p.extend_from_slice(c);
            p
        })
        .collect()
}

/// Answers RTSP requests until PLAY. Returns false when the client left or sent TEARDOWN first.
fn handshake(conn: &mut TcpStream, codec: Codec) -> std::io::Result<bool> {
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let end = loop {
            if let Some(p) = find(&buf, b"\r\n\r\n") {
                break p;
            }
            let mut d = [0u8; 4096];
            let n = conn.read(&mut d)?;
            if n == 0 {
                return Ok(false);
            }
            buf.extend_from_slice(&d[..n]);
        };
        let head = String::from_utf8_lossy(&buf[..end]).into_owned();
        buf.drain(..end + 4);
        let mut lines = head.split("\r\n");
        let method = lines.next().and_then(|l| l.split_whitespace().next()).unwrap_or("").to_string();
        let cseq = head
            .split("\r\n")
            .find(|l| l.to_ascii_lowercase().starts_with("cseq"))
            .and_then(|l| l.split_once(':'))
            .map(|(_, v)| v.trim().to_string())
            .unwrap_or_default();
        let (mut extra, mut body) = (String::new(), String::new());
        match method.as_str() {
            "OPTIONS" => extra = "Public: OPTIONS, DESCRIBE, SETUP, PLAY, TEARDOWN\r\n".into(),
            "DESCRIBE" => {
                let name = if codec == Codec::H265 { "H265" } else { "H264" };
                body = format!(
                    "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=mock\r\nt=0 0\r\nm=video 0 RTP/AVP 96\r\n\
                     a=rtpmap:96 {name}/90000\r\n{}a=control:track0\r\n",
                    if codec == Codec::H264 { "a=fmtp:96 packetization-mode=1\r\n" } else { "" }
                );
                extra = format!("Content-Type: application/sdp\r\nContent-Length: {}\r\n", body.len());
            }
            "SETUP" => extra = "Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\nSession: 1234\r\n".into(),
            "PLAY" => extra = "Session: 1234\r\n".into(),
            _ => {}
        }
        conn.write_all(format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n{extra}\r\n{body}").as_bytes())?;
        match method.as_str() {
            "PLAY" => return Ok(true),
            "TEARDOWN" => return Ok(false),
            _ => {}
        }
    }
}

fn session(mut conn: TcpStream, frames: &[Vec<&[u8]>], codec: Codec) -> std::io::Result<()> {
    if !handshake(&mut conn, codec)? {
        return Ok(());
    }
    let (mut seq, mut ts): (u16, u32) = (0, 12345);
    let start = Instant::now();
    let mut n: u32 = 0;
    let mut sink = [0u8; 65536];
    loop {
        for frame in frames {
            let payloads: Vec<Vec<u8>> = frame.iter().flat_map(|nal| packets(nal, codec)).collect();
            let mut out = Vec::new();
            for (i, p) in payloads.iter().enumerate() {
                let marker = if i == payloads.len() - 1 { 0x80 } else { 0 };
                let len = (12 + p.len()) as u16;
                out.extend_from_slice(&[b'$', 0]);
                out.extend_from_slice(&len.to_be_bytes());
                out.extend_from_slice(&[0x80, marker | 96]);
                out.extend_from_slice(&seq.to_be_bytes());
                out.extend_from_slice(&ts.to_be_bytes());
                out.extend_from_slice(&0xABCDu32.to_be_bytes());
                out.extend_from_slice(p);
                seq = seq.wrapping_add(1);
            }
            conn.set_nonblocking(false)?;
            conn.write_all(&out)?;
            // Drain anything the client sent (RTCP, keep-alives); an empty read means it left.
            conn.set_nonblocking(true)?;
            match conn.read(&mut sink) {
                Ok(0) => return Ok(()),
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) => return Err(e),
            }
            n += 1;
            ts = ts.wrapping_add(90000 / FPS);
            let due = start + Duration::from_secs_f64(n as f64 / FPS as f64);
            if let Some(wait) = due.checked_duration_since(Instant::now()) {
                std::thread::sleep(wait);
            }
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 4 {
        eprintln!("usage: mock_source <file.h264|file.h265> <h264|h265> <port>");
        std::process::exit(2);
    }
    let codec = match args[2].as_str() {
        "h264" => Codec::H264,
        "h265" => Codec::H265,
        other => {
            eprintln!("unknown codec {other:?}: use h264 or h265");
            std::process::exit(2);
        }
    };
    let port: u16 = args[3].parse().expect("port must be a number");
    let data = std::fs::read(&args[1]).unwrap_or_else(|e| panic!("cannot read {}: {e}", args[1]));
    let frames = access_units(nal_units(&data), codec);
    // std's TcpListener sets SO_REUSEADDR on Unix, as the Python version did by hand.
    let srv = TcpListener::bind(("127.0.0.1", port)).unwrap_or_else(|e| panic!("cannot listen on {port}: {e}"));
    println!("{} frames, rtsp://127.0.0.1:{port}/test", frames.len());
    // One client at a time; a failed accept or a session error just moves on to the next client.
    for conn in srv.incoming().flatten() {
        let _ = session(conn, &frames, codec);
    }
}
