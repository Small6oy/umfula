# Vendored crates

`cros-libva` 0.0.7 and `cros-codecs` 0.0.5 (ChromiumOS, BSD-3-Clause, see each LICENSE), unchanged apart from the
patches below. 0.0.5 is the last `cros-codecs` that decodes into plain VA-API surfaces: later releases allocate
frames through GBM, which needs Mesa at run time. Test data, examples and benches were left out, and so were the upstream projects' own files that no build here reads
(CI, GitHub and lint settings, contributing guides, `Cargo.lock`, `Cargo.toml.orig`, `.cargo_vcs_info.json`, and
`cros-libva`'s `bindgen.sh` / `libva-wrapper.h`, which only regenerate `src/bindings`).

## cros-libva

- `Display::handle()` and `Context::id()` are public, and `mod bindings` is `pub mod bindings`: umfula-conv calls
  libva directly on the same display for scaling (video processing) and the H.265 encoder's packed headers.

## cros-codecs

- `Cargo.toml`: `cros-libva` from `../cros-libva`; the example and bench entries are gone.
- `backend/vaapi/decoder.rs`: `VaapiDecodedHandle::surface()` is public, so a decoded picture can be scaled on the
  GPU without a copy through the CPU.
- `RateControl::VariableBitrate { target, max }` (VA_RC_VBR, `target_percentage` = target / max).
- `encoder::h264::EncoderConfig::video_signal` and `SpsBuilder::video_signal`: the H.264 encoder writes the colour
  range and description into its SPS, so a full-range camera stays full range.
- `encoder/stateless/predictor.rs` and `h264/predictor.rs`: a forced key frame is an IDR that starts a new sequence
  (with SPS and PPS), not a plain I frame; `idr_pic_id` alternates so back-to-back IDRs differ.
- Mesa (AMD) H.264 encoding: its encoder returns the slice data without a slice header, so the application supplies it as
  a packed slice header (FFmpeg does the same). `codec/h264/synthesizer.rs`: `synthesize_slice_header()` writes the NAL
  header and slice header of an I or P slice (frame pictures, POC type 0, no weighted prediction) and returns its length
  in bits, unaligned; `codec/h264/nalu_writer.rs`: `NaluWriter::flush()`. `backend/vaapi/encoder.rs`: `VaapiBackend` asks
  for `VAConfigAttribEncPackedHeaders` = slice, and sets `packed_slice_header`, only for an H.264 profile on a driver whose
  vendor string contains "Mesa" that advertises it (Intel's driver writes the header itself and is left as it was).
  `encoder/stateless/h264/vaapi.rs`: the header is rendered with `vaRenderPicture` after the picture's parameter buffers
  (before them Mesa hangs on the second picture) and its buffers are destroyed on every path, errors included; the start-code
  padding hack is skipped then.
- `encoder/stateless/h264/predictor.rs`: the PPS's initial QP is 26 (was the middle of the QP range, 30) unless the rate
  control is constant quality. Mesa's rate control starts at 26 and the slice header says "initial QP + 0": with 30 every
  macroblock was decoded 4 steps off (flat colours too bright, 19 dB PSNR instead of 40).
