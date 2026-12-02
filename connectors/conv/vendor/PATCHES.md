# Vendored crates

`cros-libva` 0.0.7 and `cros-codecs` 0.0.5 (ChromiumOS, BSD-3-Clause, see each LICENSE), unchanged apart from the
patches below. 0.0.5 is the last `cros-codecs` that decodes into plain VA-API surfaces: later releases allocate
frames through GBM, which needs Mesa at run time. Test data, examples and benches were left out.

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
