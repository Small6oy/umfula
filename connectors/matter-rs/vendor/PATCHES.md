# Vendored crates

`rs-matter-dm` 0.5.1 (project-chip/rs-matter, Apache-2.0, see its LICENSE), used through `[patch.crates-io]` in
`../Cargo.toml`, unchanged apart from:

- `src/clusters/app/cam_av_stream.rs`: snapshots. `CameraAvStreamHooks::capture_snapshot` (a JPEG of the camera now;
  default: fails), snapshot stream state, the `SnapshotCapabilities` and `AllocatedSnapshotStreams` attributes, the
  `SnapshotStreamAllocate` / `Modify` / `Deallocate` and `CaptureSnapshot` commands, and the cluster constants
  `CLUSTER_VIDEO_SNAPSHOT` and `CLUSTER_VIDEO_AUDIO_SNAPSHOT`. Snapshots are 640 wide at most (`SNAPSHOT_MAX_WIDTH`):
  a picture goes to the controller in one Matter message, and the matter.js Matter Server takes about 64 KB.
- `src/clusters/app/cam_av_stream.rs`: audio streams. `AudioStreamAllocate` / `Deallocate` (checked against
  `MicrophoneCapabilities`; an allocation equal to an existing one gets its ID). The matter.js Matter Server needs an
  audio stream before it carries talkback.
- `src/clusters/app/cam_av_stream.rs`: speaker (two-way talk). `CameraAvStreamConfig::speaker_capabilities` and
  `two_way_talk`, the `SpeakerCapabilities`, `TwoWayTalkSupport`, `SpeakerMuted`, `SpeakerVolumeLevel` (0-100),
  `SpeakerMaxLevel` and `SpeakerMinLevel` attributes, `CameraAvStreamHooks::speaker_changed` (default: nothing), and
  the cluster constant `CLUSTER_VIDEO_AUDIO_SPEAKER_SNAPSHOT`.
