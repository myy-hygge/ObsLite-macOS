//! Screen capture on macOS via ScreenCaptureKit (`SCStream`).

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchQueueAttr, DispatchRetained};
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_core_graphics::{CGDisplayCopyDisplayMode, CGDisplayMode, CGMainDisplayID};
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_core_video::{
    CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow, CVPixelBufferGetHeight, CVPixelBufferGetWidth,
    CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
    kCVPixelFormatType_32BGRA, kCVReturnSuccess,
};
use objc2_foundation::{NSArray, NSError, NSObject, NSObjectProtocol};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCShareableContent, SCStream, SCStreamConfiguration, SCStreamDelegate,
    SCStreamOutput, SCStreamOutputType, SCWindow,
};

use super::encoder::{Encoder, EncoderSettings, FrameRef, Outputs};
use crate::capture::{
    AudioApp, PREVIEW_DEFAULT_WIDTH, PreviewFrame, RecordConfig, SessionOptions, Source, SourceId, bgra_to_rgba,
    downscale,
};
use crate::i18n::tr;
use crate::media::Clock;

type Size = (u32, u32);

/// Wrapper to transfer Retained Objective-C objects across threads safely when we control access.
struct SendRetained<T: objc2::Message>(Retained<T>);
unsafe impl<T: objc2::Message> Send for SendRetained<T> {}
unsafe impl<T: objc2::Message> Sync for SendRetained<T> {}

/// Queries ScreenCaptureKit for available displays/windows with a timeout so the UI never hangs.
pub(super) fn shareable_content() -> Result<Retained<SCShareableContent>, String> {
    let (tx, rx) = mpsc::channel::<Result<SendRetained<SCShareableContent>, String>>();
    let tx = Mutex::new(Some(tx));
    let block = RcBlock::new(move |content: *mut SCShareableContent, err: *mut NSError| {
        let Some(tx) = tx.lock().unwrap().take() else { return };
        if !err.is_null() {
            let msg = unsafe { &*err }.localizedDescription().to_string();
            let _ = tx.send(Err(msg));
            return;
        }
        if let Some(content) = unsafe { Retained::retain(content) } {
            let _ = tx.send(Ok(SendRetained(content)));
        } else {
            let _ = tx.send(Err("ScreenCaptureKit returned no shareable content".to_owned()));
        }
    });
    unsafe {
        SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
            false,
            true,
            &block,
        );
    }
    match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(c)) => Ok(c.0),
        Ok(Err(e)) => Err(e),
        Err(_) => Err("timed out waiting for ScreenCaptureKit (check Screen Recording permission)".to_owned()),
    }
}

/// Physical pixel dimensions for a `CGDirectDisplayID` (Retina-aware), falling back to SCDisplay points.
fn display_pixel_size(display_id: u32, fallback_w: isize, fallback_h: isize) -> Size {
    if let Some(mode) = CGDisplayCopyDisplayMode(display_id) {
        let pw = CGDisplayMode::pixel_width(Some(&mode)) as u32;
        let ph = CGDisplayMode::pixel_height(Some(&mode)) as u32;
        if pw > 0 && ph > 0 {
            return (pw, ph);
        }
    }
    (fallback_w.max(2) as u32, fallback_h.max(2) as u32)
}

/// Scale factor (physical pixels per point) for the display containing `rect`, defaulting to the main display.
fn backing_scale_for_displays(displays: &objc2_foundation::NSArray<SCDisplay>, rect: objc2_core_foundation::CGRect) -> f64 {
    let cx = rect.origin.x + rect.size.width * 0.5;
    let cy = rect.origin.y + rect.size.height * 0.5;
    for d in displays.iter() {
        let df = unsafe { d.frame() };
        if cx >= df.origin.x
            && cx <= df.origin.x + df.size.width
            && cy >= df.origin.y
            && cy <= df.origin.y + df.size.height
        {
            let id = unsafe { d.displayID() };
            let (pw, _) = display_pixel_size(id, unsafe { d.width() }, unsafe { d.height() });
            let pts = unsafe { d.width() }.max(1) as f64;
            return (pw as f64 / pts).clamp(1.0, 3.0);
        }
    }
    let main_id = CGMainDisplayID();
    if let Some(d) = displays.iter().find(|d| unsafe { d.displayID() } == main_id) {
        let (pw, _) = display_pixel_size(main_id, unsafe { d.width() }, unsafe { d.height() });
        let pts = unsafe { d.width() }.max(1) as f64;
        return (pw as f64 / pts).clamp(1.0, 3.0);
    }
    1.0
}

/// Lists capturable displays (main display first) and on-screen application windows (excluding our own).
pub fn list_sources() -> Vec<Source> {
    let Ok(content) = shareable_content() else {
        return Vec::new();
    };
    let main_id = CGMainDisplayID();
    let displays = unsafe { content.displays() };
    let mut entries: Vec<(bool, u32, Size)> = displays
        .iter()
        .map(|d| {
            let id = unsafe { d.displayID() };
            let size = display_pixel_size(id, unsafe { d.width() }, unsafe { d.height() });
            (id == main_id, id, size)
        })
        .collect();
    entries.sort_by_key(|&(is_main, _, _)| !is_main);
    let mut out: Vec<Source> = entries
        .into_iter()
        .enumerate()
        .map(|(i, (_, id, (w, h)))| Source {
            id: SourceId::Monitor(id as isize),
            label: tr!("Pantalla {} ({}×{}) {}", "Display {} ({}×{}) {}", i + 1, w, h, "").trim_end().to_owned(),
        })
        .collect();

    let self_pid = std::process::id() as libc::pid_t;
    let windows = unsafe { content.windows() };
    for w in windows.iter() {
        let on_screen = unsafe { w.isOnScreen() };
        if !on_screen {
            continue;
        }
        let frame = unsafe { w.frame() };
        if frame.size.width < 64.0 || frame.size.height < 64.0 {
            continue;
        }
        let Some(app) = (unsafe { w.owningApplication() }) else { continue };
        let pid = unsafe { app.processID() };
        if pid == self_pid {
            continue;
        }
        let app_name = unsafe { app.applicationName() }.to_string();
        if app_name.is_empty() || matches!(app_name.as_str(), "Window Server" | "Dock" | "Control Center" | "Notification Center" | "SystemUIServer") {
            continue;
        }
        let title = unsafe { w.title() }.map(|t| t.to_string()).unwrap_or_default();
        let label = if title.is_empty() || title == app_name {
            app_name
        } else {
            format!("{app_name} — {title}")
        };
        let wid = unsafe { w.windowID() };
        out.push(Source { id: SourceId::Window(wid as isize), label });
    }
    out
}

/// Whether the given `CGWindowID` is still open and capturable.
pub fn window_open(window_id: isize) -> bool {
    let Ok(content) = shareable_content() else {
        return false;
    };
    let wid = window_id as u32;
    let windows = unsafe { content.windows() };
    windows.iter().any(|w| unsafe { w.windowID() } == wid)
}

/// Running applications with visible windows whose audio can be captured individually via ScreenCaptureKit.
pub fn list_audio_apps() -> Vec<AudioApp> {
    let Ok(content) = shareable_content() else {
        return Vec::new();
    };
    let self_pid = std::process::id() as libc::pid_t;
    let windows = unsafe { content.windows() };
    let mut apps: Vec<AudioApp> = Vec::new();
    for w in windows.iter() {
        let frame = unsafe { w.frame() };
        if frame.size.width < 64.0 || frame.size.height < 64.0 {
            continue;
        }
        let Some(app) = (unsafe { w.owningApplication() }) else { continue };
        let pid = unsafe { app.processID() };
        if pid <= 0 || pid == self_pid || apps.iter().any(|a| a.pid == pid as u32) {
            continue;
        }
        let name = unsafe { app.applicationName() }.to_string();
        if name.is_empty() || matches!(name.as_str(), "Window Server" | "Dock" | "Control Center" | "Notification Center" | "SystemUIServer") {
            continue;
        }
        let title = unsafe { w.title() }.map(|t| t.to_string()).filter(|t| !t.is_empty()).unwrap_or_else(|| name.clone());
        apps.push(AudioApp { pid: pid as u32, exe: name, title });
    }
    apps.sort_by_key(|a| a.exe.to_lowercase());
    apps
}

/// Last captured frame in BGRA, kept for screenshots and `source_size()`.
struct LastFrame {
    width: u32,
    height: u32,
    bgra: Vec<u8>,
}

/// State shared between the capture stream, the audio mixer and the UI.
pub struct Shared {
    pub preview: Mutex<Option<PreviewFrame>>,
    pub preview_width: AtomicUsize,
    pub preview_hidden: AtomicBool,
    pub frames: AtomicU64,
    pub clock: Arc<Clock>,
    pub encoder_ready: Arc<AtomicBool>,
    pub encoder: Mutex<Option<Encoder>>,
    pub outputs: Arc<Mutex<Outputs>>,
    pub sizes: Mutex<Option<(Size, Size)>>,
    last_frame: Mutex<Option<LastFrame>>,
    finished: AtomicBool,
    error: Mutex<Option<String>>,
    repaint: Option<eframe::egui::Context>,
}

impl Shared {
    fn new(repaint: Option<eframe::egui::Context>) -> Self {
        Self {
            preview: Mutex::new(None),
            preview_width: AtomicUsize::new(PREVIEW_DEFAULT_WIDTH),
            preview_hidden: AtomicBool::new(false),
            frames: AtomicU64::new(0),
            clock: Arc::new(Clock::new()),
            encoder_ready: Arc::new(AtomicBool::new(false)),
            encoder: Mutex::new(None),
            outputs: Arc::default(),
            sizes: Mutex::new(None),
            last_frame: Mutex::new(None),
            finished: AtomicBool::new(false),
            error: Mutex::new(None),
            repaint,
        }
    }
}

struct HandlerState {
    shared: Arc<Shared>,
    record: Option<RecordConfig>,
    fps: u32,
    preview_interval: Option<Duration>,
    last_preview: Option<Instant>,
    stop: Arc<AtomicBool>,
}

impl HandlerState {
    fn on_sample(&mut self, sample: &CMSampleBuffer) {
        if self.stop.load(Ordering::Acquire) {
            return;
        }
        let Some(img_buf) = (unsafe { sample.image_buffer() }) else { return };
        let lock = unsafe { CVPixelBufferLockBaseAddress(&img_buf, CVPixelBufferLockFlags::ReadOnly) };
        if lock != kCVReturnSuccess {
            return;
        }

        let w = CVPixelBufferGetWidth(&img_buf) as u32;
        let h = CVPixelBufferGetHeight(&img_buf) as u32;
        let stride = CVPixelBufferGetBytesPerRow(&img_buf);
        let base = CVPixelBufferGetBaseAddress(&img_buf) as *const u8;

        if w == 0 || h == 0 || base.is_null() || stride < w as usize * 4 {
            unsafe { CVPixelBufferUnlockBaseAddress(&img_buf, CVPixelBufferLockFlags::ReadOnly) };
            return;
        }

        let data = unsafe { std::slice::from_raw_parts(base, stride * h as usize) };
        let frame = FrameRef { data, size: (w, h), stride };

        self.shared.frames.fetch_add(1, Ordering::Relaxed);

        // Save packed copy for screenshots & source_size().
        {
            let row_bytes = w as usize * 4;
            let mut packed = Vec::with_capacity(row_bytes * h as usize);
            for y in 0..h as usize {
                packed.extend_from_slice(&data[y * stride..y * stride + row_bytes]);
            }
            *self.shared.last_frame.lock().unwrap() = Some(LastFrame { width: w, height: h, bgra: packed });
        }

        // Feed encoder (creating lazily on first frame).
        if self.record.is_some() {
            if let Err(e) = self.ensure_encoder((w, h)) {
                *self.shared.error.lock().unwrap() = Some(e);
                self.shared.finished.store(true, Ordering::Release);
                unsafe { CVPixelBufferUnlockBaseAddress(&img_buf, CVPixelBufferLockFlags::ReadOnly) };
                if let Some(ctx) = &self.shared.repaint {
                    ctx.request_repaint();
                }
                return;
            }
            if let Some(enc) = self.shared.encoder.lock().unwrap().as_ref() {
                enc.push_frame(&frame);
            }
        }

        // Update preview at preview_fps.
        if let Some((pw, ph)) = self.preview_due((w, h)) {
            let rgba = downscale(data, (w as usize, h as usize), stride, (pw as usize, ph as usize));
            show_preview(&self.shared, (pw, ph), rgba);
        }

        unsafe { CVPixelBufferUnlockBaseAddress(&img_buf, CVPixelBufferLockFlags::ReadOnly) };
    }

    fn ensure_encoder(&mut self, size: Size) -> Result<(), String> {
        if self.shared.encoder.lock().unwrap().is_some() {
            return Ok(());
        }
        let rec = self.record.as_ref().ok_or("not recording")?;
        let (origin, input) = match crate::capture::recorded_area(rec.region, size)? {
            Some(r) => ((r.x, r.y), (r.width, r.height)),
            None => ((0, 0), (size.0 & !1, size.1 & !1)),
        };
        let output = rec.resolution.apply(input);
        let settings = EncoderSettings {
            origin,
            input,
            output,
            fps: self.fps,
            bitrate: rec.quality.bitrate(output.0, output.1, self.fps),
            audio: rec.audio,
            overlay: rec.overlay,
        };
        let encoder = Encoder::new(
            settings,
            self.shared.clock.clone(),
            self.shared.encoder_ready.clone(),
            self.shared.outputs.clone(),
        )?;
        *self.shared.sizes.lock().unwrap() = Some((input, output));
        *self.shared.encoder.lock().unwrap() = Some(encoder);
        Ok(())
    }

    fn preview_due(&mut self, size: Size) -> Option<Size> {
        let interval = self.preview_interval?;
        if self.shared.preview_hidden.load(Ordering::Relaxed)
            || self.last_preview.is_some_and(|t| t.elapsed() < interval)
        {
            return None;
        }
        self.last_preview = Some(Instant::now());
        let (w, h) = (size.0 as usize, size.1 as usize);
        let pw = self.shared.preview_width.load(Ordering::Relaxed).clamp(64.min(w), w);
        Some((pw as u32, (h * pw / w).max(1) as u32))
    }
}

fn show_preview(shared: &Shared, (w, h): Size, rgba: Vec<u8>) {
    let mut preview = shared.preview.lock().unwrap();
    let seq = preview.as_ref().map_or(0, |p| p.seq + 1);
    *preview = Some(PreviewFrame { size: [w as usize, h as usize], rgba, seq });
    drop(preview);
    if let Some(ctx) = &shared.repaint {
        crate::capture::repaint_for_picture(ctx);
    }
}

struct StreamHandlerIvars {
    state: Mutex<HandlerState>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[ivars = StreamHandlerIvars]
    struct StreamHandler;

    unsafe impl NSObjectProtocol for StreamHandler {}

    unsafe impl SCStreamOutput for StreamHandler {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn did_output_sample_buffer(
            &self,
            _stream: &SCStream,
            sample_buffer: &CMSampleBuffer,
            r#type: SCStreamOutputType,
        ) {
            if r#type == SCStreamOutputType::Screen
                && let Ok(mut state) = self.ivars().state.lock()
            {
                state.on_sample(sample_buffer);
            }
        }
    }

    unsafe impl SCStreamDelegate for StreamHandler {
        #[unsafe(method(stream:didStopWithError:))]
        fn did_stop_with_error(&self, _stream: &SCStream, error: &NSError) {
            if let Ok(state) = self.ivars().state.lock() {
                if !state.stop.load(Ordering::Acquire) {
                    *state.shared.error.lock().unwrap() = Some(error.localizedDescription().to_string());
                }
                state.shared.finished.store(true, Ordering::Release);
                if let Some(ctx) = &state.shared.repaint {
                    ctx.request_repaint();
                }
            }
        }
    }
);

impl StreamHandler {
    fn new(state: HandlerState) -> Retained<Self> {
        let this = Self::alloc().set_ivars(StreamHandlerIvars { state: Mutex::new(state) });
        unsafe { msg_send![super(this), init] }
    }
}

pub struct Session {
    pub shared: Arc<Shared>,
    stream: Option<SendRetained<SCStream>>,
    _handler: SendRetained<StreamHandler>,
    _queue: DispatchRetained<DispatchQueue>,
    stop: Arc<AtomicBool>,
}

impl Session {
    pub fn start(opts: SessionOptions, repaint: Option<eframe::egui::Context>) -> Result<Self, String> {
        let content = shareable_content()?;
        let displays = unsafe { content.displays() };
        let (filter, pw, ph) = match opts.source {
            SourceId::Monitor(display_id) => {
                let display_id = display_id as u32;
                let display: Retained<SCDisplay> = displays
                    .iter()
                    .find(|d| unsafe { d.displayID() } == display_id)
                    .ok_or_else(|| "selected display is no longer available".to_owned())?;
                let (pw, ph) = display_pixel_size(display_id, unsafe { display.width() }, unsafe { display.height() });
                let empty_windows = NSArray::new();
                let filter = unsafe {
                    SCContentFilter::initWithDisplay_excludingWindows(
                        SCContentFilter::alloc(),
                        &display,
                        &empty_windows,
                    )
                };
                (filter, pw, ph)
            }
            SourceId::Window(window_id) => {
                let wid = window_id as u32;
                let windows = unsafe { content.windows() };
                let window: Retained<SCWindow> = windows
                    .iter()
                    .find(|w| unsafe { w.windowID() } == wid)
                    .ok_or_else(|| "selected window is no longer available".to_owned())?;
                let frame = unsafe { window.frame() };
                let scale = backing_scale_for_displays(&displays, frame);
                let pw = ((frame.size.width * scale).round() as u32).max(2) & !1;
                let ph = ((frame.size.height * scale).round() as u32).max(2) & !1;
                let filter = unsafe {
                    SCContentFilter::initWithDesktopIndependentWindow(SCContentFilter::alloc(), &window)
                };
                (filter, pw, ph)
            }
        };

        let config = unsafe { SCStreamConfiguration::new() };
        let fps = opts.fps.max(1);
        unsafe {
            config.setWidth(pw as usize);
            config.setHeight(ph as usize);
            config.setPixelFormat(kCVPixelFormatType_32BGRA);
            config.setMinimumFrameInterval(CMTime::new(1, fps as i32));
            config.setShowsCursor(opts.cursor);
            config.setCapturesAudio(false);
            config.setQueueDepth(4);
        }

        let shared = Arc::new(Shared::new(repaint));
        let stop = Arc::new(AtomicBool::new(false));
        let handler = StreamHandler::new(HandlerState {
            shared: shared.clone(),
            record: opts.record,
            fps,
            preview_interval: (opts.preview_fps > 0)
                .then(|| Duration::from_secs_f64(1.0 / opts.preview_fps as f64)),
            last_preview: None,
            stop: stop.clone(),
        });

        let delegate = ProtocolObject::from_ref(&*handler);
        let stream = unsafe {
            SCStream::initWithFilter_configuration_delegate(
                SCStream::alloc(),
                &filter,
                &config,
                Some(delegate),
            )
        };

        let queue = DispatchQueue::new("io.github.25Dark25.ObsLite.capture", DispatchQueueAttr::SERIAL);
        let output = ProtocolObject::from_ref(&*handler);
        unsafe {
            stream
                .addStreamOutput_type_sampleHandlerQueue_error(output, SCStreamOutputType::Screen, Some(&queue))
                .map_err(|e| e.localizedDescription().to_string())?;
        }

        // Start capture synchronously with a timeout.
        let (tx, rx) = mpsc::channel::<Result<(), String>>();
        let tx = Mutex::new(Some(tx));
        let start_block = RcBlock::new(move |err: *mut NSError| {
            let Some(tx) = tx.lock().unwrap().take() else { return };
            if err.is_null() {
                let _ = tx.send(Ok(()));
            } else {
                let msg = unsafe { &*err }.localizedDescription().to_string();
                let _ = tx.send(Err(msg));
            }
        });
        unsafe {
            stream.startCaptureWithCompletionHandler(Some(&start_block));
        }
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err("timed out starting ScreenCaptureKit stream".to_owned()),
        }

        Ok(Self {
            shared,
            stream: Some(SendRetained(stream)),
            _handler: SendRetained(handler),
            _queue: queue,
            stop,
        })
    }

    pub fn is_finished(&self) -> bool {
        self.shared.finished.load(Ordering::Acquire)
    }

    pub fn source_size(&self) -> Option<Size> {
        self.shared.last_frame.lock().unwrap().as_ref().map(|f| (f.width, f.height))
    }

    pub fn snapshot(&self) -> Result<(u32, u32, Vec<u8>), String> {
        let last = self.shared.last_frame.lock().unwrap();
        let frame = last
            .as_ref()
            .ok_or_else(|| tr!("todavía no hay imagen de la fuente", "there is no image from the source yet").to_owned())?;
        let rgba = bgra_to_rgba(&frame.bgra, frame.width as usize, frame.height as usize, frame.width as usize * 4);
        Ok((frame.width, frame.height, rgba))
    }

    pub fn stop(mut self) -> (Option<Encoder>, Option<String>) {
        self.halt();
        let error = self.shared.error.lock().unwrap().take();
        (self.shared.encoder.lock().unwrap().take(), error)
    }

    fn halt(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(stream) = self.stream.take() {
            let (tx, rx) = mpsc::channel::<()>();
            let tx = Mutex::new(Some(tx));
            let stop_block = RcBlock::new(move |_err: *mut NSError| {
                if let Some(tx) = tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
            });
            unsafe {
                stream.0.stopCaptureWithCompletionHandler(Some(&stop_block));
            }
            let _ = rx.recv_timeout(Duration::from_secs(2));
        }
        self.shared.finished.store(true, Ordering::Release);
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.halt();
    }
}
