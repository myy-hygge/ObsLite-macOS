# ObsLite macOS Port — Architecture

## 1. How `src/macos/` Fits Into ObsLite

ObsLite uses a clean compile-time platform facade in `src/main.rs`:

```rust
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as platform;

#[cfg(windows)]
mod win;
#[cfg(windows)]
use win as platform;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos as platform;
```

All shared modules (`app.rs`, `audio.rs`, `camera.rs`, `capture.rs`, `hotkeys.rs`, `i18n.rs`, `media.rs`, `mp4.rs`, `tray.rs`, `update.rs`) call `crate::platform::<submodule>::*`.

### Planned `src/macos/` Module Layout

```
src/macos/
├── mod.rs       # Re-exports submodules, small helpers
├── capture.rs   # SCShareableContent listing, SCStream display/window capture, preview, snapshot, window_open
├── encoder.rs   # VideoToolbox H.264 + AudioToolbox AAC-LC + CFR producer thread + shiguredo_mp4 fMP4 Muxer
├── audio.rs     # System & per-app audio (SCStream audio-only), microphone (AVCaptureSession)
├── camera.rs    # Webcam listing & BGRA capture (AVCaptureSession + AVCaptureVideoDataOutput)
├── hotkeys.rs   # Global hotkeys via `global-hotkey` (Carbon RegisterEventHotKey)
└── sys.rs       # NSWindow handle & sharingType, Dock/taskbar visibility, CPU time, local_time, locale, CJK fonts, Finder, notifications
```

### Minimal Shared-Code `#[cfg]` Adjustments Needed

Shared code currently gates several desktop-listing features behind `#[cfg(windows)]` because Linux uses xdg-desktop-portal instead of listing monitors/windows/apps directly. macOS behaves like Windows in this regard (ScreenCaptureKit enumerates displays, windows, and running applications), so we will widen only the exact `#[cfg]` gates needed as each phase lands:

- `src/main.rs`: add `#[cfg(target_os = "macos")] mod macos; use macos as platform;`.
- `src/capture.rs`: export `window_open` for `#[cfg(any(windows, target_os = "macos"))]`; allow `Placement` / `placement` if reused.
- `src/camera.rs`: enable `best_mode` for `#[cfg(any(windows, target_os = "macos", test))]`.
- `src/app.rs`: enable Display Capture / Window Capture / Application Audio Capture `+` submenus and `window_open` / `follow_window` for `#[cfg(any(windows, target_os = "macos"))]`.
- `src/i18n.rs` constraint: `every_table_translates_every_text_with_the_same_holes` scans all `src/**/*.rs` for `tr!(...)`. New macOS code will reuse existing `tr!` literals wherever possible; if any new user-facing `tr!` string is required, all 9 translation tables in `src/i18n/` will be updated together.

## 2. Data Flow Diagram

```mermaid
flowchart LR
    subgraph VideoCapture["Video Capture (ScreenCaptureKit)"]
        SCK_V["SCStream\n(Display or Window)\nBGRA CVPixelBuffer"]
    end

    subgraph AudioCapture["Audio Capture"]
        SCK_A["SCStream (audio-only)\nSystem / SystemExcept / App\n48 kHz stereo f32"]
        AV_MIC["AVCaptureSession\nMicrophone\n48 kHz stereo f32"]
    end

    subgraph WebcamCapture["Webcam (AVFoundation)"]
        AV_CAM["AVCaptureSession\nBGRA CVPixelBuffer"]
    end

    subgraph SharedCore["Shared ObsLite Core"]
        PREV["Preview (downscale 5 fps)\n-> egui Texture"]
        MIX["audio::Mixer\n(Clock-driven, RNNoise,\ngain, limiter -> S16LE PCM)"]
        CLOCK["media::Clock\n(100 ns ticks)"]
        OUT["media::Outputs<Mp4>\n(Pause/Resume + Replay Ring)"]
    end

    subgraph MacEncoder["macOS Encoder (src/macos/encoder.rs)"]
        PROD["video-frames thread\n(CFR pacing, crop, PiP paste)"]
        VT["VideoToolbox\nVTCompressionSession\n(H.264 HW -> SW fallback)\nAVCC NALUs + avcC"]
        AT["AudioToolbox\nAudioConverter\n(AAC-LC 48kHz 192kbps)"]
        MUX["Mp4 (shiguredo_mp4)\nFmp4SegmentMuxer\n500ms moof/mdat fragments"]
    end

    subgraph Storage["Disk Output"]
        FMP4["Recording .mp4\n(locked while open)"]
        DEFRAG["src/mp4.rs\ndefragment() / repair()"]
    end

    SCK_V --> PREV
    SCK_V --> PROD
    AV_CAM -->|"BGRA overlay"| PROD
    CLOCK --> PROD
    PROD -->|"CVPixelBuffer (BGRA/NV12)"| VT
    VT -->|"media::Packet (H.264)"| OUT

    SCK_A --> MIX
    AV_MIC --> MIX
    CLOCK --> MIX
    MIX -->|"S16LE PCM"| AT
    AT -->|"media::Packet (AAC)"| OUT

    OUT -->|"write() / Replay::save()"| MUX
    MUX --> FMP4
    FMP4 -->|"on finish / crash startup"| DEFRAG
```

## 3. Threading Model

macOS imposes strict main-thread rules for AppKit (`NSApplication`, `NSWindow`, `NSStatusItem`, `NSMenu`, `NSOpenPanel`/`rfd`) and Carbon event registration (`RegisterEventHotKey`).

| Thread | Ownership | Responsibilities |
|---|---|---|
| **Main thread** (`eframe` / `winit` AppKit run loop) | `eframe::run_native` / `App` | egui rendering & UI events, `Tray` (`NSStatusItem` & menu updates), `GlobalHotkeys` (`GlobalHotKeyManager`), `NSWindow` sharingType & Dock visibility (`set_taskbar_button`), `rfd` file dialogs. **Never blocks on capture/encoding/IO.** |
| **SCK Video dispatch queue** (`dispatch_queue_t`, serial) | `SCStream` (`capture.rs`) | Receives `CMSampleBuffer` video frames from ScreenCaptureKit, locks `CVPixelBuffer`, updates `last_frame`, hands frame to `Encoder::push_frame`, throttles & computes preview downscale, wakes `egui::Context`. |
| **`video-frames` thread** | `Encoder` (`encoder.rs`) | Driven by shared `media::Clock` at target `1/fps`. Composites webcam overlay if active, triggers `kVTEncodeFrameOptionKey_ForceKeyFrame` when `Outputs::take_keyframe_request()` is true, submits `CVPixelBuffer` to `VTCompressionSessionEncodeFrame`, counts lagged frames if queue depth exceeds limit. |
| **VideoToolbox callback thread** (internal Apple thread) | `VTCompressionSession` | Receives encoded `CMSampleBuffer` (H.264 AVCC), extracts SPS/PPS (`avcC`) on first keyframe, builds `media::Packet` (100 ns ticks), pushes into `Outputs::video(...)`. |
| **Audio capture threads** (`audio-System`, `audio-Microphone`, `audio-Application`) | `audio::Input` (`src/audio.rs` -> `macos/audio.rs`) | Each input runs on its own thread (or waits on a serial GCD queue delivering `CMSampleBuffer` audio), converts to 48 kHz stereo interleaved `f32`, calls `InputShared::deliver(...)` or `InputShared::silent()`. |
| **`audio-mixer` thread** | `audio::Mixer` (`src/audio.rs`) | Shared code. Every ~10 ms reads `Clock`, mixes all active inputs, applies limiter, emits S16LE PCM to `Encoder::push_audio(...)`. |
| **AudioToolbox encode path** | Inside `Encoder::push_audio` (mutex-guarded) | Buffers S16LE PCM into 1024-sample frames, calls `AudioConverterFillComplexBuffer`, pushes AAC-LC `media::Packet`s into `Outputs::audio(...)`. |
| **`camera` thread** | `camera::Camera` (`src/camera.rs` -> `macos/camera.rs`) | Runs `AVCaptureSession`, receives BGRA `CMSampleBuffer`s on a serial GCD queue, calls `CameraShared::deliver(...)`. |
| **Finalize / Replay save threads** | `App` (`src/app.rs`) | Spawned on stop / save replay to flush encoder, finalize `Mp4`, and run `mp4::defragment()` without freezing the UI. |

### Lock Ordering Invariant

To prevent deadlocks across capture, producer, VideoToolbox callback, audio mixer, and UI threads:
1. Never hold `shared.encoder` lock while acquiring `shared.outputs` lock if the encoder stop path joins threads that acquire `shared.outputs`.
2. In `Encoder::stop()`, set `stop = true`, join `video-frames`, call `VTCompressionSessionCompleteFrames` (which synchronously drains callbacks into `outputs`), then invalidate the session — all **without** holding `outputs` lock.
3. Never call synchronous `SCShareableContent` completion handlers on the main thread if they depend on main-thread dispatch; always use a background thread / semaphore with a timeout for listing sources.

## 4. Platform API Mapping (Windows / Linux -> macOS)

| Subsystem | Windows (`src/win/`) | Linux (`src/linux/`) | macOS (`src/macos/`) |
|---|---|---|---|
| **Source enumeration** | `Monitor::enumerate` + `EnumWindows` | Single `SourceId::Portal` | `SCShareableContent::getShareableContentExcludingDesktopWindows` + `CGDisplayMode` pixel sizes |
| **Display & window capture** | WGC (`windows-capture`) + DXGI Desktop Duplication | ScreenCast portal + PipeWire (`pipewiresrc`) | ScreenCaptureKit (`SCStream`, `SCContentFilter`, `SCStreamConfiguration`) |
| **Retina / HiDPI handling** | Physical pixel coordinates | PipeWire stream pixel dimensions | `SCDisplay.width/height` are in points; multiply by display `backingScaleFactor` (or `CGDisplayPixelsWide/High` / `CGDisplayModeCopyPixelWidth/Height`) for native pixel capture |
| **Hardware H.264 encoder** | Media Foundation MFT (Quick Sync / NVENC / AMF -> SW) | GStreamer (`vah264enc` / `nvh264enc` -> `x264enc`) | VideoToolbox `VTCompressionSession` (`EnableHardwareAcceleratedVideoEncoder = true`, automatic SW fallback) |
| **AAC-LC encoder** | Media Foundation AAC MFT | GStreamer (`fdkaacenc` / `avenc_aac`) | AudioToolbox `AudioConverter` (`kAudioFormatMPEG4AAC`, 48 kHz stereo, 192 kbps) |
| **Fragmented MP4 muxer** | Media Foundation `FMPEG4` sink | GStreamer `mp4mux fragment-duration=500` | `shiguredo_mp4::mux::Fmp4SegmentMuxer` (500 ms fragments) + `File::try_lock` + shared `src/mp4.rs` |
| **Desktop audio** | WASAPI loopback (`Direction::Render`) | PulseAudio/PipeWire `@DEFAULT_MONITOR@` | ScreenCaptureKit audio-only `SCStream` (`capturesAudio = true`, `excludesCurrentProcessAudio = true`) |
| **Per-app audio** | WASAPI process loopback (`AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS`) | Not supported | ScreenCaptureKit `SCContentFilter` (`includingApplications` / `excludingApplications`) |
| **Microphone** | WASAPI capture (`Direction::Capture`) | GStreamer `pulsesrc` | AVFoundation `AVCaptureSession` + `AVCaptureAudioDataOutput` (48 kHz stereo `f32`) |
| **Webcam** | Media Foundation `IMFSourceReader` | Camera portal + PipeWire | AVFoundation `AVCaptureSession` + `AVCaptureVideoDataOutput` (`kCVPixelFormatType_32BGRA`) |
| **Global hotkeys** | `global-hotkey` (`RegisterHotKey`) | GlobalShortcuts portal | `global-hotkey` (Carbon `RegisterEventHotKey`) |
| **Tray icon** | `tray-icon` (Win32) | `tray-icon` (`ksni`) | `tray-icon` (`NSStatusItem`) |
| **Hide from capture** | `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)` | Not supported | `NSWindow.setSharingType(NSWindowSharingType::None)` + SCK `excludingWindows` |
| **Native window handle** | `RawWindowHandle::Win32` (`HWND`) | `None` | `RawWindowHandle::AppKit` (`ns_view` -> `NSView.window()`) |
| **Process CPU time** | `GetProcessTimes` | `libc::getrusage` | `libc::getrusage(RUSAGE_SELF)` |
| **Local time** | `GetLocalTime` | `glib::DateTime::now_local` | `libc::localtime_r` |
| **System language** | `GetUserDefaultUILanguage` | `LC_ALL` / `LANG` / `LANGUAGE` | `NSLocale.preferredLanguages` (fallback to `LANG`) -> `Language::from_locale` |
| **CJK font lookup** | `C:\Windows\Fonts\...` | `fc-match` | System font paths (`/System/Library/Fonts/Hiragino Sans GB.ttc`, `PingFang.ttc`, `ヒラギノ角ゴシック W3.ttc`, etc.) |
| **Open / Reveal folder** | `explorer.exe` | OpenURI portal | `open <dir>` / `open -R <file>` |
| **Notifications** | WinRT Toast | Notification portal | `osascript` `display notification` (works both packaged and unpackaged) or `UNUserNotificationCenter` when bundled |

## 5. Fragile Areas Identified in Upstream `0.9.6`

1. **Strict `i18n` test (`src/i18n.rs:319`)**: Adding any new `tr!(...)` anywhere under `src/` breaks `cargo test` unless all 9 language files under `src/i18n/` are updated simultaneously.
2. **Windows-only `#[cfg(windows)]` UI gates (`src/app.rs`)**: Display/Window/App-Audio `+` menus and `window_open`/`follow_window` are currently compiled only on Windows; macOS needs targeted `#[cfg(any(windows, target_os = "macos"))]` updates without altering Linux behavior.
3. **Tray left-click behavior (`src/tray.rs:76`)**: Sets `.with_menu_on_left_click(false)` and binds left click to `TrayCommand::Show`. On macOS, menu bar icons conventionally open the menu on left click; we need to test `tray-icon` 0.26.1 behavior on Sonoma in Phase 3 and adjust only if macOS ignores left-click or fails to show the menu.
4. **Hotkey modifier formatting (`src/hotkeys.rs:31`)**: Only allows `Ctrl`, `Alt`, `Shift`, and F-keys (no `Cmd` / `Super`). `Ctrl+Alt+R` works on macOS (Control+Option+R), and adding optional `Cmd+` support on macOS is a Phase 3 decision.
5. **Retina points vs physical pixels**: ScreenCaptureKit reports display/window dimensions in logical points while `CVPixelBuffer` and `Region` work in physical pixels. Mismatching units causes blurry 1x capture or mis-cropped regions.
6. **Ad-hoc signing resets TCC permissions on every rebuild**: Every `cargo build` changes the ad-hoc CDHash of the binary, causing macOS Sonoma to forget Screen Recording / Microphone / Camera grants unless reset or run under a consistent development flow (documented in `docs/macos/PACKAGING.md`).
