# ObsLite macOS Port — Tasks & Progress

**Next step:** Hilmy tests Phase 4 features (Window capture & region crop, Webcam overlay, Replay buffer, Crash-safe fMP4 recovery, Hide from capture, Per-app audio) and confirms, then we begin **Phase 5** (Packaging: `.app` bundle, `Info.plist`, `.icns`, ad-hoc `codesign`, `.dmg`, `README.md` & `CHANGELOG.md`).

## Status Legend

- `todo` — Not started
- `written` — Code/doc written, not yet compiled
- `compiles` — Builds cleanly (`cargo check` / `cargo build` / `cargo test` / `clippy`), not yet manually confirmed by Hilmy
- `tested` — Manually verified and confirmed by Hilmy on macOS 14 (`x86_64`)

---

## Phase 0 — Audit & Planning

- [x] Verify local macOS environment (`x86_64`, macOS 14.8.9, Intel i5-1038NG7, Xcode CLT, SDK 15.2, install Rust toolchain) — `tested`
- [x] Clone upstream `25Dark25/ObsLite` (`v0.9.6`, `38a8c7c`) and create `macos-port` branch — `tested`
- [x] Audit `Cargo.toml`, `build.rs`, `README.md`, `docs/TESTING.md`, `deny.toml`, `about.toml`, and all shared `src/*.rs` files — `tested`
- [x] Evaluate macOS crates (`objc2-*`, `screencapturekit`, `cidre`, `shiguredo_mp4`, `muxide`, `tray-icon`, `global-hotkey`) — `tested`
- [x] Write `docs/macos/PRD.md`, `ARCHITECTURE.md`, `DECISIONS.md`, `TASKS.md`, `TESTING.md`, `PACKAGING.md`, `KNOWN_LIMITATIONS.md` — `tested`
- [x] Hilmy reviews and approves Phase 0 plan — `tested`

---

## Phase 1 — Display Capture to MP4 (Video Only)

- [x] Add `[target.'cfg(target_os = "macos")'.dependencies]` in `Cargo.toml` — `tested`
- [x] Wire `#[cfg(target_os = "macos")] mod macos; use macos as platform;` in `src/main.rs` and minimal `#[cfg]` gate in `src/app.rs` for display listing — `tested`
- [x] Implement `src/macos/sys.rs` (CPU time, local time, locale, CJK font lookup, Finder open/reveal, notifications, `NSWindow` handle) — `tested`
- [x] Implement stub `src/macos/audio.rs`, `src/macos/camera.rs`, `src/macos/hotkeys.rs` — `tested`
- [x] Implement `src/macos/capture.rs` display enumeration (main display first, Retina pixel-aware) and ScreenCaptureKit `SCStream` display capture + preview + PNG snapshot — `tested`
- [x] Implement `src/macos/encoder.rs` VideoToolbox H.264 encoder + `video-frames` CFR producer + `shiguredo_mp4` fMP4 `Muxer` + `mp4::defragment` — `tested`
- [x] Add automated unit tests and pass `cargo test` + `cargo clippy` — `tested`
- [x] Verify `--selftest` and UI recording produce a valid, playable video-only MP4 (confirmed by Hilmy) — `tested`

---

## Phase 2 — Audio (Desktop + Microphone) & A/V Sync

- [x] Implement AudioToolbox AAC-LC (`AudioConverter`, 48 kHz stereo, 192 kbps) in `src/macos/encoder.rs` + wire `mp4a` track into `shiguredo_mp4` muxer + unit test — `tested`
- [x] Implement desktop audio capture via ScreenCaptureKit audio-only `SCStream` (`InputKind::System`, `excludesCurrentProcessAudio = true`) in `src/macos/audio.rs` — `tested`
- [x] Implement microphone listing & capture via AVFoundation (`AVCaptureSession` + `AVCaptureAudioDataOutput`, native mono/any-rate -> 48 kHz stereo `f32`) in `src/macos/audio.rs` — `tested`
- [x] Verify audio meters, RNNoise mic denoise, limiter, and A/V sync in `--selftest` and UI recording (confirmed by Hilmy) — `tested`

---

## Phase 3 — Hotkeys, Tray, Pause/Resume & Settings Integration

- [x] Implement `src/macos/hotkeys.rs` using `global-hotkey` (Carbon `RegisterEventHotKey`) + unit tests — `tested`
- [x] Tune `src/tray.rs` (`with_menu_on_left_click` on macOS) and implement `set_taskbar_button` (`NSApplicationActivationPolicy`) in `src/macos/sys.rs` — `tested`
- [x] Add automated Pause / Resume test with VideoToolbox forced keyframe (`pause_and_resume_omits_paused_duration_in_mp4`, plus `MaxFrameDelayCount = 0`) — `tested`
- [x] Hilmy confirms Phase 3 checklist (hotkeys, menu bar tray, pause/resume, Settings) — `tested`

---

## Phase 4 — Remaining Features (Priority Order)

- [x] **Window capture & region crop** (`SCWindow` enumeration, `window_open`, `initWithDesktopIndependentWindow`, Retina scale factor, region crop) — `compiles`
- [x] **Webcam overlay** (`src/macos/camera.rs` via AVFoundation `AVCaptureSession` + `AVCaptureVideoDataOutput`, live preview & PiP compositing in `encoder.rs`) — `compiles`
- [x] **Replay buffer** (shared `media::Outputs` ring buffer + automated test `replay_buffer_saves_valid_mp4_from_ring`) — `compiles`
- [x] **Crash-safe fragmented MP4 recovery** (`shiguredo_mp4` fMP4 + `File::try_lock` + `src/mp4.rs` + automated test `truncated_fmp4_is_repaired_by_shared_mp4_repair`) — `compiles`
- [x] **Hide Obs Lite from its own capture** (`NSWindow.setSharingType(None)` in `src/macos/sys.rs`) — `compiles`
- [x] **Per-application audio capture** (`list_audio_apps`, `InputKind::Application(pid)`, `InputKind::SystemExcept(pid)` via ScreenCaptureKit `SCContentFilter`) — `compiles`
- [ ] Hilmy confirms Phase 4 features — `todo`

---

## Phase 5 — Packaging (.app, Info.plist, Ad-Hoc Sign, .dmg) & Final Verification

- [ ] Generate macOS `.icns` icon from `build.rs` / icon renderer — `todo`
- [ ] Create `scripts/build-macos.sh` (release build, `Obs Lite.app` bundle, `Info.plist` with usage descriptions, ad-hoc `codesign`, `hdiutil` `.dmg`) — `todo`
- [ ] Update `README.md` (macOS section), `CHANGELOG.md`, and all `docs/macos/*.md` docs — `todo`
- [ ] Verify Windows & Linux build compatibility (check `cargo check` / `deny.toml` / CI workflow; document anything not runnable locally) — `todo`
- [ ] Hilmy installs `.dmg`, launches `Obs Lite.app`, grants permissions, and confirms full final checklist — `todo`
