//! Video conversion on the GPU: VA-API decode -> scale_vaapi (only when the height is capped) ->
//! h264_vaapi / hevc_vaapi. Frames never leave the GPU. FFmpeg (C) does the codec work; the rest is here.
//!
//! Key frames follow the input: a picture that was a key frame in the input is encoded as an IDR, and the
//! encoder adds none of its own, so the converted stream has the camera's group-of-pictures layout.
//! Timestamps pass through (90 kHz). No B-frames, so packets come out in input order.

use std::collections::VecDeque;
use std::ffi::{CStr, CString};
use std::ptr::{null, null_mut};
use std::sync::mpsc::Receiver;

use ffmpeg_sys_next as ff;

use crate::{Frame, Out, TrackSpec};

fn err_text(code: i32) -> String {
    let mut buf = [0 as std::ffi::c_char; 128];
    unsafe { ff::av_strerror(code, buf.as_mut_ptr(), buf.len()) };
    unsafe { CStr::from_ptr(buf.as_ptr()) }.to_string_lossy().into_owned()
}

unsafe extern "C" fn pick_vaapi(_: *mut ff::AVCodecContext, mut fmts: *const ff::AVPixelFormat) -> ff::AVPixelFormat {
    unsafe {
        while *fmts != ff::AVPixelFormat::AV_PIX_FMT_NONE {
            if *fmts == ff::AVPixelFormat::AV_PIX_FMT_VAAPI {
                return *fmts;
            }
            fmts = fmts.add(1);
        }
    }
    ff::AVPixelFormat::AV_PIX_FMT_NONE
}

struct Scaler {
    graph: *mut ff::AVFilterGraph,
    src: *mut ff::AVFilterContext,
    sink: *mut ff::AVFilterContext,
}

struct Video<'a> {
    id: u8,
    out: &'a Out,
    out_codec: String,
    bitrate: i64,
    max_height: Option<u32>,
    device: *mut ff::AVBufferRef,
    dec: *mut ff::AVCodecContext,
    scaler: Option<Scaler>,
    enc: *mut ff::AVCodecContext,
    pkt: *mut ff::AVPacket,
    frame: *mut ff::AVFrame,
    scaled: *mut ff::AVFrame,
    /// Pictures waiting for the encoder to open (it needs the frame rate, so the first two frames).
    held: VecDeque<*mut ff::AVFrame>,
    /// Input key flags by timestamp, until their picture comes out of the decoder.
    keys: VecDeque<(i64, bool)>,
}

pub fn run(device: &str, t: &TrackSpec, rx: Receiver<Frame>, out: &Out) {
    let id = t.id;
    let in_codec = match t.input.codec.to_ascii_lowercase().as_str() {
        "h264" => ff::AVCodecID::AV_CODEC_ID_H264,
        "h265" | "hevc" => ff::AVCodecID::AV_CODEC_ID_HEVC,
        c => out.fatal(1, &format!("video track {id}: cannot decode {c:?}")),
    };
    let out_codec = match t.output.codec.to_ascii_lowercase().as_str() {
        "h264" => "h264_vaapi",
        "h265" | "hevc" => "hevc_vaapi",
        c => out.fatal(1, &format!("video track {id}: cannot encode {c:?}")),
    };
    let Some(kbps) = t.output.bitrate_kbps.filter(|k| *k > 0) else {
        out.fatal(1, &format!("video track {id}: bitrate_kbps missing"))
    };
    let mut v = unsafe { Video::open(device, id, in_codec, out_codec, kbps, t.output.max_height, out) };
    let mut started = false;
    for f in rx.iter() {
        if !started {
            if !f.key {
                continue; // wait for the first key frame
            }
            started = true;
        }
        unsafe { v.decode(Some(&f)) };
    }
    unsafe {
        v.decode(None);
        v.flush_encoder();
    }
}

impl<'a> Video<'a> {
    unsafe fn open(device: &str, id: u8, codec: ff::AVCodecID, out_codec: &str, kbps: u32, max_height: Option<u32>, out: &'a Out) -> Self {
        unsafe {
            ff::av_log_set_level(ff::AV_LOG_ERROR);
            let mut dev = null_mut();
            let path = CString::new(device).unwrap();
            let r = ff::av_hwdevice_ctx_create(&mut dev, ff::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI, path.as_ptr(), null_mut(), 0);
            if r < 0 {
                out.fatal(2, &format!("no VA-API hardware encoder: cannot open {device}: {}", err_text(r)));
            }
            let name = CString::new(out_codec).unwrap();
            if ff::avcodec_find_encoder_by_name(name.as_ptr()).is_null() {
                out.fatal(2, &format!("no VA-API hardware encoder: {out_codec} missing from this build"));
            }
            let decoder = ff::avcodec_find_decoder(codec);
            let dec = ff::avcodec_alloc_context3(decoder);
            (*dec).hw_device_ctx = ff::av_buffer_ref(dev);
            (*dec).get_format = Some(pick_vaapi);
            (*dec).pkt_timebase = ff::AVRational { num: 1, den: 90_000 };
            (*dec).flags |= ff::AV_CODEC_FLAG_LOW_DELAY as i32;
            // Hardware decode needs a few spare surfaces for the encoder still holding frames.
            (*dec).extra_hw_frames = 4;
            let r = ff::avcodec_open2(dec, decoder, null_mut());
            if r < 0 {
                out.fatal(2, &format!("video track {id}: decoder: {}", err_text(r)));
            }
            Video {
                id,
                out,
                out_codec: out_codec.to_string(),
                bitrate: kbps as i64 * 1000,
                max_height,
                device: dev,
                dec,
                scaler: None,
                enc: null_mut(),
                pkt: ff::av_packet_alloc(),
                frame: ff::av_frame_alloc(),
                scaled: ff::av_frame_alloc(),
                held: VecDeque::new(),
                keys: VecDeque::new(),
            }
        }
    }

    fn fatal(&self, code: i32, msg: String) -> ! {
        self.out.fatal(code, &format!("video track {}: {msg}", self.id))
    }

    /// Feeds one input frame (None = end of input) and passes every picture on.
    unsafe fn decode(&mut self, f: Option<&Frame>) {
        unsafe {
            let r = match f {
                Some(f) => {
                    let pkt = self.pkt;
                    if ff::av_new_packet(pkt, f.data.len() as i32) < 0 {
                        self.fatal(1, "out of memory".into());
                    }
                    std::ptr::copy_nonoverlapping(f.data.as_ptr(), (*pkt).data, f.data.len());
                    (*pkt).pts = f.pts as i64;
                    (*pkt).dts = f.pts as i64;
                    if f.key {
                        (*pkt).flags |= ff::AV_PKT_FLAG_KEY;
                    }
                    self.keys.push_back((f.pts as i64, f.key));
                    if self.keys.len() > 64 {
                        self.keys.pop_front();
                    }
                    let r = ff::avcodec_send_packet(self.dec, pkt);
                    ff::av_packet_unref(pkt);
                    r
                }
                None => ff::avcodec_send_packet(self.dec, null()),
            };
            if r < 0 && r != ff::AVERROR_EOF {
                // A broken frame: the decoder recovers at the next key frame.
                self.out.note(&format!("video track {}: frame not decoded: {}", self.id, err_text(r)));
            }
            loop {
                let r = ff::avcodec_receive_frame(self.dec, self.frame);
                if r == ff::AVERROR(ff::EAGAIN) || r == ff::AVERROR_EOF {
                    break;
                }
                if r < 0 {
                    self.out.note(&format!("video track {}: decode: {}", self.id, err_text(r)));
                    break;
                }
                let pts = (*self.frame).best_effort_timestamp;
                (*self.frame).pts = pts;
                let mut key = false;
                while let Some(&(p, k)) = self.keys.front() {
                    if p > pts {
                        break;
                    }
                    self.keys.pop_front();
                    if p == pts {
                        key = k;
                    }
                }
                self.picture(key);
                ff::av_frame_unref(self.frame);
            }
        }
    }

    /// One decoded picture (in `self.frame`): scale if asked, then encode.
    unsafe fn picture(&mut self, key: bool) {
        unsafe {
            let w = (*self.frame).width;
            let h = (*self.frame).height;
            let target = self.max_height.map(|m| m as i32).filter(|m| *m < h);
            let pic = if let Some(th) = target {
                if self.scaler.is_none() {
                    let tw = ((w as i64 * th as i64 / h as i64) as i32 + 1) & !1;
                    self.scaler = Some(self.make_scaler(w, h, tw, th & !1));
                }
                let s = self.scaler.as_ref().unwrap();
                let r = ff::av_buffersrc_add_frame_flags(s.src, self.frame, ff::AV_BUFFERSRC_FLAG_KEEP_REF as i32);
                if r < 0 {
                    self.fatal(1, format!("scale: {}", err_text(r)));
                }
                let r = ff::av_buffersink_get_frame(s.sink, self.scaled);
                if r < 0 {
                    return; // nothing out yet
                }
                self.scaled
            } else {
                self.frame
            };
            (*pic).pict_type = if key { ff::AVPictureType::AV_PICTURE_TYPE_I } else { ff::AVPictureType::AV_PICTURE_TYPE_NONE };
            if self.enc.is_null() {
                // Hold pictures until two timestamps give the frame rate.
                let held = ff::av_frame_clone(pic);
                self.held.push_back(held);
                if pic == self.scaled {
                    ff::av_frame_unref(self.scaled);
                }
                if self.held.len() < 2 {
                    return;
                }
                let a = (*self.held[0]).pts;
                let b = (*self.held[1]).pts;
                let gap = (b - a).max(1);
                let fps = ((90_000 + gap / 2) / gap).clamp(1, 120) as i32;
                self.open_encoder(self.held[0], fps);
                while let Some(mut f) = self.held.pop_front() {
                    self.encode(f);
                    ff::av_frame_free(&mut f);
                }
                return;
            }
            self.encode(pic);
            if pic == self.scaled {
                ff::av_frame_unref(self.scaled);
            }
        }
    }

    unsafe fn make_scaler(&self, w: i32, h: i32, tw: i32, th: i32) -> Scaler {
        unsafe {
            let graph = ff::avfilter_graph_alloc();
            let mut src = null_mut();
            let mut scale = null_mut();
            let mut sink = null_mut();
            let args = CString::new(format!(
                "video_size={w}x{h}:pix_fmt={}:time_base=1/90000:pixel_aspect=1/1",
                ff::AVPixelFormat::AV_PIX_FMT_VAAPI as i32
            ))
            .unwrap();
            let c = |s: &str| CString::new(s).unwrap();
            let mut r = ff::avfilter_graph_create_filter(&mut src, ff::avfilter_get_by_name(c("buffer").as_ptr()), c("in").as_ptr(), args.as_ptr(), null_mut(), graph);
            if r >= 0 {
                let par = ff::av_buffersrc_parameters_alloc();
                (*par).hw_frames_ctx = (*self.frame).hw_frames_ctx;
                r = ff::av_buffersrc_parameters_set(src, par);
                ff::av_free(par as *mut _);
            }
            if r >= 0 {
                let a = c(&format!("w={tw}:h={th}"));
                r = ff::avfilter_graph_create_filter(&mut scale, ff::avfilter_get_by_name(c("scale_vaapi").as_ptr()), c("scale").as_ptr(), a.as_ptr(), null_mut(), graph);
            }
            if r >= 0 {
                r = ff::avfilter_graph_create_filter(&mut sink, ff::avfilter_get_by_name(c("buffersink").as_ptr()), c("out").as_ptr(), null(), null_mut(), graph);
            }
            if r >= 0 {
                r = ff::avfilter_link(src, 0, scale, 0);
            }
            if r >= 0 {
                r = ff::avfilter_link(scale, 0, sink, 0);
            }
            if r >= 0 {
                r = ff::avfilter_graph_config(graph, null_mut());
            }
            if r < 0 {
                self.fatal(1, format!("scale_vaapi {w}x{h} -> {tw}x{th}: {}", err_text(r)));
            }
            self.out.note(&format!("video track {}: scaling {w}x{h} -> {tw}x{th} on the GPU", self.id));
            Scaler { graph, src, sink }
        }
    }

    unsafe fn open_encoder(&mut self, first: *mut ff::AVFrame, fps: i32) {
        unsafe {
            let name = CString::new(self.out_codec.as_str()).unwrap();
            let codec = ff::avcodec_find_encoder_by_name(name.as_ptr());
            let enc = ff::avcodec_alloc_context3(codec);
            (*enc).width = (*first).width;
            (*enc).height = (*first).height;
            (*enc).pix_fmt = ff::AVPixelFormat::AV_PIX_FMT_VAAPI;
            (*enc).sw_pix_fmt = ff::AVPixelFormat::AV_PIX_FMT_NV12;
            (*enc).hw_frames_ctx = ff::av_buffer_ref((*first).hw_frames_ctx);
            (*enc).time_base = ff::AVRational { num: 1, den: 90_000 };
            (*enc).framerate = ff::AVRational { num: fps, den: 1 };
            (*enc).sample_aspect_ratio = ff::AVRational { num: 1, den: 1 };
            // Keep the camera's colour description: Thingino cameras send full range, and an encoder left at
            // its default marks the output limited range, which players show washed out.
            (*enc).color_range = (*first).color_range;
            (*enc).colorspace = (*first).colorspace;
            (*enc).color_primaries = (*first).color_primaries;
            (*enc).color_trc = (*first).color_trc;
            (*enc).chroma_sample_location = (*first).chroma_location;
            (*enc).bit_rate = self.bitrate;
            (*enc).rc_max_rate = self.bitrate * 3 / 2;
            (*enc).rc_buffer_size = (self.bitrate * 2) as i32;
            (*enc).gop_size = 1 << 20; // key frames only where the input has them
            (*enc).max_b_frames = 0;
            let mut opts: *mut ff::AVDictionary = null_mut();
            let set = |d: &mut *mut ff::AVDictionary, k: &str, v: &str| {
                let (k, v) = (CString::new(k).unwrap(), CString::new(v).unwrap());
                ff::av_dict_set(d, k.as_ptr(), v.as_ptr(), 0);
            };
            set(&mut opts, "rc_mode", "VBR");
            set(&mut opts, "async_depth", "1");
            set(&mut opts, "profile", if self.out_codec == "hevc_vaapi" { "main" } else { "high" });
            let r = ff::avcodec_open2(enc, codec, &mut opts);
            ff::av_dict_free(&mut opts);
            if r < 0 {
                self.fatal(2, format!("no VA-API hardware encoder: {} would not open: {}", self.out_codec, err_text(r)));
            }
            self.enc = enc;
            self.out.note(&format!(
                "video track {}: {} {}x{} @{fps} fps, {} kbit/s",
                self.id,
                self.out_codec,
                (*enc).width,
                (*enc).height,
                self.bitrate / 1000
            ));
        }
    }

    unsafe fn encode(&mut self, pic: *mut ff::AVFrame) {
        unsafe {
            let r = ff::avcodec_send_frame(self.enc, pic);
            if r < 0 {
                self.out.note(&format!("video track {}: encode: {}", self.id, err_text(r)));
            }
            self.drain();
        }
    }

    unsafe fn drain(&mut self) {
        unsafe {
            loop {
                let r = ff::avcodec_receive_packet(self.enc, self.pkt);
                if r == ff::AVERROR(ff::EAGAIN) || r == ff::AVERROR_EOF {
                    break;
                }
                if r < 0 {
                    self.fatal(1, format!("encode: {}", err_text(r)));
                }
                let p = &*self.pkt;
                let data = std::slice::from_raw_parts(p.data, p.size as usize);
                self.out.packet(self.id, p.flags & ff::AV_PKT_FLAG_KEY != 0, p.pts.max(0) as u64, data);
                ff::av_packet_unref(self.pkt);
            }
        }
    }

    unsafe fn flush_encoder(&mut self) {
        unsafe {
            if self.enc.is_null() {
                return;
            }
            ff::avcodec_send_frame(self.enc, null());
            self.drain();
        }
    }
}

impl Drop for Video<'_> {
    fn drop(&mut self) {
        unsafe {
            ff::avcodec_free_context(&mut self.enc);
            ff::avcodec_free_context(&mut self.dec);
            if let Some(s) = self.scaler.take() {
                let mut g = s.graph;
                ff::avfilter_graph_free(&mut g);
            }
            ff::av_frame_free(&mut self.frame);
            ff::av_frame_free(&mut self.scaled);
            ff::av_packet_free(&mut self.pkt);
            ff::av_buffer_unref(&mut self.device);
        }
    }
}
