# ObsLite macOS Port — Known Limitations

This document tracks honest macOS platform limitations, differences from Windows/Linux, and items not verified in this environment. It is kept up to date after every phase.

## Platform & OS Requirements

1. **macOS 13.0 (Ventura) or newer required.**
   ScreenCaptureKit system audio capture (`SCStreamConfiguration.capturesAudio`) was introduced in macOS 13.0. macOS 12 Monterey and older are not supported.
2. **Ad-hoc signing (`codesign -s -`), no Apple notarization.**
   - Built without an Apple Developer account. Downloaded copies require right-click › *Open* (or `xattr -dr com.apple.quarantine`) to bypass Gatekeeper.
   - Rebuilding the binary changes its ad-hoc CDHash, which resets macOS TCC permissions (Screen Recording, Microphone, Camera). See [PACKAGING.md](PACKAGING.md) for reset steps.

## Audio Limitations

3. **Desktop audio captures the system mix, not selectable per-output devices.**
   Unlike Windows WASAPI loopback (which attaches to a specific output endpoint), macOS ScreenCaptureKit captures system audio globally. The *Desktop Audio* device dropdown on macOS will show only the default system audio mix rather than separate speaker/headphone loopback endpoints.
4. **Desktop audio shares Screen Recording permission and triggers the macOS capture indicator.**
   Because desktop audio uses ScreenCaptureKit (`SCStream`), macOS requires Screen Recording permission and displays the purple capture icon in the menu bar while desktop audio monitoring or recording is active. (Alternative: CoreAudio Process Taps require macOS 14.2+ and drop macOS 13 / 14.0–14.1 support.)
5. **No third-party virtual audio driver needed.**
   BlackHole / Soundflower are *not* required; however, apps that opt out of system audio capture or output directly to exclusive hardware audio paths may not appear in ScreenCaptureKit audio.

## Video & Capture Limitations

6. **DRM-protected content cannot be captured.**
   macOS ScreenCaptureKit blacks out HDCP / FairPlay DRM surfaces (e.g., Apple TV+, Safari Netflix). This is enforced by macOS.
7. **Minimized windows and windows on other Spaces.**
   ScreenCaptureKit delivers no new frames while a captured window is minimized or hidden on an inactive Space; ObsLite holds the last captured frame until the window becomes visible again.
8. **Window resize during recording.**
   Just like Windows and Linux, the MP4 output resolution is fixed when recording starts. If a captured window is resized mid-recording, frames are fitted/cropped/padded to the original recording dimensions rather than restarting the MP4 stream.
9. **Screen lock / Sleep.**
   While macOS is locked or asleep, ScreenCaptureKit stops delivering frames. ObsLite's shared `media::Clock` drops sleep gaps (> 5 s) so the recording does not fill with hours of silence.

## UI, Hotkeys & Updates

10. **No in-app auto-updater on macOS.**
    The GitHub Release self-installer in `src/update.rs` downloads and runs a Windows `.msi`. On macOS, updates are installed manually by downloading/replacing `Obs Lite.app` from a new `.dmg`.
11. **Global hotkeys default to `Ctrl+Alt+R` / `Ctrl+Alt+P` (Control+Option on macOS).**
    `src/hotkeys.rs` currently formats `Ctrl+`, `Alt+`, `Shift+`, and F-keys. `Alt` corresponds to the macOS `Option (⌥)` key and `Ctrl` to `Control (⌃)`.
12. **Menu bar tray icon behavior.**
    macOS menu bar (`NSStatusItem`) semantics differ slightly from Windows/Linux system trays (e.g. light/dark menu bar appearance and left-click menu vs window restore); exact behavior will be finalized and documented in Phase 3.

## Build & Cross-Platform Verification Limits

13. **Architecture tested:** Primary build and testing is on `x86_64-apple-darwin` (Intel MacBook Pro 2020, macOS 14.8.9). Apple Silicon (`aarch64-apple-darwin`) uses the same Apple frameworks and bindings, and can be cross-compiled with `rustup target add aarch64-apple-darwin`, but cannot be runtime-tested on this Intel machine.
14. **Windows & Linux verification:** This machine runs macOS without Windows SDK or Linux GStreamer dev headers. We keep all macOS code strictly isolated under `#[cfg(target_os = "macos")]` and `[target.'cfg(target_os = "macos")'.dependencies]`, and will verify cross-target hygiene as far as possible locally while clearly stating what requires Windows/Linux CI runners to fully compile and test.
