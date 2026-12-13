//! umfula-conv: umfula's conversion helper. One process per converted stream.
//!
//! stdin: one JSON line (device and the tracks to convert), then frames
//!   `[u8 id][u8 flags][u64 pts][u32 len][data]` (little-endian; flags bit 0 = key frame).
//!   Flags bit 1 = control, not a frame: `data` = the video track's new bitrate in kbit/s (u32);
//!   the running encoder takes it from its next picture.
//! stdout: `[u8 type]` then
//!   1 packet  `[u8 id][u8 flags][u64 pts][u32 len][data]`
//!   2 config  `[u8 id][u32 len][data]` (AAC AudioSpecificConfig, before that track's first packet)
//!   3 error   `[u32 len][text]` (a note; when fatal the process exits non-zero after it)
//!
//! Video runs on the GPU through VA-API, in Rust (libva and the driver are the only C). Audio is decoded,
//! resampled and encoded in Rust.
//! EOF on stdin flushes every encoder and exits 0.

mod audio;
mod bits;
mod hevc;
mod video;
mod vpp;
#[cfg(test)]
mod slice_header_test;

use std::io::{BufReader, BufWriter, Read, Write};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Arc, Mutex};

use serde::Deserialize;

#[derive(Deserialize)]
struct Header {
    #[serde(default = "default_device")]
    device: String,
    tracks: Vec<TrackSpec>,
}

fn default_device() -> String {
    "/dev/dri/renderD128".into()
}

#[derive(Deserialize, Clone, Debug)]
pub struct TrackSpec {
    pub id: u8,
    pub kind: String,
    #[serde(rename = "in")]
    pub input: Side,
    #[serde(rename = "out")]
    pub output: Side,
}

#[derive(Deserialize, Clone, Debug, Default)]
pub struct Side {
    pub codec: String,
    #[serde(default)]
    pub rate: Option<u32>,
    #[serde(default)]
    pub channels: Option<u32>,
    #[serde(default)]
    pub config: Option<String>,
    #[serde(default)]
    pub bitrate_kbps: Option<u32>,
    #[serde(default)]
    pub max_height: Option<u32>,
    /// Video: at most this many pictures a second; the ones in between are dropped after decoding
    /// (input key frames are always kept).
    #[serde(default)]
    pub max_fps: Option<u32>,
}

pub struct Frame {
    pub key: bool,
    pub pts: u64,
    pub data: Vec<u8>,
    /// A control message (new bitrate), not a picture.
    pub control: bool,
}

/// The shared stdout. Every message is written whole and flushed.
#[derive(Clone)]
pub struct Out(Arc<Mutex<BufWriter<std::io::Stdout>>>);

impl Out {
    fn write(&self, bytes: &[u8]) {
        let mut w = self.0.lock().unwrap();
        // umfula went away: nothing left to do.
        if w.write_all(bytes).and_then(|_| w.flush()).is_err() {
            std::process::exit(0);
        }
    }

    pub fn packet(&self, id: u8, key: bool, pts: u64, data: &[u8]) {
        let mut m = Vec::with_capacity(15 + data.len());
        m.push(1);
        m.push(id);
        m.push(key as u8);
        m.extend_from_slice(&pts.to_le_bytes());
        m.extend_from_slice(&(data.len() as u32).to_le_bytes());
        m.extend_from_slice(data);
        self.write(&m);
    }

    pub fn config(&self, id: u8, data: &[u8]) {
        let mut m = vec![2, id];
        m.extend_from_slice(&(data.len() as u32).to_le_bytes());
        m.extend_from_slice(data);
        self.write(&m);
    }

    pub fn note(&self, text: &str) {
        eprintln!("umfula-conv: {text}");
        let mut m = vec![3];
        m.extend_from_slice(&(text.len() as u32).to_le_bytes());
        m.extend_from_slice(text.as_bytes());
        self.write(&m);
    }

    pub fn fatal(&self, code: i32, text: &str) -> ! {
        self.note(text);
        std::process::exit(code);
    }
}

fn main() {
    let out = Out(Arc::new(Mutex::new(BufWriter::new(std::io::stdout()))));
    let mut input = BufReader::with_capacity(1 << 20, std::io::stdin().lock());

    let mut line = Vec::new();
    loop {
        let mut b = [0u8; 1];
        match input.read(&mut b) {
            Ok(1) if b[0] == b'\n' => break,
            Ok(1) => line.push(b[0]),
            _ => out.fatal(1, "no header line on stdin"),
        }
        if line.len() > 64 << 10 {
            out.fatal(1, "header line too long");
        }
    }
    let header: Header = match serde_json::from_slice(&line) {
        Ok(h) => h,
        Err(e) => out.fatal(1, &format!("bad header: {e}")),
    };

    let mut senders: Vec<Option<SyncSender<Frame>>> = vec![None; 256];
    let mut is_video = [false; 256];
    let mut workers = Vec::new();
    for t in header.tracks {
        let (tx, rx) = sync_channel::<Frame>(256);
        senders[t.id as usize] = Some(tx);
        is_video[t.id as usize] = t.kind == "video";
        let out = out.clone();
        let device = header.device.clone();
        let name = format!("{}-{}", t.kind, t.id);
        let w = std::thread::Builder::new().name(name).spawn(move || match t.kind.as_str() {
            "video" => video::run(&device, &t, rx, &out),
            "audio" => audio::run(&t, rx, &out),
            k => out.fatal(1, &format!("track {}: unknown kind {k:?}", t.id)),
        });
        workers.push(w.expect("spawn"));
    }

    let mut head = [0u8; 14];
    loop {
        if input.read_exact(&mut head).is_err() {
            break; // EOF: flush and exit
        }
        let id = head[0];
        let key = head[1] & 1 != 0;
        let control = head[1] & 2 != 0;
        let pts = u64::from_le_bytes(head[2..10].try_into().unwrap());
        let len = u32::from_le_bytes(head[10..14].try_into().unwrap()) as usize;
        if len > 64 << 20 {
            out.fatal(1, &format!("frame of {len} bytes on track {id}"));
        }
        let mut data = vec![0u8; len];
        if input.read_exact(&mut data).is_err() {
            break;
        }
        if control && !is_video[id as usize] {
            continue;
        }
        if let Some(tx) = &senders[id as usize] {
            // A worker that ended has reported why; drop its frames.
            let _ = tx.send(Frame { key, pts, data, control });
        }
    }
    drop(senders);
    for w in workers {
        let _ = w.join();
    }
}
