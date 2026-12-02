# Vendored crates

`rs-matter-dm` 0.5.1 (project-chip/rs-matter, Apache-2.0, see its LICENSE), used through `[patch.crates-io]` in
`../Cargo.toml`, unchanged apart from:

- `src/clusters/app/cam_av_stream.rs`: snapshots. `CameraAvStreamHooks::capture_snapshot` (a JPEG of the camera now;
  default: fails), snapshot stream state, the `SnapshotCapabilities` and `AllocatedSnapshotStreams` attributes, the
  `SnapshotStreamAllocate` / `Modify` / `Deallocate` and `CaptureSnapshot` commands, and the cluster constants
  `CLUSTER_VIDEO_SNAPSHOT` and `CLUSTER_VIDEO_AUDIO_SNAPSHOT`. Snapshots are 640 wide at most (`SNAPSHOT_MAX_WIDTH`):
  a picture goes to the controller in one Matter message, and the matter.js Matter Server takes about 64 KB.
