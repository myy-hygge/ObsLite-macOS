# ObsLite macOS Port — Packaging, Signing & TCC Guide

> Note: `scripts/build-macos.sh` will be implemented in **Phase 5** once all core features are verified. This document defines the exact bundle layout, `Info.plist` keys, ad-hoc signing procedure, Gatekeeper steps, and TCC troubleshooting workflow up front.

---

## 1. Bundle Layout (`Obs Lite.app`)

```
Obs Lite.app/
└── Contents/
    ├── Info.plist
    ├── MacOS/
    │   └── obs-lite            # Stripped release binary (x86_64-apple-darwin)
    └── Resources/
        ├── AppIcon.icns        # Multi-size icon generated from build.rs via iconutil
        └── LICENSE             # Upstream MIT license preserved
```

## 2. Required `Info.plist` Keys

Missing usage-description strings cause macOS to **immediately terminate the process (`SIGABRT` / TCC crash)** when requesting Microphone or Camera access.

| Key | Value | Purpose |
|---|---|---|
| `CFBundleName` | `Obs Lite` | Short app name |
| `CFBundleDisplayName` | `Obs Lite` | Name shown in Finder, Dock, and TCC permission prompts |
| `CFBundleIdentifier` | `io.github.25Dark25.ObsLite` | Stable bundle ID used by TCC, `defaults`, and LaunchServices |
| `CFBundleExecutable` | `obs-lite` | Binary inside `Contents/MacOS/` |
| `CFBundleIconFile` | `AppIcon` | Resolves `Contents/Resources/AppIcon.icns` |
| `CFBundlePackageType` | `APPL` | Application bundle |
| `CFBundleShortVersionString` | `<Cargo.toml version>` (e.g. `0.9.6`) | User-visible version |
| `CFBundleVersion` | `<Cargo.toml version>` | Build version |
| `LSMinimumSystemVersion` | `13.0` | ScreenCaptureKit audio requires macOS 13+ |
| `NSHighResolutionCapable` | `true` | Crisp Retina UI rendering |
| `NSSupportsAutomaticGraphicsSwitching` | `true` | Avoid forcing discrete GPU on dual-GPU Intel Macs |
| `NSMicrophoneUsageDescription` | `Obs Lite needs microphone access to record your voice alongside the screen.` | Prevents macOS TCC crash when capturing mic |
| `NSCameraUsageDescription` | `Obs Lite needs camera access to show your webcam overlay in recordings.` | Prevents macOS TCC crash when capturing webcam |
| `NSScreenCaptureUsageDescription` | `Obs Lite needs Screen Recording access to capture your display, windows, and system audio.` | Prompt description for ScreenCaptureKit |

## 3. Build, Bundle, Ad-Hoc Sign & Create `.dmg`

In Phase 5, `scripts/build-macos.sh` will execute these exact steps:

```zsh
# 1. Build stripped x86_64 release binary
source ~/.cargo/env
cargo build --release --target x86_64-apple-darwin

# 2. Assemble Obs Lite.app bundle + Info.plist + AppIcon.icns (via iconutil)
#    staged in dist/Obs Lite.app

# 3. Ad-hoc sign (no Apple Developer account required)
codesign --force --deep --sign - "dist/Obs Lite.app"
codesign --verify --deep --strict --verbose=2 "dist/Obs Lite.app"

# 4. Create compressed read-only .dmg with /Applications symlink
hdiutil create \
  -volname "Obs Lite" \
  -srcfolder "dist/dmg-stage" \
  -ov -format UDZO \
  "dist/ObsLite-<version>-macos-x86_64.dmg"
```

### Optional Universal Binary (Only After `x86_64` Works)

```zsh
rustup target add aarch64-apple-darwin
cargo build --release --target x86_64-apple-darwin
cargo build --release --target aarch64-apple-darwin
lipo -create \
  target/x86_64-apple-darwin/release/obs-lite \
  target/aarch64-apple-darwin/release/obs-lite \
  -output "dist/Obs Lite.app/Contents/MacOS/obs-lite"
```

## 4. Opening an Ad-Hoc Signed App (Gatekeeper)

Because `Obs Lite.app` is ad-hoc signed (`codesign -s -`) and not notarized by Apple:

- **Built locally on your Mac:** Usually opens directly without a quarantine attribute.
- **Copied/downloaded from the internet (has `com.apple.quarantine`):** macOS Gatekeeper will block a normal double-click ("cannot be opened because the developer cannot be verified").
  - **GUI method:** Right-click (or Control-click) `Obs Lite.app` in `/Applications` › click **Open** › click **Open** again in the dialog. (On macOS 14+, if only "Move to Trash / Cancel" appears, go to *System Settings › Privacy & Security* › scroll down › click **Open Anyway**.)
  - **Terminal method:**
    ```zsh
    xattr -dr com.apple.quarantine "/Applications/Obs Lite.app"
    ```

## 5. TCC Permissions & Resetting After Ad-Hoc Rebuilds

### Why Permissions Reset on Rebuild

With ad-hoc signing (`codesign -s -`), macOS identifies the app in the TCC database by its **CDHash** (the cryptographic hash of the executable). Every time you rebuild the binary, the CDHash changes, so macOS treats the new build as a different app and silently denies Screen Recording / Microphone / Camera until re-granted.

### Resetting TCC Entries Cleanly

When a rebuild stops capturing or refuses to prompt again:

```zsh
# Reset all permissions for the bundled app
tccutil reset ScreenCapture io.github.25Dark25.ObsLite
tccutil reset Microphone    io.github.25Dark25.ObsLite
tccutil reset Camera        io.github.25Dark25.ObsLite

# Or reset everything for Obs Lite at once:
tccutil reset All io.github.25Dark25.ObsLite
```

If Screen Recording still looks stuck in *System Settings › Privacy & Security › Screen & System Audio Recording*:
1. Quit Obs Lite completely.
2. Select **Obs Lite** in the Screen Recording list and click **`-`** (minus) to remove the stale entry.
3. Relaunch **Obs Lite.app** and re-enable the toggle when prompted (then quit & relaunch once more as macOS requires).

### During `cargo run` Development (Before Phase 5)

When running unpackaged binaries via `cargo run`, macOS attributes TCC permissions to the parent **Terminal** app (`com.apple.Terminal` or your terminal emulator). That makes Phase 1–4 iteration much faster because Terminal's CDHash never changes. However, **Phase 2 (Mic)** and **Phase 4 (Camera)** MUST also be tested inside a signed `.app` bundle with `Info.plist` before Phase 5 sign-off to verify macOS does not abort on missing usage descriptions.
