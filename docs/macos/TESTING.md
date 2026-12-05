# ObsLite macOS Port — Testing Plan & Manual Checklist

## Environment Baseline

- **Machine:** MacBook Pro 2020, Intel Core i5-1038NG7 (`x86_64`), 16 GB RAM, Retina display
- **OS:** macOS Sonoma 14.8.9 (Build `23J631`)
- **Toolchain:** Rust `1.100.1` (`~/.cargo/bin`), Apple Clang 16.0.0, macOS SDK 15.2
- **Note on CLI inspection:** `ffprobe` / `ffmpeg` are not installed on this machine; QuickTime Player, `mdls` (`kMDItemDurationSeconds`, `kMDItemCodecs`, `kMDItemPixelWidth`, `kMDItemPixelHeight`), `afinfo`, and Rust unit tests (`src/mp4.rs` box inspection) can be used to verify MP4 files without installing extra tools.

---

## Automated Checks (Run Every Phase)

```zsh
source ~/.cargo/env
cargo test
cargo clippy --all-targets -- -D warnings
```

Target automated test coverage for `src/macos/`:
- `macos::encoder`: `shiguredo_mp4` fragmented MP4 output -> `crate::mp4::defragment` & `crate::mp4::repair` round-trip.
- `macos::encoder`: VideoToolbox H.264 encodes a synthetic BGRA frame (skipped gracefully if headless/unavailable).
- `macos::encoder`: AudioToolbox AAC-LC encodes synthetic 48 kHz stereo PCM into valid packets (Phase 2).
- `macos::hotkeys`: `"Ctrl+Alt+R"`, `"Ctrl+Shift+5"`, `"F9"`, arrow/punctuation keys parse cleanly; invalid strings rejected (Phase 3).
- `macos::sys`: `local_time()` returns a valid date, `process_cpu_time()` returns `Some(_)`.
- Shared tests: `i18n::every_table_translates_every_text_with_the_same_holes`, `media::*`, `mp4::*`, `audio::*`, `camera::*`, `capture::*`, `config::*`, `tray::*`.

---

## Phase 1 — Display Capture to MP4 (Video Only)

**Precondition:** Grant **Screen & System Audio Recording** permission to Terminal (for `cargo run`) or `Obs Lite.app` in *System Settings › Privacy & Security › Screen & System Audio Recording*, then restart the app if prompted.

| # | Action | Expected Result |
|---|---|---|
| 1.1 | Run `cargo run --release -- --selftest 5 /tmp/phase1.mp4` | Prints display source name, VideoToolbox encoder name, captured/encoded frames (>0, ~0 lagged), and exits 0. |
| 1.2 | Open `/tmp/phase1.mp4` in QuickTime Player | Plays smoothly for ~5 seconds, sharp Retina text (no 1x blur, no swapped red/blue colors, no upside-down image), cursor visible. |
| 1.3 | Run `mdls /tmp/phase1.mp4` | Shows `kMDItemCodecs = ("H.264")`, duration ~5 s, expected even pixel dimensions. |
| 1.4 | Run `cargo run --release` (GUI) | Window opens cleanly; main display listed in Sources; live preview updates smoothly. |
| 1.5 | Click **Start Recording**, move windows/cursor for ~5 s, click **Stop Recording** | Status bar shows *"Recording saved to '~/Movies/YYYY-MM-DD HH-MM-SS.mp4'"*. Clicking it opens Finder with the file selected. File plays cleanly in QuickTime Player. |
| 1.6 | Right-click source › toggle **Capture Cursor** off, take a **Screenshot** | PNG saved to `~/Movies/Screenshot ...png` with correct colors and no cursor. |

**What to report back after Phase 1:**
- Did macOS prompt for Screen Recording permission?
- Does `/tmp/phase1.mp4` and the GUI recording play cleanly in QuickTime Player?
- Any color issues (blue/red swapped), blurriness, freezes, or high CPU/fan noise?

---

## Phase 2 — Desktop Audio + Microphone & A/V Sync

**Precondition:** Microphone permission granted (note: running a bare binary without `Info.plist` may inherit Terminal's Microphone permission; full bundle crash check is also verified with a dev `.app` bundle).

| # | Action | Expected Result |
|---|---|---|
| 2.1 | Play a YouTube video or music with speakers/headphones on; open Obs Lite | Desktop Audio meter in Audio Mixer moves in real time. |
| 2.2 | Enable Microphone in Settings/Mixer and speak | Microphone meter moves; enabling RNNoise lowers background hiss. |
| 2.3 | Record a 15–30 s clip with an audio/video sync video (e.g., clap test / YouTube A/V sync test) + speaking into mic | MP4 contains both H.264 and AAC (`mdls` shows `"AAC", "H.264"`). Desktop audio + mic both audible, no clipping distortion when loud, and A/V stays in sync from start to end. |
| 2.4 | Mute Desktop Audio or Mic mid-recording / adjust volume sliders | Volume changes and mute take effect immediately without glitching. |

**What to report back after Phase 2:**
- Do both desktop audio and mic record without BlackHole or extra drivers?
- Is audio/video sync tight at both the start and the end of a ~30 s recording?
- Any crackling, robotic audio, drift, or TCC crash on mic access?

---

## Phase 3 — Hotkeys, Tray, Pause/Resume & Settings

| # | Action | Expected Result |
|---|---|---|
| 3.1 | Focus another app (e.g., Finder/Browser) and press `Ctrl+Alt+R` (`⌃⌥R`) | Recording starts while Obs Lite is in the background; menu bar icon turns red/active. |
| 3.2 | Press `Ctrl+Alt+P` (`⌃⌥P`), wait 5 s, press `Ctrl+Alt+P` again, wait 5 s, press `Ctrl+Alt+R` to stop | Saved MP4 duration excludes the 5 s pause (~5–10 s shorter than wall time); audio and video stay in sync across the resume boundary with no freeze frame. |
| 3.3 | Click Obs Lite icon in the macOS menu bar | Menu opens cleanly; Start/Stop, Pause/Resume, Screenshot, Show Obs Lite, and Exit all work. |
| 3.4 | Open **Settings**: change FPS (30 vs 60), Resolution (720p vs 1080p vs Native), Output Folder (via Browse), Language, and Hotkeys | Settings persist across app restart (`~/Library/Application Support/obs-lite/settings.json`); next recording honors new FPS/resolution/folder. |

**What to report back after Phase 3:**
- Do global hotkeys work while another app is focused without needing Accessibility permission?
- Does the macOS menu bar icon behave naturally (left-click vs right-click, visibility in light/dark menu bar)?
- Does Pause/Resume keep A/V in sync?

---

## Phase 4 — Remaining Features (Tested One by One)

| # | Feature | Action | Expected Result |
|---|---|---|---|
| 4.1 | **Window capture** | *Sources › + › Window Capture › pick an app window*; record while moving/resizing/closing the window | Only that window is recorded; closing it stops recording cleanly and keeps the saved MP4. |
| 4.2 | **Region crop** | Right-click source › *Select Region…* › drag a box on the preview › record & screenshot | Recorded MP4 and PNG match the exact selected rectangle (correct Retina scaling!). |
| 4.3 | **Webcam overlay** | *Sources › + › Video Capture Device › FaceTime HD Camera*; drag/resize overlay on preview; record | Camera permission prompt succeeds; live PiP appears in preview and recording at the exact dragged position/size. |
| 4.4 | **Replay buffer** | Click **Start Replay Buffer**, wait ~10 s, click **Save Replay** (and test `--selftest 6 /tmp/r.mp4 replay`) | Replay MP4 saved with last N seconds (starting on a keyframe) + audio; works concurrently with normal recording. |
| 4.5 | **Crash-safe fMP4** | Start recording, wait ~6 s, force-kill process (`kill -9 <pid>`), relaunch Obs Lite | Relaunch detects `last_recording`, repairs it in place, shows status bar link, and repaired MP4 plays up to ~0.5 s before crash. |
| 4.6 | **Hide from capture** | Enable *Settings › General › Hide Obs Lite from capture*; capture full display with Obs Lite window visible | Obs Lite window is invisible in both preview (no hall-of-mirrors!) and recorded MP4. |
| 4.7 | **Per-app audio** | *Sources › + › Application Audio Capture › pick a noisy app (e.g. Browser/Music)*; play sound in two apps | App channel records only the chosen app; Desktop Audio channel excludes that app (no double audio). |

---

## Phase 5 — Packaging (`.app` & `.dmg`) Final Acceptance

| # | Action | Expected Result |
|---|---|---|
| 5.1 | Run `./scripts/build-macos.sh` | Builds release binary, creates `Obs Lite.app` with valid `Info.plist` & `AppIcon.icns`, ad-hoc signs it (`codesign --verify --deep --strict`), and produces `dist/ObsLite-<version>-macos-x86_64.dmg`. |
| 5.2 | Double-click `.dmg`, drag **Obs Lite.app** into `/Applications`, eject DMG | Clean mount, icon looks crisp in Finder and Launchpad/Dock. |
| 5.3 | Open `/Applications/Obs Lite.app` (using right-click › Open if Gatekeeper warns) | App launches with no crash. |
| 5.4 | Grant Screen Recording, Microphone, and Camera permissions when prompted | macOS shows our custom usage descriptions from `Info.plist` and never kills the app with SIGABRT. |
| 5.5 | Record a full test clip (screen + desktop audio + mic + hotkey + pause/resume + webcam) | Valid, playable MP4 in `~/Movies`, clean stop, clean exit. |
| 5.6 | Verify Windows & Linux build hygiene | `Cargo.toml` macOS deps isolated under `target.'cfg(target_os = "macos")'`, no broken `#[cfg]` on Windows/Linux (check via `cargo check` / CI diff audit). |
