# ObsLite macOS Port — Product Requirements Document (PRD)

## 1. Overview & Goal

Port [ObsLite](https://github.com/25Dark25/ObsLite) (MIT license, upstream `v0.9.6`, Rust + `eframe`/`egui`) to macOS while preserving full compatibility with existing Windows and Linux builds.

**End goal:** Install `ObsLite-<version>-macos-x86_64.dmg` on macOS Sonoma 14 (Intel MacBook Pro), open **Obs Lite.app**, press **Start Recording** (or a global hotkey), and produce a valid, playable MP4 (`H.264` + `AAC-LC`, 48 kHz stereo) containing screen video, desktop audio, and microphone audio — with no third-party audio drivers (no BlackHole) and no bundled external runtimes (no GStreamer/FFmpeg).

## 2. Non-Goals

- Streaming (RTMP/SRT/WebRTC), multi-scene compositing, plugins, or browser sources (out of scope for ObsLite on all platforms).
- Support for macOS versions older than macOS 13 Ventura (ScreenCaptureKit audio capture requires macOS 13.0+).
- Apple Developer Program signing / notarization (no Apple Developer account; ad-hoc signing `codesign -s -` is used).
- Refactoring ObsLite's shared UI (`src/app.rs`) or media engine (`src/media.rs`, `src/mp4.rs`) beyond minimal `#[cfg]` gating where Windows-only guards should also apply to macOS.
- Automatic in-app self-update installer on macOS (Windows MSI updater stays Windows-only).
- Universal binary (`x86_64` + `arm64` via `lipo`) is optional and deferred until the `x86_64-apple-darwin` build passes every phase.

## 3. Target Users & Environment

- **Primary validation target:** MacBook Pro 2020, Intel Core i5-1038NG7 (`x86_64-apple-darwin`), 16 GB RAM, Retina display (2x HiDPI), macOS Sonoma 14.8.9, ad-hoc signed `.app` packaged in `.dmg`.
- **Supported macOS versions:** macOS 13.0 (Ventura) or newer; primary development and testing on macOS 14 (Sonoma).
- **Architecture:** `x86_64-apple-darwin` first; `aarch64-apple-darwin` (Apple Silicon) uses identical Apple frameworks (`ScreenCaptureKit`, `VideoToolbox`, `AVFoundation`, `AudioToolbox`) and can be built as a universal binary once `x86_64` is verified.

## 4. Feature Parity Table

Ordered strictly by implementation priority:

| Priority | Feature | Windows (`src/win/`) | Linux (`src/linux/`) | macOS Target (`src/macos/`) | Target Phase |
|---:|---|---|---|---|---|
| 1 | Display capture to MP4 (H.264, native/scaled resolution, FPS, quality, cursor toggle, preview, screenshot) | WGC + DXGI Duplication + MF H.264 | ScreenCast Portal + PipeWire + GStreamer | ScreenCaptureKit (`SCStream`) + VideoToolbox (`VTCompressionSession`) + `shiguredo_mp4` | Phase 1 |
| 2 | Desktop audio + microphone mixed via existing `audio::Mixer` / limiter / RNNoise | WASAPI loopback + WASAPI capture + MF AAC | PulseAudio/PipeWire monitor + mic via GStreamer | ScreenCaptureKit system audio + AVFoundation mic + AudioToolbox AAC-LC (`AudioConverter`) | Phase 2 |
| 3 | Pause / resume recording (time omitted from MP4, replay unaffected) | Shared `media::Outputs` + forced keyframe | Shared `media::Outputs` + forced keyframe | Shared `media::Outputs` + VideoToolbox `kVTEncodeFrameOptionKey_ForceKeyFrame` | Phase 3 |
| 4 | Global hotkeys (record, pause, screenshot, mute mic, replay, save replay) | `global-hotkey` (`RegisterHotKey`) | GlobalShortcuts portal | `global-hotkey` (Carbon `RegisterEventHotKey`, no Accessibility permission required) | Phase 3 |
| 5 | System tray / menu bar icon & menu | `tray-icon` (Win32) | `tray-icon` (StatusNotifierItem) | `tray-icon` (`NSStatusItem` on macOS menu bar) | Phase 3 |
| 6 | Window capture & region crop | WGC window + D3D11 crop/scale | Portal window + GStreamer crop | ScreenCaptureKit `SCWindow` filter + pixel/point-aware `sourceRect` / CPU crop | Phase 4 |
| 7 | Webcam overlay (live preview + recorded PiP + drag/resize) | Media Foundation SourceReader | Camera portal + PipeWire | AVFoundation (`AVCaptureSession` + `AVCaptureVideoDataOutput`) | Phase 4 |
| 8 | Replay buffer (in-memory ring saved to MP4 on demand) | Shared `media::Outputs` (`Ring`) | Shared `media::Outputs` (`Ring`) | Shared `media::Outputs` (`Ring`) — works automatically via `media::Packet` + `media::Muxer` | Phase 4 |
| 9 | Crash-safe fragmented MP4 + startup repair | MF fMP4 + shared `src/mp4.rs` | GStreamer `mp4mux` fMP4 + shared `src/mp4.rs` | `shiguredo_mp4` (`Fmp4SegmentMuxer`) + `File::try_lock` + shared `src/mp4.rs` (`defragment` & `repair`) | Phase 1 / Phase 4 |
| 10 | Hide Obs Lite from its own capture | `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)` | Not supported (Wayland) | `NSWindow.setSharingType(NSWindowSharingType::None)` + SCK window exclusion | Phase 4 |
| 11 | Per-application audio capture (+ exclude app from desktop audio) | WASAPI process loopback | Not supported | ScreenCaptureKit `SCContentFilter` (`includingApplications` / `excludingApplications`) | Phase 4 |
| — | Packaging & distribution | MSI (WiX) + portable `.exe` | Flatpak | `Obs Lite.app` bundle (`Info.plist`, `.icns`, ad-hoc `codesign`) inside `.dmg` | Phase 5 |
| — | Self-updater | GitHub Releases + MSI | Not supported | Not supported (documented limitation) | Out of scope |

## 5. Notable Upstream Differences Found During Audit

The prompt referenced ObsLite `0.6.0`, whereas upstream `main` (`38a8c7c`) is **`0.9.6`** (`edition = "2024"`, `rust-version = "1.95"`). Important additions already present in `0.9.6`:

- `src/mp4.rs`: Pure-Rust in-place fragmented MP4 defragmenter (`mp4::defragment`) and crash-recovery tool (`mp4::repair`) with 15+ unit tests.
- `src/tray.rs`: Shared tray abstraction using `tray-icon`.
- `src/i18n.rs`: 11 languages, enforced by an automated test (`every_table_translates_every_text_with_the_same_holes`) that scans every `tr!(...)` across all `src/**/*.rs` files.
- `src/capture.rs`: Shared `downscale`, `bgra_to_rgba`, `crop_rgba`, `write_png`, `recorded_area`.

## 6. Success Criteria

1. `Obs Lite.app` installed from the generated `.dmg` launches cleanly on macOS 14 (`x86_64`) without crashing on TCC permission prompts.
2. Recording via UI button and via global hotkey produces a valid MP4 (`H.264` + `AAC-LC`, 48 kHz stereo) playable in QuickTime Player and VLC, with accurate audio/video sync across normal recording and pause/resume.
3. All macOS unit tests (`cargo test --locked`) and `cargo clippy --locked --all-targets -- -D warnings` pass cleanly.
4. Windows and Linux builds remain intact (verified via `#[cfg(target_os = "macos")]` isolation and target checks / CI workflow compatibility, with anything unverifiable locally explicitly noted).
5. All documentation in `docs/macos/`, `README.md`, and `CHANGELOG.md` is complete and accurate, and Hilmy has confirmed the final test checklist.
