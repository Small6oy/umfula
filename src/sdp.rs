//! The small part of SDP umfula needs: read the media sections a source
//! offers, and write the description umfula serves to its own clients.

use crate::hub::{Codec, StreamInfo, Track};

/// One `m=` section of a source's SDP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaDesc {
    pub media: String,
    pub payload_type: u8,
    /// Text after `a=rtpmap:<pt> `, e.g. `H264/90000`.
    pub rtpmap: Option<String>,
    /// Text after `a=fmtp:<pt> `.
    pub fmtp: Option<String>,
    /// `a=sendonly`: on audio, usually a backchannel (see [`is_backchannel`]).
    pub send_only: bool,
}

/// Whether `track` is a backchannel, which takes audio and sends none: ONVIF marks it `sendonly`. A camera may
/// mark its ordinary tracks so too, so it counts only beside an audio or video track that is not `sendonly`.
pub fn is_backchannel(track: &MediaDesc, all: &[MediaDesc]) -> bool {
    track.media == "audio"
        && track.send_only
        && all.iter().any(|d| matches!(d.media.as_str(), "audio" | "video") && !d.send_only)
}

pub fn parse_media(sdp: &str) -> Vec<MediaDesc> {
    let mut out: Vec<MediaDesc> = Vec::new();
    for line in sdp.lines() {
        let line = line.trim();
        if let Some(m) = line.strip_prefix("m=") {
            let mut parts = m.split_ascii_whitespace();
            let media = parts.next().unwrap_or("").to_ascii_lowercase();
            let pt = parts.nth(2).and_then(|p| p.parse().ok()).unwrap_or(255);
            out.push(MediaDesc {
                media,
                payload_type: pt,
                rtpmap: None,
                fmtp: None,
                send_only: false,
            });
        } else if let Some(cur) = out.last_mut() {
            if line == "a=sendonly" {
                cur.send_only = true;
            } else if let Some(v) = attr_for(line, "a=rtpmap:", cur.payload_type) {
                cur.rtpmap.get_or_insert(v);
            } else if let Some(v) = attr_for(line, "a=fmtp:", cur.payload_type) {
                cur.fmtp.get_or_insert(v);
            }
        }
    }
    out
}

fn attr_for(line: &str, prefix: &str, pt: u8) -> Option<String> {
    let rest = line.strip_prefix(prefix)?;
    let (num, value) = match rest.split_once(|c: char| c.is_ascii_whitespace()) {
        Some((n, v)) => (n, v.trim()),
        None => (rest, ""),
    };
    (num.parse::<u8>().ok()? == pt).then(|| value.to_string())
}

/// Value of one `key=value` parameter in an fmtp string.
pub fn fmtp_param<'a>(fmtp: &'a str, key: &str) -> Option<&'a str> {
    fmtp.split(';').find_map(|p| {
        let (k, v) = p.trim().split_once('=')?;
        k.trim().eq_ignore_ascii_case(key).then_some(v.trim())
    })
}

/// The fmtp umfula announces for a track. Video parameters pass through
/// unchanged. AAC is rewritten because umfula always sends the AAC-hbr layout
/// (13-bit size, 3-bit index), whatever the source used.
pub fn out_fmtp(codec: Codec, source_fmtp: Option<&str>) -> Option<String> {
    match codec {
        Codec::H264 => Some(match source_fmtp {
            Some(f) if !f.is_empty() => f.to_string(),
            _ => "packetization-mode=1".to_string(),
        }),
        Codec::Aac => {
            let config = source_fmtp.and_then(|f| fmtp_param(f, "config"))?;
            Some(format!(
                "profile-level-id=1;mode=AAC-hbr;sizelength=13;indexlength=3;indexdeltalength=3;config={config}"
            ))
        }
        Codec::H265 | Codec::Passthrough => {
            source_fmtp.filter(|f| !f.is_empty()).map(str::to_string)
        }
    }
}

/// SDP for a DESCRIBE answer.
pub fn build(name: &str, info: &StreamInfo) -> String {
    let mut s = String::with_capacity(512);
    s.push_str("v=0\r\n");
    s.push_str("o=- 0 0 IN IP4 0.0.0.0\r\n");
    s.push_str(&format!("s=umfula/{name}\r\n"));
    s.push_str("c=IN IP4 0.0.0.0\r\n");
    s.push_str("t=0 0\r\n");
    s.push_str("a=control:*\r\n");
    for (i, t) in info.tracks.iter().enumerate() {
        track_lines(&mut s, i, t);
    }
    s
}

fn track_lines(s: &mut String, i: usize, t: &Track) {
    s.push_str(&format!("m={} 0 RTP/AVP {}\r\n", t.media, t.payload_type));
    if let Some(r) = &t.rtpmap {
        s.push_str(&format!("a=rtpmap:{} {}\r\n", t.payload_type, r));
    }
    if let Some(f) = &t.fmtp {
        s.push_str(&format!("a=fmtp:{} {}\r\n", t.payload_type, f));
    }
    s.push_str(&format!("a=control:trackID={i}\r\n"));
}

#[cfg(test)]
mod tests {
    use super::*;

    const SRC: &str = "v=0\r\no=- 1 1 IN IP4 10.0.0.1\r\ns=cam\r\nt=0 0\r\n\
m=video 0 RTP/AVP 96\r\na=rtpmap:96 H265/90000\r\na=fmtp:96 sprop-vps=QAE=;sprop-sps=QgE=;sprop-pps=RAE=\r\na=control:track1\r\n\
m=audio 0 RTP/AVP 97\r\na=rtpmap:97 MPEG4-GENERIC/16000/1\r\na=fmtp:97 streamtype=5; profile-level-id=1; mode=AAC-hbr; config=1408; sizelength=13\r\na=control:track2\r\n\
m=audio 0 RTP/AVP 8\r\na=control:track3\r\n";

    #[test]
    fn marks_the_backchannel() {
        let m = parse_media("m=audio 0 RTP/AVP 97\r\na=recvonly\r\nm=audio 0 RTP/AVP 0\r\na=sendonly\r\n");
        assert_eq!(m.iter().map(|m| m.send_only).collect::<Vec<_>>(), [false, true]);
    }

    #[test]
    fn tells_a_backchannel_from_ordinary_sendonly_tracks() {
        let backchannels = |sdp: &str| {
            let m = parse_media(sdp);
            m.iter().map(|d| is_backchannel(d, &m)).collect::<Vec<_>>()
        };
        let (video, audio) = ("m=video 0 RTP/AVP 96\r\n", "m=audio 0 RTP/AVP 0\r\n");
        let so = "a=sendonly\r\n";
        assert_eq!(backchannels(&format!("{video}{audio}{audio}{so}")), [false, false, true]);
        // No sound of its own, only the backchannel.
        assert_eq!(backchannels(&format!("{video}{audio}{so}")), [false, true]);
        assert_eq!(backchannels(&format!("{audio}{audio}{so}")), [false, true]);
        // A camera that marks everything it sends.
        assert_eq!(backchannels(&format!("{video}{so}{audio}{so}")), [false, false]);
        // Video is never a backchannel.
        assert_eq!(backchannels(&format!("{video}{so}{audio}")), [false, false]);
    }

    #[test]
    fn parses_media_sections() {
        let m = parse_media(SRC);
        assert_eq!(m.len(), 3);
        assert_eq!(m[0].media, "video");
        assert_eq!(m[0].payload_type, 96);
        assert_eq!(m[0].rtpmap.as_deref(), Some("H265/90000"));
        assert!(m[0].fmtp.as_deref().unwrap().starts_with("sprop-vps"));
        assert_eq!(m[1].rtpmap.as_deref(), Some("MPEG4-GENERIC/16000/1"));
        assert_eq!(m[2].payload_type, 8);
        assert_eq!(m[2].rtpmap, None);
    }

    #[test]
    fn aac_fmtp_is_rewritten() {
        let m = parse_media(SRC);
        let f = out_fmtp(Codec::Aac, m[1].fmtp.as_deref()).unwrap();
        assert!(f.contains("config=1408"));
        assert!(f.contains("indexlength=3"));
        assert_eq!(out_fmtp(Codec::Aac, Some("mode=AAC-hbr")), None);
    }

    #[test]
    fn h264_gets_a_packetization_mode() {
        assert_eq!(
            out_fmtp(Codec::H264, None).as_deref(),
            Some("packetization-mode=1")
        );
    }

    #[test]
    fn builds_sdp() {
        let info = StreamInfo {
            tracks: vec![Track {
                media: "video".into(),
                codec: Codec::H264,
                payload_type: 96,
                clock_rate: 90000,
                rtpmap: Some("H264/90000".into()),
                fmtp: Some("packetization-mode=1".into()),
            }],
        };
        let s = build("front", &info);
        assert!(s.contains("m=video 0 RTP/AVP 96\r\n"));
        assert!(s.contains("a=rtpmap:96 H264/90000\r\n"));
        assert!(s.contains("a=control:trackID=0\r\n"));
        assert_eq!(parse_media(&s).len(), 1);
    }
}
