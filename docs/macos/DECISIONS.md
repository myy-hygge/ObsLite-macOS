# ObsLite macOS Port — Technical Decisions

Every non-trivial technical choice lists at least two evaluated options, trade-offs, and why the selected option best serves the goal (a working, ad-hoc signed `.dmg` on macOS 14 `x86_64` without breaking Windows or Linux).

---

## D1. Apple Framework Bindings: `objc2-*` vs `screencapturekit` vs `cidre`

**Options considered:**
1. **`objc2` ecosystem (`objc2` 0.6.5 + `objc2-screen-capture-kit`, `objc2-video-toolbox`, `objc2-core-media`, `objc2-core-video`, `objc2-audio-toolbox`, `objc2-av-foundation`, `objc2-app-kit`, `objc2-foundation` 0.3.2 + `block2` 0.6.2 + `dispatch2` 0.3.1)**
   - *Pros:* 100% pure Rust (zero Swift, zero Objective-C source files). Already present in ObsLite's `Cargo.lock` (`objc2 0.6.5`, `objc2-app-kit 0.3.2`, `objc2-foundation 0.3.2`, `objc2-core-graphics 0.3.2`, `block2 0.6.2`, `dispatch2 0.3.1` via `eframe`/`winit`/`rfd`). All crates are dual/tri-licensed `Zlib OR Apache-2.0 OR MIT` (already allowed in `deny.toml` and `about.toml`). Covers *every* needed framework uniformly. Actively maintained by `madsmtm`.
   - *Cons:* Thin unsafe FFI wrappers — slightly more boilerplate than a high-level wrapper.
2. **`screencapturekit` (`12.0.1`, `doom-fish/screencapturekit-rs`)**
   - *Pros:* High-level ergonomic Rust API for ScreenCaptureKit, actively maintained.
   - *Cons:* Internally compiles a **Swift bridge** (`swift-bridge/Package.swift`) in `build.rs` via `swiftc`. Violates the pure-Rust constraint ("do not add Swift or Objective-C unless a needed API has no usable Rust binding"), complicates cross-SDK builds, and still leaves VideoToolbox, AudioToolbox, AVFoundation, and AppKit uncovered.
3. **`cidre` (`0.30.1`)**
   - *Pros:* Broad ergonomic Apple framework coverage.
   - *Cons:* Includes its own Objective-C/C shim build (`pomace/`), smaller community than `objc2`, does not share types with `eframe`/`winit`'s `objc2`, and frequently ships breaking minor releases.

**Decision:** Use the **`objc2` 0.6 / `objc2-*` 0.3.2** ecosystem. It stays 100% Rust, adds zero Swift/Obj-C build complexity, shares the exact `objc2` graph already locked in `Cargo.lock`, and satisfies `deny.toml` license checks.

---

## D2. MP4 Muxer & Crash-Safe Fragmented MP4: `shiguredo_mp4` vs `AVAssetWriter` vs GStreamer vs `muxide`

ObsLite's shared `src/media.rs` requires a `media::Muxer` implementation that accepts **already-encoded `media::Packet`s** (H.264 + AAC) so that:
- `media::Outputs` can pause/resume seamlessly without touching the encoder,
- `media::Ring` (replay buffer) can keep encoded packets in RAM and mux them on demand (`Replay::save`), and
- recordings are written as **fragmented MP4** so `src/mp4.rs` (`defragment()` on normal stop, `repair()` after a crash) works identically to Windows and Linux.

**Options considered:**
1. **`shiguredo_mp4` (`2026.5.0`, pure Rust, `Fmp4SegmentMuxer`)**
   - *Pros:* **Zero dependencies**, `Apache-2.0` license (already in `deny.toml`/`about.toml`), `edition = "2024"`, `rust-version = "1.93"` (compatible with ObsLite's `1.95`), actively maintained (`2026-11-25`). Supports both regular MP4 and fragmented MP4 (`Fmp4SegmentMuxer`) with `avc1` (AVCC H.264 — exact output of VideoToolbox) and `mp4a` (raw AAC-LC — exact output of AudioToolbox). Outputs standard ISO BMFF `ftyp` + `moov` (`mvex`/`trex`) + `moof`/`mdat` fragments compatible with ObsLite's `src/mp4.rs`! Zero bundled runtime libraries.
   - *Cons:* Low-level segment API — we write ~150 lines of glue to buffer ~500 ms of packets per fragment and flush `moof` + `mdat` to a locked `std::fs::File`.
2. **`AVAssetWriter` (AVFoundation)**
   - *Pros:* Built into macOS, supports fragmented MP4 (`movieFragmentInterval`).
   - *Cons:* Does not cleanly fit `media::Muxer` for raw packet-level writing without reconstructing `CMSampleBuffer` + `CMFormatDescription` for every packet; requires `AVAssetWriterInput.expectsMediaDataInRealTime` juggling; `Replay::save` from a background thread with pre-encoded packets is awkward; harder to unit-test without hardware/OS session state.
3. **GStreamer (`gstreamer` / `mp4mux`, same as Linux)**
   - *Pros:* Reuses Linux `src/linux/encoder.rs` patterns.
   - *Cons:* GStreamer is not installed on macOS by default (not present on Hilmy's Mac). Packaging a standalone `.dmg` would require bundling 50–100 MB of GStreamer `.dylib`s and plugins, fixing `@rpath` / `install_name_tool` paths, and maintaining LGPL/GPL plugin licensing — defeating ObsLite's "lightweight ~5 MB recorder" philosophy.
4. **`muxide` (`0.5.0`) / `mp4` (`0.14.0`)**
   - *Pros:* Pure Rust.
   - *Cons:* `mp4` is unmaintained since 2023 and lacks fMP4 writing. `muxide` expects H.264 Annex B + AAC ADTS (requiring extra bitstream repacking from VideoToolbox AVCC + AudioToolbox raw AAC) and pulls extra dependencies (`anyhow`, `serde`).

**Decision:** Use **`shiguredo_mp4`** (`Fmp4SegmentMuxer`) implementing `media::Muxer`, paired with ObsLite's existing `src/mp4.rs` (`defragment` + `repair`) and `File::try_lock()`. This gives crash-safe fMP4, replay buffer support, zero external runtimes, tiny binary size, and fast pure-Rust unit tests.

---

## D3. Video Capture & Encoding: ScreenCaptureKit + VideoToolbox

**Options considered:**
1. **ScreenCaptureKit (`SCStream`) + VideoToolbox (`VTCompressionSession`)**
   - *Pros:* Official Apple capture API on macOS 13+ (replaces deprecated `CGDisplayStream`). Captures displays and individual windows with cursor toggle and window exclusion. `VTCompressionSession` uses Intel Quick Sync hardware H.264 on Hilmy's i5-1038NG7 (and Media Engine on Apple Silicon) with automatic software fallback, supports `AllowFrameReordering = false` (no B-frames, matching ObsLite's timing model), `MaxKeyFrameInterval = fps * 2`, and `kVTEncodeFrameOptionKey_ForceKeyFrame` for instant recording start/resume. Outputs AVCC NALUs directly to `media::Packet`.
   - *Cons:* Requires Screen Recording TCC permission (macOS 13+).
2. **`AVCaptureScreenInput` + `AVAssetWriter`**
   - *Pros:* Older API.
   - *Cons:* Deprecated/legacy, cannot capture individual windows cleanly, cannot capture desktop audio, hides encoded packets from `media::Outputs`.
3. **ScreenCaptureKit `SCRecordingOutput` (macOS 15+)**
   - *Pros:* Minimal code.
   - *Cons:* Requires macOS 15 Sequoia (won't run on Hilmy's macOS 14 Sonoma!) and does not expose packets for pause/resume, replay buffer, webcam overlay, or custom mixer.

**Decision:** **ScreenCaptureKit (`SCStream`)** for capture + **VideoToolbox (`VTCompressionSession`)** for H.264 encoding, driven by a dedicated `video-frames` CFR producer thread (mirroring `src/linux/encoder.rs` and `src/win/encoder.rs`).

---

## D4. Desktop Audio & Per-App Audio: ScreenCaptureKit vs CoreAudio Process Tap vs Virtual Audio Driver

**Options considered:**
1. **ScreenCaptureKit audio-only `SCStream` (`capturesAudio = true`, `excludesCurrentProcessAudio = true`)**
   - *Pros:* Works on macOS 13+ (including Sonoma 14.8.9). Requires **zero third-party drivers** (no BlackHole). Natively supports all three ObsLite `InputKind` variants:
     - `InputKind::System`: display filter excluding nothing
     - `InputKind::SystemExcept(pid)`: `initWithDisplay:excludingApplications:exceptingWindows:`
     - `InputKind::Application(pid)`: `initWithDisplay:includingApplications:exceptingWindows:`
     Delivers 48 kHz stereo `f32` PCM natively (`sampleRate = 48000`, `channelCount = 2`).
   - *Cons:* Shares the Screen Recording TCC permission and triggers the macOS menu bar capture indicator while active. Captures the system mix as a whole rather than selectable per-output-device loopback (macOS has no per-output loopback endpoint API like Windows WASAPI).
2. **CoreAudio Process Tap (`AudioHardwareCreateProcessTap`, macOS 14.2+)**
   - *Pros:* Uses the separate "System Audio Recording Only" permission instead of Screen Recording.
   - *Cons:* macOS 14.2+ only (drops macOS 13 and 14.0–14.1), much more complex CoreAudio aggregate-device setup, sparse Rust examples.
3. **BlackHole / Virtual Audio Device**
   - *Pros:* Works on older macOS.
   - *Cons:* Terrible UX — forces users to install a third-party kernel/HAL audio driver and manually build a Multi-Output Device in Audio MIDI Setup.

**Decision:** Use **ScreenCaptureKit audio-only `SCStream`** for `System`, `SystemExcept(pid)`, and `Application(pid)`. Document that desktop audio captures the system mix (single "System Audio" entry; macOS doesn't expose per-output loopback endpoints like WASAPI) and shares the Screen Recording permission.

---

## D5. Microphone & Webcam Capture: AVFoundation (`AVCaptureSession`) vs CoreAudio HAL / `cpal`

**Options considered:**
1. **AVFoundation (`AVCaptureSession` + `AVCaptureAudioDataOutput` / `AVCaptureVideoDataOutput` via `objc2-av-foundation`)**
   - *Pros:* One unified Apple framework for both microphone and webcam. Clean device enumeration (`AVCaptureDeviceDiscoverySession` with `uniqueID` and `localizedName`). Built-in format conversion: `AVCaptureAudioDataOutput` can output 48 kHz stereo `f32` interleaved PCM directly; `AVCaptureVideoDataOutput` outputs `kCVPixelFormatType_32BGRA` directly (matching `CameraFrame.bgra`!). Explicit TCC permission APIs (`authorizationStatusForMediaType` / `requestAccessForMediaType`). Zero extra crates beyond `objc2-av-foundation`.
   - *Cons:* Needs `NSMicrophoneUsageDescription` and `NSCameraUsageDescription` in `Info.plist` (required for *any* macOS audio/video capture API anyway).
2. **`cpal` (microphone) + `nokhwa` (webcam)**
   - *Pros:* Cross-platform wrappers.
   - *Cons:* Adds heavy transitive dependencies, `nokhwa` has historical macOS maintenance/build issues, and `cpal` still requires resampling/channel-converting arbitrary CoreAudio device sample rates (e.g. 44.1 kHz mono mic -> 48 kHz stereo).

**Decision:** Use **AVFoundation (`AVCaptureSession`)** via `objc2-av-foundation` for both microphone (Phase 2) and webcam (Phase 4).

---

## D6. Audio Encoding: AudioToolbox (`AudioConverter`) vs Pure-Rust / Software AAC

**Options considered:**
1. **AudioToolbox (`AudioConverterNew` / `AudioConverterFillComplexBuffer`, `kAudioFormatMPEG4AAC`)**
   - *Pros:* Built into macOS (Apple's industry-reference AAC-LC encoder), zero binary bloat, low CPU, 192 kbps 48 kHz stereo raw AAC access units (1024 samples) matching `AudioSpecificConfig = [0x11, 0x90]`. Already available in `objc2-audio-toolbox` 0.3.2.
   - *Cons:* Small amount of unsafe C callback plumbing (`AudioConverterComplexInputDataProc`).
2. **`fdk-aac` / `ffmpeg`**
   - *Pros:* Familiar C libraries.
   - *Cons:* Non-free / license-incompatible with `deny.toml` (`FDK-AAC` is not OSI-approved), C/C++ build complexity, unnecessary binary bloat when macOS ships a better AAC encoder natively.

**Decision:** Use **AudioToolbox `AudioConverter`** via `objc2-audio-toolbox`.

---

## D7. Global Hotkeys & Menu Bar Tray: Reuse `global-hotkey` + `tray-icon`

**Options considered:**
1. **Reuse `global-hotkey` (`0.10.0`) + `tray-icon` (`0.26.1`)** (already in `Cargo.toml` / `Cargo.lock` for Windows/Linux)
   - *Pros:* `src/tray.rs` is already shared and compiles on macOS once `tray-icon` is listed under `[target.'cfg(target_os = "macos")'.dependencies]`. `global-hotkey` uses Carbon `RegisterEventHotKey` on macOS, which works globally **without** requiring Accessibility or Input Monitoring TCC permissions! Zero new third-party crates.
   - *Cons:* Must initialize on the main thread (which `App::new` in `eframe::run_native` already does). Need to verify `with_menu_on_left_click` behavior on macOS in Phase 3.
2. **Custom `CGEventTap` + raw `NSStatusBar` via `objc2-app-kit`**
   - *Pros:* Full control.
   - *Cons:* `CGEventTap` requires Accessibility/Input Monitoring TCC permission (bad UX, breaks on every ad-hoc rebuild). Re-implementing `tray.rs` duplicates existing shared code unnecessarily.

**Decision:** Reuse **`global-hotkey`** and **`tray-icon`** under `[target.'cfg(target_os = "macos")'.dependencies]`.

---

## D8. Packaging & Signing: Ad-Hoc `.app` + `hdiutil` `.dmg`

**Options considered:**
1. **Shell script (`scripts/build-macos.sh`) assembling `Obs Lite.app` + `iconutil` `.icns` + `codesign --force --deep -s -` + `hdiutil create` `.dmg`**
   - *Pros:* Zero extra dependencies (uses only built-in macOS tools: `iconutil`, `codesign`, `hdiutil`, `plutil`), reproducible, works without an Apple Developer account.
   - *Cons:* Ad-hoc signed apps trigger Gatekeeper quarantine warning if downloaded from the internet (documented in `PACKAGING.md` with exact open/xattr instructions), and TCC permissions reset whenever the binary hash changes.
2. **`cargo-bundle` / `create-dmg` (Homebrew)**
   - *Pros:* Pretty DMG layouts.
   - *Cons:* Requires Homebrew / extra tools (not installed on Hilmy's Mac) and hides bundle details.

**Decision:** Pure built-in macOS tools in `scripts/build-macos.sh` (`cargo build --release`, `Info.plist`, `iconutil`, `codesign -s -`, `hdiutil`).
