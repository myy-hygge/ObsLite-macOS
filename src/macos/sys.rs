//! Small system calls the rest of the app needs, on macOS.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;

use objc2::MainThreadMarker;
use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy, NSView, NSWindow, NSWindowSharingType};
use objc2_foundation::NSLocale;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use crate::i18n::Language;

/// Native `NSWindow` pointer for the main app window, extracted from winit's `NSView`.
pub fn window_handle(cc: &eframe::CreationContext<'_>) -> Option<isize> {
    let handle = cc.window_handle().ok()?;
    let RawWindowHandle::AppKit(appkit) = handle.as_raw() else { return None };
    let view_ptr = appkit.ns_view.as_ptr().cast::<NSView>();
    // SAFETY: `eframe::App::new` runs on the main thread while the AppKit `NSView` is alive.
    let view = unsafe { view_ptr.as_ref()? };
    let window = view.window()?;
    Some(objc2::rc::Retained::as_ptr(&window) as isize)
}

/// Shows or hides the Dock icon (used when minimizing to the menu bar tray).
pub fn set_taskbar_button(_window: isize, visible: bool) {
    let Some(mtm) = MainThreadMarker::new() else { return };
    let app = NSApplication::sharedApplication(mtm);
    let policy = if visible {
        NSApplicationActivationPolicy::Regular
    } else {
        NSApplicationActivationPolicy::Accessory
    };
    app.setActivationPolicy(policy);
    if visible {
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);
    }
}

/// Keeps the Obs Lite window out of screen captures (ours and other apps') via `NSWindow.sharingType`.
pub fn exclude_from_capture(window: isize, exclude: bool) {
    if window == 0 || MainThreadMarker::new().is_none() {
        return;
    }
    let ns_window = unsafe { &*(window as *const NSWindow) };
    let sharing = if exclude {
        NSWindowSharingType::None
    } else {
        NSWindowSharingType::ReadOnly
    };
    ns_window.setSharingType(sharing);
}

/// CPU time used by this process so far, in 100 ns units.
pub fn process_cpu_time() -> Option<u64> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) } != 0 {
        return None;
    }
    let usage = unsafe { usage.assume_init() };
    let micros = |t: libc::timeval| t.tv_sec as u64 * 1_000_000 + t.tv_usec as u64;
    Some((micros(usage.ru_utime) + micros(usage.ru_stime)) * 10)
}

/// The local date and time: year, month, day, hour, minute, second.
pub fn local_time() -> [u32; 6] {
    let now = unsafe { libc::time(std::ptr::null_mut()) };
    let mut tm = std::mem::MaybeUninit::<libc::tm>::zeroed();
    if unsafe { libc::localtime_r(&now, tm.as_mut_ptr()) }.is_null() {
        return [1970, 1, 1, 0, 0, 0];
    }
    let tm = unsafe { tm.assume_init() };
    [
        (tm.tm_year + 1900).max(0) as u32,
        (tm.tm_mon + 1).max(1) as u32,
        tm.tm_mday.max(1) as u32,
        tm.tm_hour.max(0) as u32,
        tm.tm_min.max(0) as u32,
        tm.tm_sec.clamp(0, 59) as u32,
    ]
}

/// The language of the user's macOS UI, falling back to `LANG`.
pub fn system_language() -> Language {
    let preferred = NSLocale::preferredLanguages();
    if let Some(first) = preferred.firstObject() {
        return Language::from_locale(&first.to_string());
    }
    let lang = std::env::var("LANG").unwrap_or_default();
    Language::from_locale(&lang)
}

/// A system font with the characters of Chinese or Japanese, as the file bytes and face index.
pub fn cjk_font(language: Language) -> Option<(Vec<u8>, u32)> {
    let candidates: &[(&str, u32)] = match language {
        Language::Japanese => &[
            ("/System/Library/Fonts/ヒラギノ角ゴシック W3.ttc", 0),
            ("/System/Library/Fonts/Hiragino Sans GB.ttc", 0),
            ("/System/Library/Fonts/Supplemental/Arial Unicode.ttf", 0),
        ],
        Language::ChineseSimplified => &[
            ("/System/Library/Fonts/PingFang.ttc", 0),
            ("/System/Library/Fonts/STHeiti Medium.ttc", 0),
            ("/System/Library/Fonts/Hiragino Sans GB.ttc", 0),
        ],
        Language::ChineseTraditional => &[
            ("/System/Library/Fonts/PingFang.ttc", 1),
            ("/System/Library/Fonts/PingFang.ttc", 0),
            ("/System/Library/Fonts/STHeiti Medium.ttc", 0),
        ],
        _ => return None,
    };
    for &(path, index) in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            return Some((bytes, index));
        }
    }
    None
}

/// macOS paths are not inside a Flatpak tmpfs sandbox.
pub fn volatile(_path: &Path) -> bool {
    false
}

/// Shows `text` as a macOS notification on a background thread.
pub fn notify(text: &str) {
    if cfg!(test) {
        return;
    }
    let escaped = text.replace('\\', "\\\\").replace('"', "\\\"");
    let script = format!("display notification \"{escaped}\" with title \"Obs Lite\"");
    thread::spawn(move || {
        let _ = Command::new("osascript").args(["-e", &script]).status();
    });
}

/// Opens `dir` in Finder.
pub fn open_folder(dir: &Path) {
    let dir = dir.to_owned();
    thread::spawn(move || {
        let _ = Command::new("open").arg(&dir).status();
    });
}

/// Opens Finder with `file` selected.
pub fn show_in_folder(file: &Path) {
    let file = file.to_owned();
    thread::spawn(move || {
        let _ = Command::new("open").arg("-R").arg(&file).status();
    });
}

/// On macOS, paths are already host paths.
pub fn display_path(path: &Path) -> PathBuf {
    path.to_owned()
}

/// macOS CLI runs keep their terminal; nothing to do.
pub fn attach_console() {}

/// Update checking is Windows-only for now.
pub fn http_get(_url: &str) -> Result<String, String> {
    Err("not available on macOS".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_time_and_local_time_work() {
        assert!(process_cpu_time().is_some());
        let [year, month, day, hour, minute, second] = local_time();
        assert!(year >= 2024, "year={year}");
        assert!((1..=12).contains(&month), "month={month}");
        assert!((1..=31).contains(&day), "day={day}");
        assert!(hour < 24 && minute < 60 && second < 60);
    }
}
