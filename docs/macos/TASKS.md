# ObsLite macOS Port — Tasks & Progress

**Next step:** Hilmy tests Phase 1 (`--selftest` and GUI display recording) and confirms a valid, playable video-only MP4, then we begin **Phase 2** (Desktop Audio + Microphone + AudioToolbox AAC-LC + A/V sync).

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

- [x] Add `[target.'cfg(target_os = "macos")'.dependencies]` in `Cargo.toml` (`objc2`, `objc2-screen-capture-kit`, `objc2-video-toolbox`, `objc2-core-media`, `objc2-core-video`, `objc2-core-graphics`, `objc2-core-foundation`, `objc2-app-kit`, `objc2-foundation`, `block2`, `dispatch2`, `shiguredo_mp4`, `libc`, `raw-window-handle`, `tray-icon`) — `compiles`
- [x] Wire `#[cfg(target_os = "macos")] mod macos; use macos as platform;` in `src/main.rs` and minimal `#[cfg]` gate in `src/app.rs` for display listing — `compiles`
- [x] Implement `src/macos/sys.rs` (CPU time, local time, locale, CJK font lookup, Finder open/reveal, notifications, `NSWindow` handle) — `compiles`
- [x] Implement stub `src/macos/audio.rs`, `src/macos/camera.rs`, `src/macos/hotkeys.rs` so the app compiles and runs end-to-end — `compiles`
- [x] Implement `src/macos/capture.rs` display enumeration (main display first, Retina pixel-aware) and ScreenCaptureKit `SCStream` display capture + preview + PNG snapshot — `compiles`
- [x] Implement `src/macos/encoder.rs` VideoToolbox H.264 encoder + `video-frames` CFR producer + `shiguredo_mp4` fMP4 `Muxer` + `mp4::defragment` — `compiles`
- [x] Add automated unit tests (fMP4 mux -> `mp4::defragment`, `sys::local_time`, VideoToolbox synthetic frame encode) and pass `cargo test` (129 passed) + `cargo clippy` — `compiles`
- [ ] Verify `--selftest` and UI recording produce a valid, playable video-only MP4 (confirmed by Hilmy) — `todo`

---

## Phase 2 — Audio (Desktop + Microphone) & A/V Sync

- [ ] Implement AudioToolbox AAC-LC (`AudioConverter`, 48 kHz stereo, 192 kbps) in `src/macos/encoder.rs` + wire `mp4a` track into `shiguredo_mp4` muxer — `todo`
- [ ] Implement desktop audio capture via ScreenCaptureKit audio-only `SCStream` (`InputKind::System`, `excludesCurrentProcessAudio = true`) in `src/macos/audio.rs` — `todo`
- [ ] Implement microphone listing & capture via AVFoundation (`AVCaptureSession` + `AVCaptureAudioDataOutput`, 48 kHz stereo `f32`) in `src/macos/audio.rs` — `todo`
- [ ] Verify audio meters, RNNoise mic denoise, limiter, and A/V sync in `--selftest` and UI recording (confirmed by Hilmy) — `todo`

---

## Phase 3 — Hotkeys, Tray, Pause/Resume & Settings Integration

- [ ] Implement `src/macos/hotkeys.rs` using `global-hotkey` (Carbon `RegisterEventHotKey`) + unit tests — `todo`
- [ ] Verify/tune `src/tray.rs` (`NSStatusItem` menu bar icon, state colors, menu actions, minimize-to-tray behavior) on macOS — `todo`
- [ ] Verify Pause / Resume with VideoToolbox `kVTEncodeFrameOptionKey_ForceKeyFrame` (file duration excludes pause, clean A/V continuity) — `todo`
- [ ] Verify Settings integration (FPS, resolution 720p/1080p/Native, quality, output folder picker `rfd`, language switching, notifications) — `todo`
- [ ] Hilmy confirms Phase 3 checklist — `todo`

---

## Phase 4 — Remaining Features (Priority Order, One at a Time)

- [ ] **Window capture & region crop** (`SCWindow` enumeration, `window_open`, Retina point/pixel-safe region crop & window resize handling) — `todo`
- [ ] **Webcam overlay** (`src/macos/camera.rs` via AVFoundation `AVCaptureSession` + `AVCaptureVideoDataOutput`, live preview & PiP compositing in `encoder.rs`) — `todo`
- [ ] **Replay buffer** (verify shared `media::Outputs` ring buffer save via UI, tray, hotkey, and `--selftest replay`) — `todo`
- [ ] **Crash-safe fragmented MP4 recovery** (verify `kill -9` mid-recording -> relaunch repairs file via `src/mp4.rs`) — `todo`
- [ ] **Hide Obs Lite from its own capture** (`NSWindow.setSharingType(None)` + SCK `excludingWindows`) — `todo`
- [ ] **Per-application audio capture** (`list_audio_apps`, `InputKind::Application(pid)`, `InputKind::SystemExcept(pid)` via ScreenCaptureKit `SCContentFilter`) — `todo`
- [ ] Hilmy confirms Phase 4 features — `todo`

---

## Phase 5 — Packaging (.app, Info.plist, Ad-Hoc Sign, .dmg) & Final Verification

- [ ] Generate macOS `.icns` icon from `build.rs` / icon renderer — `todo`
- [ ] Create `scripts/build-macos.sh` (release build, `Obs Lite.app` bundle, `Info.plist` with usage descriptions, ad-hoc `codesign`, `hdiutil` `.dmg`) — `todo`
- [ ] Update `README.md` (macOS section), `CHANGELOG.md`, and all `docs/macos/*.md` docs — `todo`
- [ ] Verify Windows & Linux build compatibility (check `cargo check` / `deny.toml` / CI workflow; document anything not runnable locally) — `todo`
- [ ] Hilmy installs `.dmg`, launches `Obs Lite.app`, grants permissions, and confirms full final checklist — `todo`
