# Vendored crates

`rs-matter-dm` 0.5.1 (project-chip/rs-matter, Apache-2.0, see its LICENSE), used through `[patch.crates-io]` in
`../Cargo.toml`, unchanged apart from the files left out (`Cargo.lock`, `Cargo.toml.orig`, `.cargo_vcs_info.json`,
`.cargo-ok`: no build here reads them) and:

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
- `src/clusters/app/cam_av_stream.rs`: soft privacy modes (`PRIVACY` feature in `CLUSTER_VIDEO_AUDIO_SPEAKER_SNAPSHOT`):
  the `SoftRecordingPrivacyModeEnabled` and `SoftLivestreamPrivacyModeEnabled` attributes and
  `CameraAvStreamHooks::privacy_changed` (default: nothing).
- `src/clusters/app/push_av_stream.rs`: `PushAvError::Status(code)`: a hook can fail with a Push AV Stream Transport
  status code (`StatusCodeEnum`, e.g. 2 = InvalidTLSEndpoint), which the handler stamps on the response as
  `FAILURE` + cluster status (allocate, deallocate, modify, set status, manual trigger).
- `src/clusters/app/push_av_stream.rs`: transports allocated with an `ExpiryTime` are deallocated when it comes
  (`PushConnection::expires_at`, in the handler's `run` task), as the connectedhomeip cluster does (TC_PAVST_2_9).
- `src/clusters/app/push_av_stream.rs`: `FindTransport` without the Large Message quality (the cluster's own command
  list, `COMMANDS`). The spec marks it L, but the connectedhomeip cluster takes it over any session and
  TC_PAVST_2_8 expects NOT_FOUND from a second fabric over UDP.
- `src/clusters/app/push_av_stream.rs`: `PushAvError::InvalidCommand` and `AlreadyExists` (motion option checks,
  TC_PAVST_2_3).
- `src/clusters/app/push_av_stream.rs`: `UpdateMotionZoneOptions` (command 8, Matter 1.5.1, not in the IDL the
  clusters are generated from): its command metadata (`UPDATE_MOTION_ZONE_OPTIONS`, in `COMMANDS` and the cluster's
  command list), `PushAvStreamHandler::update_motion_zone_options` (checks as the connectedhomeip cluster, rewrites
  the stored options' `MotionZones` / `MotionSensitivity`) and `PushAvStreamHooks::on_update_motion_zones`. The
  connector routes the command to it (`../src/zones.rs`, `PushAvAdaptor`) (TC_PAVST_2_15).
- `src/clusters/app/push_av_stream.rs`: `PushAvStreamHooks::resolved_streams`: a connection that named its streams
  the old way (`VideoStreamID` / `AudioStreamID`, maybe null) is stored with the IDs the camera chose and with
  `VideoStreams` / `AudioStreams` lists ("video" / "audio"), as the connectedhomeip cluster (TC_PAVST_2_11).
- `src/clusters/app/zone_mgmt.rs`: `ZoneMgmtHandler::zones`, `triggers`, `current_sensitivity` and `restore`, so
  the connector can keep zones and triggers across restarts (`zones.json`).
- `src/clusters/acl.rs`: the unit tests' `AttrDetails` get `large_payload` (see below).

`rs-matter-dm-core` 0.5.1 and `rs-matter-im` 0.5.1, also through `[patch.crates-io]`, unchanged apart from:

- `rs-matter-dm-core` `src/attribute.rs`: `AttrDetails::large_payload`, whether the session of the read carries large
  messages (TCP).
- `rs-matter-im` `src/expand.rs` and `src/lib.rs`: `expand_read` takes it, from the exchange's
  `supports_large_payload()`; writes have `false`.

The TLS Certificate Management cluster (`../src/tls.rs`) reads it: certificates in `ProvisionedRootCertificates` and
`ProvisionedClientCertificates` only over a large-message session, IDs only otherwise, as the connectedhomeip cluster
(TC_TLSCERT_2_2, 2_9).
