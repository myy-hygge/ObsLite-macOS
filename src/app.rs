//! UI and recording lifecycle.
//!
//! The layout follows OBS Studio (preview on top; Sources, Audio Mixer and Controls
//! docks below; status bar; Settings dialog) and uses its Yami palette and Spanish
//! wording, so OBS users find everything where they expect it.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Align2, Button, Color32, ComboBox, CornerRadius, FontId, Layout, Margin, Rect, RichText, Sense,
    Stroke, TextureHandle, TextureOptions, Vec2, pos2, vec2,
};

use crate::audio::{self, Device, Input, InputKind, METER_FLOOR, Mixer};
use crate::camera::{self, Camera, CameraConfig, CameraDevice, CameraFrame, PixelRect, Place};
use crate::capture::{self, RecordConfig, Session, SessionOptions, Source, SourceId};
use crate::platform::encoder::{Encoder, PendingFile};
use crate::config::{Config, Hotkeys, MAX_VOLUME, Quality, Region, Resolution};
use crate::hotkeys::{self, Binding, GlobalHotkeys};
use crate::i18n::{self, Language, tr};
use crate::tray::{Tray, TrayCommand, TrayState};
use crate::update::{self, Release};

const PREVIEW_FPS: u32 = 5;
const DOCK_HEIGHT: f32 = 236.0;

// OBS "Yami" theme palette.
const GREY1: Color32 = Color32::from_rgb(0x5B, 0x62, 0x73);
const GREY3: Color32 = Color32::from_rgb(0x46, 0x4B, 0x59);
const GREY4: Color32 = Color32::from_rgb(0x3C, 0x40, 0x4D);
const GREY6: Color32 = Color32::from_rgb(0x27, 0x2A, 0x33);
const GREY7: Color32 = Color32::from_rgb(0x1D, 0x1F, 0x26);
const GREY8: Color32 = Color32::from_rgb(0x13, 0x14, 0x1A);
const PRIMARY: Color32 = Color32::from_rgb(0x28, 0x4C, 0xB8);
const PRIMARY_LIGHT: Color32 = Color32::from_rgb(0x47, 0x6B, 0xD7);
const TEXT_MUTED: Color32 = Color32::from_rgb(0x96, 0x96, 0x96);
/// The mixer's icons and slider handles.
const TEXT_LIGHT: Color32 = Color32::from_rgb(0xE8, 0xEA, 0xF0);
const RED: Color32 = Color32::from_rgb(0xE3, 0x3B, 0x57);
const YELLOW: Color32 = Color32::from_rgb(0xE5, 0xAF, 0x24);
const GREEN: Color32 = Color32::from_rgb(0x37, 0xD2, 0x47);
const RED_DIM: Color32 = Color32::from_rgb(0x7D, 0x12, 0x24);
const YELLOW_DIM: Color32 = Color32::from_rgb(0x6E, 0x52, 0x0D);
const GREEN_DIM: Color32 = Color32::from_rgb(0x17, 0x64, 0x1E);
/// Widest the update dialog gets, in points; its texts wrap within it.
const MAX_DIALOG_WIDTH: f32 = 440.0;

#[derive(Clone, Copy)]
enum Action {
    ToggleRecording,
    TogglePause,
    ToggleReplay,
    SaveReplay,
    Screenshot,
    ToggleMicMute,
}

enum RecState {
    Idle,
    /// Capturing and encoding, for a recording, the replay buffer or both.
    Active { session: Session, mixer: Option<Mixer>, recording: Option<Recording>, replay: bool },
    /// The last output was stopped and the recording is being written out.
    Saving(Receiver<Result<PathBuf, String>>),
}

/// A recording in progress (the session may also be running for the replay buffer).
struct Recording;

/// Updating this copy with the new release's installer (Windows, installed copies only).
#[cfg_attr(not(windows), allow(dead_code))]
enum Updating {
    No,
    /// The installer is being downloaded and checked; then Obs Lite closes to run it.
    Downloading(Receiver<Result<PathBuf, String>>),
    /// Why it could not be done; the dialog then links to the website instead.
    Failed(String),
}

struct Status {
    text: String,
    file: Option<PathBuf>,
    error: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum SettingsPage {
    General,
    Output,
    Audio,
    Video,
    Hotkeys,
}

/// The Settings dialog edits a copy; tr!("Aceptar", "OK") applies it, tr!("Cancelar", "Cancel") discards it.
struct SettingsDialog {
    draft: Config,
    page: SettingsPage,
    /// The hotkey row waiting for a key combination.
    capturing: Option<usize>,
}

/// The webcam overlay being dragged on the preview.
struct CameraDrag {
    /// Where it was when the drag started (pixels of the recorded area).
    from: PixelRect,
    /// By its corner: resizing it rather than moving it.
    resize: bool,
    /// How far the pointer has gone, in points.
    moved: egui::Vec2,
}

impl CameraDrag {
    /// Where the overlay goes for the pointer `moved` that far (pixels) on an `area`-sized picture.
    fn place(&self, area: (u32, u32), moved: egui::Vec2) -> Place {
        let (x, y, w, h) = (self.from.0 as f32, self.from.1 as f32, self.from.2 as f32, self.from.3 as f32);
        if self.resize {
            // The corner follows the pointer, the camera keeping its aspect and its top left.
            let width = (w + (moved.x + moved.y * w / h) / 2.0).max(1.0);
            Place::at(area, (x, y), (width, width * h / w))
        } else {
            Place::at(area, (x + moved.x, y + moved.y), (w, h))
        }
    }
}

/// Process CPU usage as a share of all cores, like the OBS status bar.
struct CpuMeter {
    last: Option<(Instant, u64)>,
    percent: f64,
}

pub struct App {
    config: Config,
    sources: Vec<Source>,
    selected: Option<SourceId>,
    system_devices: Vec<Device>,
    mic_devices: Vec<Device>,
    preview: Option<Session>,
    rec: RecState,
    system: Option<Input>,
    mic: Option<Input>,
    /// Application Audio Capture, when its application is running.
    app_audio: Option<Input>,
    audio_apps: Vec<capture::AudioApp>,
    cameras: Vec<CameraDevice>,
    camera: Option<Camera>,
    camera_texture: Option<TextureHandle>,
    camera_seq: Option<u64>,
    /// The settings as last saved, and when they were last compared with them.
    saved_settings: String,
    settings_checked: Instant,
    /// The camera stopping by itself has been dealt with (see `camera_ended`).
    camera_ended_shown: bool,
    meters: [f32; 3],
    meter_db: [[f32; 2]; 3],
    meter_peak_db: [[f32; 2]; 3],
    meter_peak_hold: [[f32; 2]; 3],
    meter_last: Instant,
    /// For audio inputs to wake the UI when they start to make sound.
    ctx: egui::Context,
    /// When the window was last drawn, to tell when it is not shown (see `preview_hidden`).
    last_drawn: Instant,
    texture: Option<TextureHandle>,
    texture_seq: Option<u64>,
    /// The selected window was closed: until when a new one of the same name is looked for, and
    /// when next.
    window_gone: Option<(Instant, Instant)>,
    /// Choosing a region on the preview, and the drag in progress (start, end).
    picking_region: bool,
    /// Whether the last pass made no preview pictures (window hidden or preview disabled).
    preview_was_off: bool,
    region_drag: Option<(egui::Pos2, egui::Pos2)>,
    /// The webcam overlay being dragged on the preview (see `CameraDrag`).
    camera_drag: Option<CameraDrag>,
    status: Option<Status>,
    settings: Option<SettingsDialog>,
    cpu: CpuMeter,
    actions: Arc<Mutex<Vec<Action>>>,
    hotkeys: Option<GlobalHotkeys>,
    /// The global hotkeys are registered (see `sync_hotkeys`).
    hotkeys_bound: bool,
    /// The action of each bound hotkey, by index, shared with the hotkey handler.
    bound_actions: Arc<Mutex<Vec<Action>>>,
    /// The main window, for excluding it from capture.
    native_window: Option<isize>,
    tray: Option<Tray>,
    tray_commands: Arc<Mutex<Vec<TrayCommand>>>,
    /// Minimized to the tray.
    hidden: bool,
    /// A newer release, once the start-up check has answered.
    update: Option<Release>,
    update_check: Option<Receiver<Option<Release>>>,
    /// The dialog telling of `update` is open.
    update_dialog: bool,
    updating: Updating,
    /// Files being written in the background (a stopped recording, a replay).
    jobs: Vec<JoinHandle<Status>>,
    /// Output files named this run, which may not exist yet.
    named: HashSet<PathBuf>,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        apply_theme(&cc.egui_ctx);
        let config = Config::load();
        let font_warning = apply_language(&cc.egui_ctx, config.language, crate::platform::sys::cjk_font);
        let actions = Arc::new(Mutex::new(Vec::new()));
        let bound_actions: Arc<Mutex<Vec<Action>>> = Arc::default();
        let on_press = {
            let (actions, bound, ctx) = (actions.clone(), bound_actions.clone(), cc.egui_ctx.clone());
            move |index: usize| {
                if let Some(action) = bound.lock().unwrap().get(index).copied() {
                    actions.lock().unwrap().push(action);
                    ctx.request_repaint();
                }
            }
        };
        let (hotkeys, hotkey_error) = match GlobalHotkeys::new(on_press) {
            Ok(hotkeys) => (Some(hotkeys), None),
            Err(e) => (None, Some(e)),
        };

        let mut app = Self {
            system: None,
            mic: None,
            app_audio: None,
            audio_apps: Vec::new(),
            cameras: Vec::new(),
            camera: None,
            camera_texture: None,
            camera_seq: None,
            saved_settings: serde_json::to_string(&config).unwrap_or_default(),
            settings_checked: Instant::now(),
            camera_ended_shown: false,
            config,
            sources: Vec::new(),
            selected: None,
            system_devices: Vec::new(),
            mic_devices: Vec::new(),
            preview: None,
            rec: RecState::Idle,
            meters: [0.0; 3],
            meter_db: [[-60.0; 2]; 3],
            meter_peak_db: [[-60.0; 2]; 3],
            meter_peak_hold: [[0.0; 2]; 3],
            meter_last: Instant::now(),
            ctx: cc.egui_ctx.clone(),
            last_drawn: Instant::now(),
            texture: None,
            texture_seq: None,
            window_gone: None,
            picking_region: false,
            preview_was_off: false,
            region_drag: None,
            camera_drag: None,
            status: font_warning.map(|text| Status { text, file: None, error: true }),
            settings: None,
            cpu: CpuMeter { last: None, percent: 0.0 },
            actions,
            hotkeys,
            hotkeys_bound: false,
            bound_actions,
            native_window: crate::platform::sys::window_handle(cc),
            tray: None,
            tray_commands: Arc::new(Mutex::new(Vec::new())),
            hidden: false,
            update: None,
            update_check: None,
            update_dialog: false,
            updating: Updating::No,
            jobs: Vec::new(),
            named: HashSet::new(),
        };
        // An installer downloaded by the last update has been run by now.
        #[cfg(windows)]
        let _ = std::fs::remove_file(update::installer_path());
        // The Flatpak has no network access, for privacy; Linux users follow the Releases page.
        if cfg!(windows) && app.config.check_updates {
            let (tx, rx) = mpsc::channel();
            let ctx = cc.egui_ctx.clone();
            thread::spawn(move || {
                // Offline or rate-limited: say nothing.
                let _ = tx.send(update::newer_release().ok().flatten());
                ctx.request_repaint();
            });
            app.update_check = Some(rx);
        }
        let commands = app.tray_commands.clone();
        match Tray::new(&cc.egui_ctx, crate::ICON_RGBA, 64, move |c| commands.lock().unwrap().push(c)) {
            Ok(tray) => app.tray = Some(tray),
            Err(e) => app.set_status(tr!("Icono de la bandeja no disponible: {}", "Tray icon unavailable: {}", e), None, true),
        }
        app.apply_capture_visibility();
        app.refresh_devices();
        // The application first: desktop audio leaves it out.
        app.restart_app_audio();
        app.restart_input(InputKind::System);
        app.restart_input(InputKind::Microphone);
        app.pick_saved_source();
        app.restart_preview(&cc.egui_ctx);
        app.restart_camera(&cc.egui_ctx);
        app.bind_hotkeys();
        if let Some(e) = hotkey_error {
            app.set_status(tr!("Atajos globales no disponibles: {}", "Global hotkeys unavailable: {}", e), None, true);
        }
        // Another Obs Lite may still be writing that recording.
        if crate::config::first_instance() {
            app.recover_last_recording();
        }
        app
    }

    /// A recording Obs Lite was writing when it stopped (a crash, a power cut) is still a
    /// fragmented MP4: make it a regular one. A finished recording is left as it is.
    fn recover_last_recording(&mut self) {
        let Some(path) = self.config.last_recording.take() else { return };
        match crate::mp4::repair(&path) {
            Ok(true) => {
                let shown = crate::platform::sys::display_path(&path);
                self.set_status(tr!("Se recuperó la grabación interrumpida '{}'", "Recovered the interrupted recording '{}'", shown.display()), Some(path), false);
            }
            // Another Obs Lite is still writing it: kept, in case that one stops before finishing it.
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => self.config.last_recording = Some(path),
            _ => {}
        }
    }

    /// `path` was finished whole: there is nothing to repair at the next start. Saved with the
    /// settings on exit; if Obs Lite stops before that, the repair finds a regular file.
    fn recording_finished(&mut self, path: &Path) {
        if self.config.last_recording.as_deref() == Some(path) {
            self.config.last_recording = None;
        }
    }

    fn is_recording(&self) -> bool {
        matches!(self.rec, RecState::Active { recording: Some(_), .. })
    }

    fn is_replaying(&self) -> bool {
        matches!(self.rec, RecState::Active { replay: true, .. })
    }

    fn is_session_active(&self) -> bool {
        matches!(self.rec, RecState::Active { .. })
    }

    /// The capture session of a recording or the replay buffer.
    fn active_session(&self) -> Option<&Session> {
        match &self.rec {
            RecState::Active { session, .. } => Some(session),
            _ => None,
        }
    }

    fn is_paused(&self) -> bool {
        self.is_recording() && self.active_session().is_some_and(|s| s.shared.outputs.lock().unwrap().file_paused())
    }

    /// Recording and the encoder clock is running (pausing before that would be lost).
    fn is_live(&self) -> bool {
        self.is_recording() && self.active_session().is_some_and(|s| s.shared.encoder_ready.load(Ordering::Acquire))
    }

    /// Lists the sources again (windows come and go). The selection is left as it is: only the
    /// user changes it, and a source that went away is noticed when its capture ends.
    fn refresh_source_list(&mut self) {
        self.sources = capture::list_sources();
    }

    /// At start-up: selects the saved source, or else the first one.
    fn pick_saved_source(&mut self) {
        self.refresh_source_list();
        let wanted = self.config.source_label.as_deref();
        match self.sources.iter().find(|s| Some(s.label.as_str()) == wanted) {
            Some(saved) => self.selected = Some(saved.id),
            None => {
                self.selected = self.sources.first().map(|s| s.id);
                // A region belongs to the source it was drawn on.
                self.config.region = None;
            }
        }
    }

    fn refresh_devices(&mut self) {
        self.system_devices = audio::list_devices(InputKind::System);
        self.mic_devices = audio::list_devices(InputKind::Microphone);
    }

    /// The chosen desktop audio device, if it is connected. One that is not (unplugged, a dock not
    /// seen yet) stays chosen, to be used again once it is back; the default device is used
    /// meanwhile.
    fn system_device(&self) -> Option<&str> {
        connected(&self.config.system_device, &self.system_devices)
    }

    fn selected_source(&self) -> Option<&Source> {
        self.selected.and_then(|id| self.sources.iter().find(|s| s.id == id))
    }

    fn select_source(&mut self, ctx: &egui::Context, id: SourceId) {
        self.selected = Some(id);
        // A region belongs to the source it was drawn on.
        self.config.region = None;
        self.config.source_label = self.selected_source().map(|s| s.label.clone());
        // The last picture is of the previous source.
        self.texture = None;
        self.restart_preview(ctx);
    }

    fn set_status(&mut self, text: impl Into<String>, file: Option<PathBuf>, error: bool) {
        self.status = Some(Status { text: text.into(), file, error });
    }

    fn channel(&self, kind: InputKind) -> (bool, Option<String>, f32) {
        let c = &self.config;
        match kind {
            InputKind::System | InputKind::SystemExcept(_) => {
                (c.system_audio, self.system_device().map(str::to_owned), channel_gain(c.system_volume, c.system_muted))
            }
            InputKind::Microphone => (c.mic, connected(&c.mic_device, &self.mic_devices).map(str::to_owned), channel_gain(c.mic_volume, c.mic_muted)),
            InputKind::Application(_) => (c.app_audio.is_some(), None, channel_gain(c.app_volume, c.app_muted)),
        }
    }

    /// Captures the configured application's audio, if that application is running now.
    fn start_app_audio(&mut self) {
        self.app_audio = None;
        let Some(exe) = &self.config.app_audio else { return };
        let Some(app) = capture::list_audio_apps().into_iter().find(|a| a.exe.eq_ignore_ascii_case(exe)) else { return };
        let (_, _, gain) = self.channel(InputKind::Application(app.pid));
        self.app_audio = Some(Input::start(InputKind::Application(app.pid), None, gain, Some(self.ctx.clone())));
    }

    /// Restarts the application's capture and, when that changes what desktop audio has to
    /// leave out, desktop audio too.
    fn restart_app_audio(&mut self) {
        self.start_app_audio();
        let wanted = system_kind(self.app_audio.as_ref().map(|a| a.kind), self.system_device());
        if self.system.as_ref().is_some_and(|s| s.kind != wanted) {
            self.restart_input(InputKind::System);
        }
    }

    fn restart_input(&mut self, kind: InputKind) {
        let kind = match kind {
            InputKind::System | InputKind::SystemExcept(_) => {
                system_kind(self.app_audio.as_ref().map(|a| a.kind), self.system_device())
            }
            other => other,
        };
        let (enabled, device, gain) = self.channel(kind);
        let slot = match kind {
            InputKind::System | InputKind::SystemExcept(_) => &mut self.system,
            InputKind::Microphone => &mut self.mic,
            InputKind::Application(_) => &mut self.app_audio,
        };
        *slot = None; // release the device before reopening it
        *slot = enabled.then(|| Input::start(kind, device, gain, Some(self.ctx.clone())));
        if kind == InputKind::Microphone
            && let Some(mic) = &self.mic
        {
            mic.shared.set_denoise(self.config.mic_denoise);
        }
    }

    fn restart_camera(&mut self, ctx: &egui::Context) {
        (self.camera, self.camera_texture, self.camera_seq, self.camera_ended_shown) = (None, None, None, false);
        if let Some(c) = &self.config.camera {
            self.camera = Some(Camera::start(c.device.clone(), Some(ctx.clone())));
        }
    }

    /// The camera overlay, when a camera is configured and running.
    fn overlay(&self) -> Option<Place> {
        self.camera.as_ref().filter(|c| !c.shared.ended()).and(self.config.camera.as_ref()).map(|c| c.place)
    }

    /// A camera that stopped by itself (unplugged, say): its picture leaves a recording going on,
    /// and the user is told once.
    fn camera_ended(&mut self) {
        let Some(camera) = &self.camera else { return };
        if !camera.shared.ended() || self.camera_ended_shown {
            return;
        }
        self.camera_ended_shown = true;
        *camera.shared.sink.lock().unwrap() = None;
        let error = camera.shared.error.lock().unwrap().clone().unwrap_or_default();
        if let Some(session) = self.active_session()
            && let Some(encoder) = session.shared.encoder.lock().unwrap().as_ref()
        {
            encoder.clear_overlay();
        }
        self.set_status(tr!("La cámara se detuvo: {}", "The camera stopped: {}", error), None, true);
    }

    fn restart_preview(&mut self, ctx: &egui::Context) {
        self.preview = None;
        self.texture_seq = None;
        if self.active_session().is_some() {
            return;
        }
        #[cfg(any(windows, target_os = "macos"))]
        if let Some(SourceId::Window(w)) = self.selected
            && !capture::window_open(w)
            && !self.follow_window(ctx)
        {
            return;
        }
        self.window_gone = None;
        let Some(source) = self.selected else { return };
        let opts = SessionOptions {
            source,
            fps: PREVIEW_FPS,
            cursor: self.config.cursor,
            preview_fps: PREVIEW_FPS,
            record: None,
        };
        match Session::start(opts, Some(ctx.clone())) {
            Ok(s) => self.preview = Some(s),
            Err(e) => self.source_lost(tr!("No se pudo capturar la fuente: {}", "Could not capture the source: {}", e)),
        }
    }

    /// The selected window was closed. A game switching between full screen and a window closes
    /// its window and opens a new one with the same name, maybe a moment later: that one is
    /// selected instead. It is looked for every 250 ms for 2 s; then the source is lost.
    #[cfg(any(windows, target_os = "macos"))]
    fn follow_window(&mut self, ctx: &egui::Context) -> bool {
        // Only a window that was not there before: not another one already open with that name.
        let known: Vec<SourceId> = self.sources.iter().map(|s| s.id).collect();
        self.refresh_source_list();
        let label = self.config.source_label.as_deref();
        let new = self.sources.iter().find(|s| matches!(s.id, SourceId::Window(_)) && !known.contains(&s.id) && Some(s.label.as_str()) == label);
        if let Some(new) = new {
            self.selected = Some(new.id);
            return true;
        }
        let now = Instant::now();
        let (until, next) = self.window_gone.get_or_insert((now + Duration::from_secs(2), now));
        if now < *until {
            *next = now + Duration::from_millis(250);
            ctx.request_repaint_after(Duration::from_millis(250));
        } else {
            self.window_gone = None;
            // A message shown meanwhile, such as where the recording of that window went, stays.
            let shown = self.status.take().filter(|s| !s.error);
            self.source_lost(
                tr!("La fuente ya no está disponible. Añade otra con el botón +.", "The source is no longer available. Add another one with the + button.").into(),
            );
            if shown.is_some() {
                self.status = shown;
            }
        }
        false
    }

    /// The selected source cannot be captured (e.g. its window was closed): stop showing
    /// it as the source and drop its last frame from the preview.
    fn source_lost(&mut self, message: String) {
        self.preview = None;
        self.selected = None;
        self.texture = None;
        self.texture_seq = None;
        self.set_status(message, None, true);
    }

    fn handle(&mut self, ctx: &egui::Context, action: Action) {
        match action {
            Action::ToggleRecording => match self.rec {
                RecState::Saving(_) => {}
                RecState::Active { recording: Some(_), .. } => self.stop_recording(ctx),
                _ => self.start_recording(ctx),
            },
            Action::ToggleReplay => match self.rec {
                RecState::Saving(_) => {}
                RecState::Active { replay: true, .. } => self.stop_replay(ctx),
                _ => self.start_replay(ctx),
            },
            Action::SaveReplay => self.save_replay(ctx),
            Action::TogglePause => {
                if self.is_live()
                    && let Some(session) = self.active_session()
                {
                    let mut outputs = session.shared.outputs.lock().unwrap();
                    let paused = outputs.file_paused();
                    outputs.set_file_paused(!paused);
                }
            }
            Action::Screenshot => self.take_screenshot(ctx),
            Action::ToggleMicMute => {
                self.config.mic_muted = !self.config.mic_muted;
                if let Some(mic) = &self.mic {
                    mic.shared.set_gain(channel_gain(self.config.mic_volume, self.config.mic_muted));
                }
            }
        }
    }

    fn start_recording(&mut self, ctx: &egui::Context) {
        if let Some(problem) = self.output_dir_problem() {
            return self.set_status(problem, None, true);
        }
        if let Err(e) = std::fs::create_dir_all(&self.config.output_dir) {
            return self.set_status(tr!("No se puede usar la ruta de grabación: {}", "Cannot use the recording path: {}", e), None, true);
        }
        if !self.start_session(ctx) {
            return;
        }
        let RecState::Active { session, recording, .. } = &mut self.rec else { return };
        let path = new_output(&self.config.output_dir, None, "mp4", &mut self.named);
        session.shared.outputs.lock().unwrap().start_file(path.clone());
        *recording = Some(Recording);
        self.status = None;
        // Saved now, so the next start can repair the file if Obs Lite stops while writing it.
        self.config.last_recording = Some(path);
        self.config.save();
    }

    fn start_replay(&mut self, ctx: &egui::Context) {
        if !self.start_session(ctx) {
            return;
        }
        let RecState::Active { session, replay, .. } = &mut self.rec else { return };
        session.shared.outputs.lock().unwrap().set_replay(Some(self.config.replay_seconds));
        *replay = true;
    }

    /// Why files cannot go to the recordings folder, if they cannot.
    fn output_dir_problem(&self) -> Option<String> {
        crate::platform::sys::volatile(&self.config.output_dir).then(|| {
            tr!(
                "La ruta de grabación no está compartida con Obs Lite: lo que se guardara ahí se perdería al cerrarlo. Elige la carpeta con Examinar.",
                "The recording path is not shared with Obs Lite: anything saved there would be lost when it closes. Choose the folder with Browse."
            )
            .to_owned()
        })
    }

    /// Saves the replay buffer as a new file, in the background.
    fn save_replay(&mut self, ctx: &egui::Context) {
        let Some(session) = self.active_session().filter(|_| self.is_replaying()) else {
            return self.set_status(tr!("Inicia el búfer de repetición para poder guardar repeticiones.", "Start the replay buffer to save replays."), None, true);
        };
        if let Some(problem) = self.output_dir_problem() {
            return self.set_status(problem, None, true);
        }
        let replay = session.shared.outputs.lock().unwrap().replay();
        let replay = match replay {
            Ok(replay) => replay,
            Err(e) => return self.set_status(tr!("No se pudo guardar la repetición: {}", "Could not save the replay: {}", e), None, true),
        };
        let path = new_output(&self.config.output_dir, Some(tr!("Repetición", "Replay")), "mp4", &mut self.named);
        self.spawn_job(ctx, move || match std::fs::create_dir_all(path.parent().unwrap_or(&path)).map_err(|e| e.to_string()).and_then(|()| replay.save(path)) {
            Ok(path) => saved(tr!("Repetición guardada en '{}'", "Replay saved to '{}'", crate::platform::sys::display_path(&path).display()), path),
            Err(e) => failed(tr!("No se pudo guardar la repetición: {}", "Could not save the replay: {}", e)),
        });
    }

    /// Runs `job` on another thread; its status is shown when it ends, and exit waits for it.
    fn spawn_job(&mut self, ctx: &egui::Context, job: impl FnOnce() -> Status + Send + 'static) {
        let ctx = ctx.clone();
        self.jobs.push(thread::spawn(move || {
            let status = job();
            ctx.request_repaint();
            status
        }));
    }

    /// Starts capturing and encoding for a recording or the replay buffer, unless already
    /// doing so. Returns whether the session is running.
    fn start_session(&mut self, ctx: &egui::Context) -> bool {
        match self.rec {
            RecState::Active { .. } => return true,
            RecState::Saving(_) => return false,
            RecState::Idle => {}
        }
        let Some(source) = self.selected else {
            self.set_status(tr!("Añade una fuente con el botón + del panel Fuentes.", "Add a source with the + button in the Sources dock."), None, true);
            return false;
        };
        // One capture session at a time: the recording session also feeds the preview.
        self.preview = None;
        // A menu left open (the session started from a hotkey) would still change the sources.
        egui::Popup::close_all(ctx);

        // The application may have started, restarted or exited since, and a device that failed
        // (unplugged) may be back.
        if let Some(exe) = &self.config.app_audio {
            let running = capture::list_audio_apps().into_iter().find(|a| a.exe.eq_ignore_ascii_case(exe)).map(|a| a.pid);
            let captured = self.app_audio.as_ref().and_then(|a| match a.kind {
                InputKind::Application(pid) => Some(pid),
                _ => None,
            });
            if app_audio_stale(captured, running, input_failed(&self.app_audio)) {
                self.restart_app_audio();
            }
        }
        if input_failed(&self.system) {
            self.restart_input(InputKind::System);
        }
        if input_failed(&self.mic) {
            self.restart_input(InputKind::Microphone);
        }
        // A camera that stopped (unplugged, say) may be back.
        if self.camera.as_ref().is_some_and(|c| c.shared.ended()) {
            self.restart_camera(ctx);
        }
        let inputs: Vec<_> =
            [&self.system, &self.mic, &self.app_audio].into_iter().flatten().map(|i| i.shared.clone()).collect();
        let opts = SessionOptions {
            source,
            fps: self.config.fps,
            cursor: self.config.cursor,
            preview_fps: PREVIEW_FPS,
            record: Some(RecordConfig {
                quality: self.config.quality,
                resolution: self.config.resolution,
                audio: !inputs.is_empty(),
                region: self.config.region,
                overlay: self.overlay(),
            }),
        };
        let session = match Session::start(opts, Some(ctx.clone())) {
            Ok(s) => s,
            Err(e) => {
                self.restart_preview(ctx);
                self.set_status(tr!("No se pudo iniciar la grabación: {}", "Could not start recording: {}", e), None, true);
                return false;
            }
        };
        let mixer = (!inputs.is_empty()).then(|| {
            let shared = session.shared.clone();
            Mixer::start(inputs, shared.encoder_ready.clone(), shared.clock.clone(), move |pcm| {
                if let Some(enc) = shared.encoder.lock().unwrap().as_ref() {
                    enc.push_audio(pcm);
                }
            })
        });
        if let Some(camera) = &self.camera {
            let shared = session.shared.clone();
            *camera.shared.sink.lock().unwrap() = Some(Box::new(move |frame: &CameraFrame| {
                // Scale outside the encoder lock: audio and screen frames wait on it, and audio
                // arriving late made the encoder emit black frames.
                let size = (frame.width, frame.height);
                let Some(rect) = shared.encoder.lock().unwrap().as_ref().and_then(|e| e.overlay_rect(size)) else { return };
                let pixels = camera::resize(&frame.bgra, size, (rect.2, rect.3));
                if let Some(enc) = shared.encoder.lock().unwrap().as_ref() {
                    enc.push_overlay(rect, &pixels);
                }
            }));
        }
        self.rec = RecState::Active { session, mixer, recording: None, replay: false };
        true
    }

    fn stop_recording(&mut self, ctx: &egui::Context) {
        let RecState::Active { session, recording, replay, .. } = &mut self.rec else { return };
        if recording.is_none() {
            return;
        }
        if !*replay {
            return self.stop_session(ctx, StopReason::User);
        }
        *recording = None;
        // The replay buffer keeps the session going: only the file ends.
        let file = session.shared.outputs.lock().unwrap().take_file();
        self.set_status(tr!("Guardando grabación…", "Saving recording…"), None, false);
        self.spawn_job(ctx, move || match file.map(PendingFile::finish) {
            Some(Ok(path)) => saved(tr!("Grabación guardada en '{}'", "Recording saved to '{}'", crate::platform::sys::display_path(&path).display()), path),
            Some(Err(e)) => failed(tr!("Error al guardar la grabación: {}", "Error saving the recording: {}", e)),
            None => failed(tr!("no se capturó ningún fotograma", "no frames were captured").into()),
        });
    }

    fn stop_replay(&mut self, ctx: &egui::Context) {
        let RecState::Active { session, recording, replay, .. } = &mut self.rec else { return };
        *replay = false;
        if recording.is_none() {
            return self.stop_session(ctx, StopReason::User);
        }
        session.shared.outputs.lock().unwrap().set_replay(None);
    }

    /// Ends capture and encoding, writing out the recording if there is one.
    fn stop_session(&mut self, ctx: &egui::Context, why: StopReason) {
        let RecState::Active { session, mixer, recording, .. } = std::mem::replace(&mut self.rec, RecState::Idle) else {
            return;
        };
        drop(mixer);
        if let Some(camera) = &self.camera {
            *camera.shared.sink.lock().unwrap() = None;
        }
        let (encoder, stop_error) = session.stop();
        let reason = stop_message(&why, stop_error.as_deref(), recording.is_some());
        if recording.is_none() {
            // Only the replay buffer: nothing to write; let the encoder wind down elsewhere.
            if let Some(encoder) = encoder {
                thread::spawn(move || encoder.finish().map(PendingFile::finish));
            }
            self.restart_preview(ctx);
            if let Some(reason) = reason {
                self.set_status(reason, None, true);
            }
            return;
        }
        let (tx, rx) = mpsc::channel();
        let ctx2 = ctx.clone();
        // Finalizing the MP4 can take a moment; keep the UI responsive.
        thread::spawn(move || {
            let result = match encoder.map(Encoder::finish) {
                Some(Some(file)) => file.finish(),
                _ => Err(stop_error.unwrap_or_else(|| tr!("no se capturó ningún fotograma", "no frames were captured").into())),
            };
            let _ = tx.send(result);
            ctx2.request_repaint();
        });
        self.rec = RecState::Saving(rx);
        self.set_status(reason.unwrap_or_else(|| tr!("Guardando grabación…", "Saving recording…").into()), None, false);
    }

    fn show_window(&mut self, ctx: &egui::Context) {
        if std::mem::take(&mut self.hidden) {
            self.set_taskbar_button(true);
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
    }

    fn set_taskbar_button(&self, visible: bool) {
        if let Some(window) = self.native_window {
            crate::platform::sys::set_taskbar_button(window, visible);
        }
    }

    /// Saves the newest frame of the current source as a PNG in the recordings folder.
    /// File › Export Settings: a copy of the settings in use wherever the user chooses.
    fn export_settings(&mut self) {
        let mut dialog = rfd::FileDialog::new().set_file_name("settings.json").add_filter("JSON", &["json"]);
        if let Some(folder) = crate::config::export_folder() {
            dialog = dialog.set_directory(folder);
        }
        let Some(target) = dialog.save_file() else { return };
        match self.config.export_to(&target) {
            Ok(()) => {
                let shown = crate::platform::sys::display_path(&target);
                self.set_status(tr!("Ajustes exportados a '{}'", "Settings exported to '{}'", shown.display()), Some(target), false);
            }
            Err(e) => self.set_status(tr!("No se pudieron exportar los ajustes: {}", "Could not export the settings: {}", e), None, true),
        }
    }

    fn take_screenshot(&mut self, ctx: &egui::Context) {
        if matches!(self.rec, RecState::Saving(_)) {
            return self.set_status(tr!("Espera a que se guarde la grabación.", "Wait until the recording is saved."), None, true);
        }
        let Some(session) = self.active_session().or(self.preview.as_ref()) else {
            return self.set_status(tr!("Añade una fuente con el botón + del panel Fuentes.", "Add a source with the + button in the Sources dock."), None, true);
        };
        if let Some(problem) = self.output_dir_problem() {
            return self.set_status(problem, None, true);
        }
        let (mut width, mut height, mut rgba) = match session.snapshot() {
            Ok(image) => image,
            Err(e) => return self.set_status(tr!("No se pudo hacer la captura: {}", "Could not take the screenshot: {}", e), None, true),
        };
        let area = match capture::recorded_area(self.config.region, (width, height)) {
            Ok(area) => area,
            Err(e) => return self.set_status(tr!("No se pudo hacer la captura: {}", "Could not take the screenshot: {}", e), None, true),
        };
        if let Some(region) = area {
            rgba = capture::crop_rgba(&rgba, width, region);
            (width, height) = (region.width, region.height);
        }
        if let (Some(place), Some(camera)) = (self.overlay(), self.camera.as_ref())
            && let Some(frame) = camera.shared.latest.lock().unwrap().clone()
        {
            paste_camera(&mut rgba, width, height, &frame, place);
        }
        self.save_screenshot(ctx, width, height, rgba);
    }

    /// Writes the picture as a PNG in the recordings folder. PNG encoding of a large frame takes
    /// a moment, so it happens on another thread; exit waits for it, or the file would be left
    /// cut short.
    fn save_screenshot(&mut self, ctx: &egui::Context, width: u32, height: u32, rgba: Vec<u8>) {
        let path = new_output(&self.config.output_dir, Some(tr!("Captura", "Screenshot")), "png", &mut self.named);
        self.spawn_job(ctx, move || {
            match std::fs::create_dir_all(path.parent().unwrap_or(&path)).map_err(|e| e.to_string()).and_then(|()| capture::write_png(&path, width, height, &rgba)) {
                Ok(()) => saved(tr!("Captura guardada en '{}'", "Screenshot saved to '{}'", crate::platform::sys::display_path(&path).display()), path),
                Err(e) => failed(tr!("No se pudo guardar la captura: {}", "Could not save the screenshot: {}", e)),
            }
        });
    }

    /// Background bookkeeping; runs even while the window is minimized.
    fn poll(&mut self, ctx: &egui::Context) {
        let actions: Vec<Action> = self.actions.lock().unwrap().drain(..).collect();
        for action in actions {
            self.handle(ctx, action);
        }
        if let Some(e) = self.hotkeys.as_ref().and_then(GlobalHotkeys::take_error) {
            self.set_status(tr!("Atajos globales no disponibles: {}", "Global hotkeys unavailable: {}", e), None, true);
        }
        if let Some(rx) = &self.update_check
            && let Ok(mut release) = rx.try_recv()
        {
            // Only a copy where the installer put it can be updated by the installer.
            if let Some(release) = &mut release
                && !update::installed()
            {
                release.installer = None;
            }
            self.update_dialog = release.as_ref().is_some_and(|r| self.config.skipped_version.as_ref() != Some(&r.version));
            (self.update, self.update_check) = (release, None);
        }
        if let Updating::Downloading(rx) = &self.updating
            && let Ok(result) = rx.try_recv()
        {
            self.updating = match result {
                // Started from a hotkey or the tray while downloading: closing would end it.
                Ok(_) if self.is_session_active() => Updating::Failed(
                    tr!("Detén la grabación y el búfer de repetición primero.", "Stop the recording and the replay buffer first.").to_owned(),
                ),
                Ok(msi) => {
                    #[cfg(windows)]
                    update::install_on_exit(msi);
                    #[cfg(not(windows))]
                    let _ = msi;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    Updating::No
                }
                Err(e) => Updating::Failed(tr!("No se pudo descargar la actualización: {}", "Could not download the update: {}", e)),
            };
        }
        let commands: Vec<TrayCommand> = self.tray_commands.lock().unwrap().drain(..).collect();
        for command in commands {
            match command {
                // Settings applies a copy of the config taken when it opened, which a session started
                // now would not be in; stopping is fine.
                TrayCommand::ToggleRecording | TrayCommand::ToggleReplay if self.settings.is_some() && !self.is_session_active() => {
                    self.set_status(tr!("Cierra los ajustes para empezar.", "Close Settings to start."), None, true);
                }
                TrayCommand::ToggleRecording => self.handle(ctx, Action::ToggleRecording),
                TrayCommand::TogglePause => self.handle(ctx, Action::TogglePause),
                TrayCommand::ToggleReplay => self.handle(ctx, Action::ToggleReplay),
                TrayCommand::SaveReplay => self.handle(ctx, Action::SaveReplay),
                TrayCommand::Screenshot => self.handle(ctx, Action::Screenshot),
                TrayCommand::Show => self.show_window(ctx),
                TrayCommand::Exit => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
            }
        }
        // Minimize to tray: the window stays minimized (a hidden window would stop eframe from
        // handling hotkeys and tray clicks) and only loses its taskbar button.
        let minimized = ctx.input(|i| i.viewport().minimized);
        if self.config.minimize_to_tray && !self.hidden && minimized == Some(true) {
            self.set_taskbar_button(false);
            self.hidden = true;
        } else if self.hidden && minimized == Some(false) {
            // Restored some other way, e.g. Alt+Tab.
            self.set_taskbar_button(true);
            self.hidden = false;
        }
        let state = TrayState {
            recording: self.is_recording(),
            paused: self.is_paused(),
            replay: self.is_replaying(),
            language: i18n::current(),
        };
        if let Some(tray) = &mut self.tray {
            tray.update(state);
        }

        if let RecState::Saving(rx) = &self.rec
            && let Ok(result) = rx.try_recv()
        {
            self.rec = RecState::Idle;
            // Before the status: if the source is gone, its error must not hide where the file went.
            self.restart_preview(ctx);
            match result {
                Ok(path) => {
                    self.recording_finished(&path);
                    let msg = tr!("Grabación guardada en '{}'", "Recording saved to '{}'", crate::platform::sys::display_path(&path).display());
                    if self.config.notifications {
                        crate::platform::sys::notify(&msg);
                    }
                    self.set_status(msg, Some(path), false)
                }
                Err(e) => self.set_status(tr!("Error al guardar la grabación: {}", "Error saving the recording: {}", e), None, true),
            }
        }

        let (done, running) = std::mem::take(&mut self.jobs).into_iter().partition(JoinHandle::is_finished);
        self.jobs = running;
        for job in done {
            if let Ok(status) = job.join() {
                // A recording saved while the replay buffer goes on, a replay or a screenshot.
                if let (false, Some(path)) = (status.error, &status.file) {
                    self.recording_finished(path);
                    if self.config.notifications {
                        crate::platform::sys::notify(&status.text);
                    }
                }
                self.status = Some(status);
            }
        }

        // An encoder that failed ends the session, replay buffer included: nothing more would be
        // encoded. A recording that cannot be written (its folder, a full disk) is stopped now,
        // not when the user stops it, so the error shows right away.
        if let RecState::Active { session, recording, .. } = &self.rec {
            let outputs = session.shared.outputs.lock().unwrap();
            if let Some(e) = outputs.encoder_error().map(str::to_owned) {
                drop(outputs);
                return self.stop_session(ctx, StopReason::EncoderFailed(e));
            }
            if recording.is_some() && outputs.failed() {
                drop(outputs);
                return self.stop_recording(ctx);
            }
        }
        if self.active_session().is_some_and(Session::is_finished) {
            return self.stop_session(ctx, StopReason::Ended);
        }
        if self.preview.as_ref().is_some_and(Session::is_finished) {
            let (_, error) = self.preview.take().expect("checked").stop();
            match error {
                Some(e) => self.source_lost(tr!("No se pudo capturar la fuente: {}", "Could not capture the source: {}", e)),
                #[cfg(any(windows, target_os = "macos"))]
                None if matches!(self.selected, Some(SourceId::Window(w)) if capture::window_open(w)) => self.source_lost(
                    tr!("Windows dejó de capturar esta ventana. Usa Captura de pantalla.", "Windows stopped capturing this window. Use Display Capture instead.").into(),
                ),
                // Its window was closed: a new one of the same name is looked for.
                #[cfg(any(windows, target_os = "macos"))]
                None if matches!(self.selected, Some(SourceId::Window(_))) => self.restart_preview(ctx),
                None => self.source_lost(
                    tr!("La fuente ya no está disponible. Añade otra con el botón +.", "The source is no longer available. Add another one with the + button.").into(),
                ),
            }
        }
        if self.window_gone.is_some_and(|(_, next)| Instant::now() >= next) && self.preview.is_none() {
            self.restart_preview(ctx);
        }
        self.camera_ended();
        self.cpu.update();
    }

    fn update_camera_texture(&mut self, ctx: &egui::Context) {
        let Some(camera) = &self.camera else { return };
        // Not drawn while the preview is disabled; it catches up when enabled again.
        if !self.config.preview && !self.picking_region {
            return;
        }
        let seq = camera.shared.seq.load(Ordering::Relaxed);
        if self.camera_seq == Some(seq) {
            return;
        }
        self.camera_seq = Some(seq);
        let Some(frame) = camera.shared.latest.lock().unwrap().clone() else {
            // The camera stopped: its last picture goes.
            self.camera_texture = None;
            return;
        };
        let rgba: Vec<u8> = frame.bgra.as_chunks::<4>().0.iter().flat_map(|&[b, g, r, a]| [r, g, b, a]).collect();
        let image = egui::ColorImage::from_rgba_unmultiplied([frame.width as usize, frame.height as usize], &rgba);
        match &mut self.camera_texture {
            Some(t) => t.set(image, TextureOptions::LINEAR),
            None => self.camera_texture = Some(ctx.load_texture("camera", image, TextureOptions::LINEAR)),
        }
    }

    fn update_texture(&mut self, ctx: &egui::Context) {
        let Some(session) = self.active_session().or(self.preview.as_ref()) else { return };
        let (seq, image) = {
            let guard = session.shared.preview.lock().unwrap();
            let Some(frame) = guard.as_ref() else { return };
            if self.texture_seq == Some(frame.seq) && self.texture.is_some() {
                return;
            }
            (frame.seq, egui::ColorImage::from_rgba_unmultiplied(frame.size, &frame.rgba))
        };
        self.texture_seq = Some(seq);
        match &mut self.texture {
            Some(t) => t.set(image, TextureOptions::LINEAR),
            None => self.texture = Some(ctx.load_texture("preview", image, TextureOptions::LINEAR)),
        }
    }

    fn open_settings(&mut self) {
        self.refresh_devices();
        self.settings = Some(SettingsDialog { draft: self.config.clone(), page: SettingsPage::General, capturing: None });
        self.sync_hotkeys();
    }

    fn apply_settings(&mut self, mut new: Config) {
        new.output_dir = typed_output_dir(new.output_dir, &self.config.output_dir);
        let old = std::mem::replace(&mut self.config, new);
        let c = &self.config;
        // Also when a chosen device was plugged in or out since its input started.
        let on_other = |input: &Option<Input>, wanted: Option<&str>| input.as_ref().is_some_and(|i| i.device.as_deref() != wanted);
        let system_changed = (old.system_audio, &old.system_device) != (c.system_audio, &c.system_device) || on_other(&self.system, self.system_device());
        let mic_changed = (old.mic, &old.mic_device) != (c.mic, &c.mic_device) || on_other(&self.mic, connected(&c.mic_device, &self.mic_devices));
        if old.language != c.language {
            if let Some(warning) = apply_language(&self.ctx, c.language, crate::platform::sys::cjk_font) {
                self.set_status(warning, None, true);
            }
            // Source names are translated ("Pantalla 1" / "Display 1").
            self.refresh_source_list();
            self.config.source_label = self.selected_source().map(|s| s.label.clone());
        }
        // OK also tries again a device that failed, when no session reads it.
        let active = self.is_session_active();
        if restart_on_ok(system_changed, input_failed(&self.system), active) {
            self.restart_input(InputKind::System);
        }
        if restart_on_ok(mic_changed, input_failed(&self.mic), active) {
            self.restart_input(InputKind::Microphone);
        }
        if let Some(mic) = &self.mic {
            mic.shared.set_denoise(self.config.mic_denoise);
        }
        self.apply_capture_visibility();
        self.config.save();
    }

    /// Saves the settings once a second when they changed (a volume, a mute, the region…):
    /// signing out or shutting down Windows ends Obs Lite without its exit, which saved them.
    fn save_changed_settings(&mut self) {
        if self.settings_checked.elapsed() < Duration::from_secs(1) {
            return;
        }
        self.settings_checked = Instant::now();
        let Ok(now) = serde_json::to_string(&self.config) else { return };
        if now != self.saved_settings {
            self.config.save();
            self.saved_settings = serde_json::to_string(&self.config).unwrap_or(now);
        }
    }

    /// Registers the configured hotkeys, reporting the ones another application already uses.
    fn bind_hotkeys(&mut self) {
        self.hotkeys_bound = true;
        let Some(hotkeys) = &mut self.hotkeys else { return };
        let Hotkeys { record, pause, screenshot, mute_mic, replay, save_replay } = &self.config.hotkeys;
        let wanted = [
            (record, Action::ToggleRecording, "record", tr!("Iniciar / Detener Grabación", "Start / Stop Recording")),
            (pause, Action::TogglePause, "pause", tr!("Pausar / Reanudar Grabación", "Pause / Resume Recording")),
            (screenshot, Action::Screenshot, "screenshot", tr!("Hacer captura de pantalla", "Take Screenshot")),
            (mute_mic, Action::ToggleMicMute, "mute-mic", tr!("Silenciar / Activar Mic/Aux", "Mute / Unmute Mic/Aux")),
            (replay, Action::ToggleReplay, "replay", tr!("Iniciar / Detener búfer de repetición", "Start / Stop Replay Buffer")),
            (save_replay, Action::SaveReplay, "save-replay", tr!("Guardar repetición", "Save Replay")),
        ];
        let (bindings, actions): (Vec<Binding>, Vec<Action>) = wanted
            .into_iter()
            .filter_map(|(text, action, id, description)| {
                Some((Binding { id, description: description.to_owned(), text: text.clone()? }, action))
            })
            .unzip();
        *self.bound_actions.lock().unwrap() = actions;
        let failed = hotkeys.bind(&bindings);
        if !failed.is_empty() {
            let list = failed.join(", ");
            self.set_status(tr!("Atajos no disponibles (¿los usa otra aplicación?): {}", "Hotkeys unavailable (used by another application?): {}", list), None, true);
        }
    }

    fn unbind_hotkeys(&mut self) {
        self.hotkeys_bound = false;
        if let Some(hotkeys) = &mut self.hotkeys {
            hotkeys.unbind();
        }
    }

    /// While Settings is open the global hotkeys are let go: registered combinations never reach
    /// the window, so they could not be typed again. But not while a recording or the replay
    /// buffer runs, which locks every setting: Stop and Pause must still work from a game.
    fn sync_hotkeys(&mut self) {
        let wanted = hotkeys_wanted(self.settings.is_some(), self.is_session_active());
        if wanted != self.hotkeys_bound {
            if wanted {
                self.bind_hotkeys();
            } else {
                self.unbind_hotkeys();
            }
        }
    }

    fn apply_capture_visibility(&self) {
        if let Some(window) = self.native_window {
            crate::platform::sys::exclude_from_capture(window, self.config.hide_from_capture);
        }
    }

    // ------------------------------------------------------------------ main window

    fn menu_bar(&mut self, ui: &mut egui::Ui) {
        egui::MenuBar::new().ui(ui, |ui| {
            ui.menu_button(tr!("Archivo", "File"), |ui| {
                if ui.button(tr!("Hacer captura de pantalla", "Take Screenshot")).clicked() {
                    self.take_screenshot(ui.ctx());
                    ui.close();
                }
                if ui.button(tr!("Mostrar grabaciones", "Show Recordings")).clicked() {
                    crate::platform::sys::open_folder(&self.config.output_dir);
                    ui.close();
                }
                if ui.button(tr!("Ajustes", "Settings")).clicked() {
                    self.open_settings();
                    ui.close();
                }
                if ui.button(tr!("Exportar ajustes…", "Export Settings…")).clicked() {
                    ui.close();
                    self.export_settings();
                }
                ui.separator();
                if ui.button(tr!("Salir", "Exit")).clicked() {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
        });
    }

    fn preview_area(&mut self, ui: &mut egui::Ui) {
        let (rect, response) = ui.allocate_exact_size(ui.available_size(), Sense::click_and_drag());
        let source = self.active_session().or(self.preview.as_ref()).and_then(Session::source_size);
        let mut screenshot = false;
        response.context_menu(|ui| {
            if ui.button(tr!("Hacer captura de pantalla", "Take Screenshot")).clicked() {
                screenshot = true;
                ui.close();
            }
            if ui.checkbox(&mut self.config.preview, tr!("Habilitar vista previa", "Enable Preview")).clicked() {
                ui.close();
            }
        });
        if screenshot {
            self.take_screenshot(ui.ctx());
        }
        let painter = ui.painter_at(rect);
        let aspect = self.texture.as_ref().map_or(16.0 / 9.0, |t| t.size_vec2().x / t.size_vec2().y);
        let size = if rect.width() / rect.height() > aspect {
            vec2(rect.height() * aspect, rect.height())
        } else {
            vec2(rect.width(), rect.width() / aspect)
        };
        let canvas = Rect::from_center_size(rect.center(), size);
        // Ask for a preview as sharp as it is drawn on screen (but never larger than the source).
        if let Some(session) = self.active_session().or(self.preview.as_ref()) {
            let pixels = (canvas.width() * ui.ctx().pixels_per_point()).round() as usize;
            session.shared.preview_width.store(pixels, Ordering::Relaxed);
        }
        painter.rect_filled(canvas, 0.0, Color32::BLACK);
        if !self.config.preview && !self.picking_region && self.selected.is_some() {
            let msg = tr!("Vista previa desactivada · clic derecho para activarla", "Preview disabled · right-click to enable it");
            painter.text(canvas.center(), Align2::CENTER_CENTER, msg, FontId::proportional(15.0), TEXT_MUTED);
            return;
        }
        match &self.texture {
            Some(texture) => {
                let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
                painter.image(texture.id(), canvas, uv, Color32::WHITE);
            }
            None => {
                let msg = if self.selected.is_none() { tr!("Añade una fuente con el botón +", "Add a source with the + button") } else { "" };
                painter.text(canvas.center(), Align2::CENTER_CENTER, msg, FontId::proportional(15.0), TEXT_MUTED);
            }
        }
        let Some(source) = source.filter(|_| self.texture.is_some()) else { return };
        let area = self.config.region.and_then(|r| r.fit(source));
        let camera = self.overlay().zip(self.camera_texture.as_ref().map(|t| (t.id(), t.size())));
        if let Some((place, (texture, size))) = camera
            && !self.picking_region
        {
            // The overlay sits in the recorded area: the region, or the whole source.
            let area = area.unwrap_or(Region { x: 0, y: 0, width: source.0, height: source.1 });
            let at = camera::overlay_rect((area.width, area.height), (size[0] as u32, size[1] as u32), place);
            let rect = region_rect(Region { x: area.x + at.0, y: area.y + at.1, width: at.2, height: at.3 }, canvas, source);
            painter.image(texture, rect, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
            self.move_camera(ui, &painter, rect, at, (area.width, area.height), source.0 as f32 / canvas.width());
        }
        if self.picking_region {
            self.pick_region(ui, &response, &painter, canvas, source);
        } else if let Some(region) = self.config.region.and_then(|r| r.fit(source)) {
            outline_region(&painter, canvas, region_rect(region, canvas, source));
        }
    }

    /// Drag the webcam on the preview to move it, or its corner to resize it. `at` is where it is
    /// on the recorded `area` (pixels), drawn at `rect`; `scale` is pixels per point.
    fn move_camera(&mut self, ui: &egui::Ui, painter: &egui::Painter, rect: Rect, at: PixelRect, area: (u32, u32), scale: f32) {
        let id = ui.scope_id().with("camera overlay");
        let body = ui.interact(rect, id, Sense::drag());
        let handle = Rect::from_center_size(rect.max, vec2(12.0, 12.0));
        let corner = ui.interact(handle, id.with("corner"), Sense::drag());
        let resizing = corner.hovered() || corner.dragged();
        if body.drag_started() || corner.drag_started() {
            self.camera_drag = Some(CameraDrag { from: at, resize: corner.drag_started(), moved: egui::Vec2::ZERO });
        }
        let mut moved_to = None;
        if let Some(drag) = &mut self.camera_drag {
            drag.moved += body.drag_delta() + corner.drag_delta();
            let place = drag.place(area, drag.moved * scale);
            if let Some(camera) = &mut self.config.camera {
                camera.place = place;
                moved_to = Some(place);
            }
            if body.drag_stopped() || corner.drag_stopped() || !(body.dragged() || corner.dragged()) {
                self.camera_drag = None;
            }
        }
        // While recording or with the replay buffer on, the webcam moves there too.
        if let Some(place) = moved_to
            && let Some(session) = self.active_session()
            && let Some(encoder) = session.shared.encoder.lock().unwrap().as_ref()
        {
            encoder.set_overlay_place(place);
        }
        if resizing || self.camera_drag.as_ref().is_some_and(|d| d.resize) {
            ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeNwSe);
        } else if body.dragged() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
        } else if body.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
        }
        if body.hovered() || resizing || self.camera_drag.is_some() {
            painter.rect_stroke(rect, 0.0, Stroke::new(1.5, PRIMARY_LIGHT), egui::StrokeKind::Inside);
            painter.rect_filled(handle.shrink(2.0), 1.0, PRIMARY_LIGHT);
        }
        body.on_hover_text(tr!("Arrastra para mover la cámara; arrastra su esquina para cambiar el tamaño", "Drag to move the camera; drag its corner to resize it"));
    }

    /// Drag on the preview to choose the region to record; Escape cancels.
    fn pick_region(&mut self, ui: &egui::Ui, response: &egui::Response, painter: &egui::Painter, canvas: Rect, source: (u32, u32)) {
        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            (self.picking_region, self.region_drag) = (false, None);
            return;
        }
        let pointer = response.interact_pointer_pos();
        if response.drag_started()
            && let Some(p) = pointer
        {
            self.region_drag = Some((p, p));
        }
        if let (Some(drag), Some(p)) = (&mut self.region_drag, pointer) {
            drag.1 = p;
        }
        match self.region_drag {
            Some((start, end)) => {
                let selection = Rect::from_two_pos(start, end).intersect(canvas);
                outline_region(painter, canvas, selection);
                if response.drag_stopped() {
                    self.config.region = picked_region(self.config.region, selection, canvas, source);
                    (self.picking_region, self.region_drag) = (false, None);
                }
            }
            None => {
                painter.rect_filled(canvas, 0.0, Color32::from_black_alpha(90));
                let hint = tr!("Arrastra para elegir la región que se grabará · Esc para cancelar", "Drag to choose the region to record · Esc to cancel");
                painter.text(canvas.center(), Align2::CENTER_CENTER, hint, FontId::proportional(15.0), Color32::WHITE);
            }
        }
    }

    fn docks(&mut self, ui: &mut egui::Ui) {
        let gap = 4.0;
        let width = ui.available_width() - gap * 2.0;
        let height = ui.available_height();
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            dock(ui, tr!("Fuentes", "Sources"), vec2(width * 0.30, height), |ui| self.sources_dock(ui));
            dock(ui, tr!("Mezclador de audio", "Audio Mixer"), vec2(width * 0.44, height), |ui| self.mixer_dock(ui));
            dock(ui, tr!("Controles", "Controls"), vec2(width * 0.26, height), |ui| self.controls_dock(ui));
        });
    }

    fn sources_dock(&mut self, ui: &mut egui::Ui) {
        let recording = matches!(self.rec, RecState::Active { .. });
        let ctx = ui.ctx().clone();
        ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
            ui.add_enabled_ui(!recording, |ui| {
                ui.horizontal(|ui| {
                    let mut camera_choice = None;
                    #[cfg_attr(not(any(windows, target_os = "macos")), allow(unused_mut))]
                    let mut app_choice: Option<String> = None;
                    let add = ui.menu_button(RichText::new(" + ").strong(), |ui| {
                        let mut chosen = None;
                        // The portal's dialog lets the user pick the screen or window.
                        #[cfg(target_os = "linux")]
                        if ui.button(tr!("Captura de pantalla o ventana…", "Screen or Window Capture…")).clicked() {
                            capture::forget_choice();
                            chosen = Some(SourceId::Portal);
                        }
                        #[cfg(any(windows, target_os = "macos"))]
                        ui.menu_button(tr!("Captura de pantalla", "Display Capture"), |ui| {
                            for s in self.sources.iter().filter(|s| matches!(s.id, SourceId::Monitor(_))) {
                                if ui.button(&s.label).clicked() {
                                    chosen = Some(s.id);
                                }
                            }
                        });
                        #[cfg(any(windows, target_os = "macos"))]
                        ui.menu_button(tr!("Captura de ventana", "Window Capture"), |ui| {
                            egui::ScrollArea::vertical().max_height(420.0).show(ui, |ui| {
                                for s in self.sources.iter().filter(|s| matches!(s.id, SourceId::Window(_))) {
                                    if ui.add(egui::Button::new(&s.label).truncate()).on_hover_text(&s.label).clicked() {
                                        chosen = Some(s.id);
                                    }
                                }
                            });
                        });
                        #[cfg(any(windows, target_os = "macos"))]
                        ui.menu_button(tr!("Captura de audio de aplicación", "Application Audio Capture"), |ui| {
                            egui::ScrollArea::vertical().max_height(420.0).show(ui, |ui| {
                                for app in &self.audio_apps {
                                    let text = format!("{}  ·  {}", app.exe, app.title);
                                    if ui.add(egui::Button::new(&text).truncate()).on_hover_text(&text).clicked() {
                                        app_choice = Some(app.exe.clone());
                                    }
                                }
                            });
                        });
                        ui.menu_button(tr!("Dispositivo de captura de vídeo", "Video Capture Device"), |ui| {
                            if self.cameras.is_empty() {
                                ui.label(RichText::new(tr!("No se ha encontrado ninguna cámara", "No camera found")).color(TEXT_MUTED));
                            }
                            for device in &self.cameras {
                                if ui.button(&device.name).clicked() {
                                    camera_choice = Some(device.clone());
                                }
                            }
                        });
                        chosen
                    });
                    // Windows come and go; refresh the list each time the menu opens.
                    if add.response.clicked() {
                        self.refresh_source_list();
                        self.cameras = camera::list_devices();
                        self.audio_apps = capture::list_audio_apps();
                    }
                    if let Some(Some(id)) = add.inner {
                        self.select_source(&ctx, id);
                        ui.close();
                    }
                    add.response.on_hover_text(tr!("Añadir fuente", "Add source"));
                    if let Some(exe) = app_choice {
                        self.config.app_audio = Some(exe);
                        self.restart_app_audio();
                        ui.close();
                    }
                    if let Some(device) = camera_choice {
                        // Another camera goes where the last one was.
                        let place = self.config.camera.as_ref().map_or_else(Place::default, |c| c.place);
                        self.config.camera = Some(CameraConfig { device: device.id, name: device.name, place });
                        self.restart_camera(&ctx);
                        ui.close();
                    }
                });
            });
            ui.add_space(2.0);
            ui.with_layout(Layout::top_down(Align::Min), |ui| {
                let Some(source) = self.selected_source() else {
                    ui.label(RichText::new(tr!("No hay ninguna fuente. Pulsa + para añadir una.", "No sources. Press + to add one.")).color(TEXT_MUTED));
                    return;
                };
                let kind = match source.id {
                    SourceId::Monitor(_) => tr!("Captura de pantalla", "Display Capture"),
                    SourceId::Window(_) => tr!("Captura de ventana", "Window Capture"),
                    #[cfg(target_os = "linux")]
                    SourceId::Portal => tr!("Captura de pantalla o ventana", "Screen or Window Capture"),
                };
                // Before the label, which is often too long to show in full.
                let region = self.config.region.map_or(String::new(), |r| format!(" ({} {}×{})", tr!("región", "region"), r.width, r.height));
                let source_text = format!("{kind}{region}  ·  {}", source.label);
                // Each source's options on a right click; none while recording, which locks them.
                let row = list_row(ui, &source_text);
                if !recording {
                    row.context_menu(|ui| {
                        if ui.checkbox(&mut self.config.cursor, tr!("Capturar el cursor", "Capture Cursor")).changed() {
                            self.restart_preview(&ctx);
                        }
                        ui.separator();
                        if ui.button(tr!("Seleccionar región…", "Select Region…")).clicked() {
                            self.picking_region = true;
                            ui.close();
                        }
                        let whole = Button::new(tr!("Grabar toda la fuente", "Record Whole Source"));
                        if ui.add_enabled(self.config.region.is_some(), whole).clicked() {
                            self.config.region = None;
                            ui.close();
                        }
                    });
                }
                if let Some(exe) = self.config.app_audio.clone() {
                    ui.add_space(2.0);
                    let state = if self.app_audio.is_some() { "" } else { tr!(" (no se está ejecutando)", " (not running)") };
                    let row = list_row(ui, &format!("{}  ·  {exe}{state}", tr!("Captura de audio de aplicación", "Application Audio Capture")));
                    if !recording {
                        row.context_menu(|ui| {
                            if ui.button(tr!("Quitar audio de aplicación", "Remove Application Audio")).clicked() {
                                self.config.app_audio = None;
                                self.restart_app_audio();
                                ui.close();
                            }
                        });
                    }
                }
                if let Some(name) = self.config.camera.as_ref().map(|c| c.name.clone()) {
                    ui.add_space(2.0);
                    let error = self.camera.as_ref().and_then(|c| c.shared.error.lock().unwrap().clone());
                    let mut row = list_row(ui, &format!("{}  ·  {name}", tr!("Dispositivo de captura de vídeo", "Video Capture Device")));
                    if let Some(e) = error {
                        row = row.on_hover_text(tr!("Error de la cámara: {}", "Camera error: {}", e));
                    }
                    if !recording {
                        row.context_menu(|ui| {
                            if ui.button(tr!("Quitar cámara", "Remove Camera")).clicked() {
                                self.config.camera = None;
                                self.restart_camera(&ctx);
                                ui.close();
                            }
                        });
                    }
                }
            });
        });
    }

    fn mixer_dock(&mut self, ui: &mut egui::Ui) {
        // Three channels do not always fit the dock's height.
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| self.mixer_channels(ui));
    }

    fn mixer_channels(&mut self, ui: &mut egui::Ui) {
        let app_label = self.config.app_audio.clone().unwrap_or_default();
        let dt = self.meter_last.elapsed().as_secs_f32().clamp(0.0, 0.1);
        self.meter_last = Instant::now();
        let mut any = false;
        for i in 0..3 {
            let c = &mut self.config;
            let (label, volume, muted, input) = match i {
                0 => (tr!("Audio del escritorio", "Desktop Audio").to_owned(), &mut c.system_volume, &mut c.system_muted, &self.system),
                1 => ("Mic/Aux".to_owned(), &mut c.mic_volume, &mut c.mic_muted, &self.mic),
                _ => (app_label.clone(), &mut c.app_volume, &mut c.app_muted, &self.app_audio),
            };
            // Disabled devices are not shown, as in OBS.
            let Some(input) = input else {
                self.meters[i] = 0.0;
                self.meter_db[i] = [-60.0; 2];
                self.meter_peak_db[i] = [-60.0; 2];
                self.meter_peak_hold[i] = [0.0; 2];
                continue;
            };
            any = true;
            let gain = channel_gain(*volume, *muted);
            let (pl, pr) = input.shared.stereo_peaks();
            let stereo_peaks = [pl * gain, pr * gain];
            // OBS-style smooth exponential ballistics (magnitude integration) + peak hold per channel.
            const ATTACK_TAU: f32 = 0.045;
            const RELEASE_TAU: f32 = 0.25;
            const PEAK_FALLOFF_DB_PER_SEC: f32 = 23.53;
            let mut active_db = -60.0f32;
            for (ch, &peak) in stereo_peaks.iter().enumerate() {
                let target_db = (20.0 * peak.max(1e-6).log10()).clamp(-60.0, 0.0);
                let tau = if target_db >= self.meter_db[i][ch] { ATTACK_TAU } else { RELEASE_TAU };
                let alpha = 1.0 - (-dt / tau).exp();
                self.meter_db[i][ch] = (self.meter_db[i][ch] + (target_db - self.meter_db[i][ch]) * alpha).clamp(-60.0, 0.0);
                if self.meter_db[i][ch] < -59.9 && target_db <= -60.0 {
                    self.meter_db[i][ch] = -60.0;
                }
                if target_db >= self.meter_peak_db[i][ch] {
                    self.meter_peak_db[i][ch] = target_db;
                    self.meter_peak_hold[i][ch] = 1.5;
                } else if self.meter_peak_hold[i][ch] > 0.0 {
                    self.meter_peak_hold[i][ch] = (self.meter_peak_hold[i][ch] - dt).max(0.0);
                } else {
                    self.meter_peak_db[i][ch] =
                        (self.meter_peak_db[i][ch] - PEAK_FALLOFF_DB_PER_SEC * dt).max(self.meter_db[i][ch]).max(-60.0);
                }
                active_db = active_db.max(self.meter_db[i][ch]).max(self.meter_peak_db[i][ch]);
            }
            self.meters[i] = if active_db <= -60.0 { 0.0 } else { 10.0f32.powf(active_db / 20.0) };

            let vol_gain = channel_gain(*volume, false);
            let vol_db_text = if vol_gain <= 1e-6 {
                "-inf dB".to_owned()
            } else {
                let db = 20.0 * vol_gain.log10();
                // A drag that ends a hair off 100 % is still 0.0 dB, not -0.0.
                if db.abs() < 0.05 { "0.0 dB".to_owned() } else if db > 0.0 { format!("+{db:.1} dB") } else { format!("{db:.1} dB") }
            };

            ui.horizontal(|ui| {
                ui.label(label);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(RichText::new(vol_db_text).monospace().color(TEXT_MUTED));
                    if let Some(e) = input.shared.error() {
                        ui.label(RichText::new("Error").small().color(RED)).on_hover_text(e);
                    }
                });
            });
            meter(ui, self.meter_db[i], self.meter_peak_db[i], *muted);
            ui.horizontal(|ui| {
                let width = (ui.available_width() - 40.0).max(60.0);
                let changed = volume_slider(ui, volume, *muted, width);
                let tip = if *muted { tr!("Quitar silencio", "Unmute") } else { tr!("Silenciar", "Mute") };
                let toggled = mute_button(ui, *muted).on_hover_text(tip).clicked();
                if toggled {
                    *muted = !*muted;
                }
                if changed || toggled {
                    input.shared.set_gain(channel_gain(*volume, *muted));
                }
            });
            ui.add_space(8.0);
        }
        let limiting = matches!(&self.rec, RecState::Active { mixer: Some(mixer), .. } if mixer.limiting());
        if limiting {
            ui.label(RichText::new(tr!("Mezcla al límite: baja algún volumen", "Mix at its limit: lower a volume")).small().color(RED)).on_hover_text(tr!(
                "Los canales juntos superan el máximo. Para que no se distorsione, la grabación baja el volumen en esos momentos.",
                "The channels add up to more than the maximum. To keep it from distorting, the recording lowers the volume at those moments."
            ));
        }
        if !any {
            ui.label(RichText::new(tr!("No hay dispositivos de audio activos.\nActívalos en Ajustes › Audio.", "No active audio devices.\nEnable them in Settings › Audio.")).color(TEXT_MUTED));
        }
    }

    fn controls_dock(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let full = ui.available_width();
        let height = 30.0;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            match &self.rec {
                RecState::Idle | RecState::Active { recording: None, .. } => {
                    if ui.add_sized([full, height], Button::new(tr!("Iniciar Grabación", "Start Recording"))).on_hover_text(hotkey_hint(&self.config.hotkeys.record)).clicked() {
                        self.handle(&ctx, Action::ToggleRecording);
                    }
                }
                RecState::Active { .. } => {
                    let stop = Button::new(RichText::new(tr!("Detener Grabación", "Stop Recording")).color(Color32::WHITE)).fill(PRIMARY);
                    if ui.add_sized([full - height - 4.0, height], stop).on_hover_text(hotkey_hint(&self.config.hotkeys.record)).clicked() {
                        self.handle(&ctx, Action::ToggleRecording);
                    }
                    let paused = self.is_paused();
                    let tip = if paused { tr!("Reanudar Grabación", "Resume Recording") } else { tr!("Pausar Grabación", "Pause Recording") };
                    if icon_button(ui, if paused { Icon::Play } else { Icon::Pause }, height, self.is_live(), paused)
                        .on_hover_text(format!("{tip} {}", hotkey_hint(&self.config.hotkeys.pause)))
                        .clicked()
                    {
                        self.handle(&ctx, Action::TogglePause);
                    }
                }
                RecState::Saving(_) => {
                    ui.add_enabled(false, Button::new(tr!("Guardando…", "Saving…")).min_size(vec2(full, height)));
                }
            }
        });
        ui.add_space(2.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            let hint = hotkey_hint(&self.config.hotkeys.replay);
            let saving = matches!(self.rec, RecState::Saving(_));
            if self.is_replaying() {
                let stop = Button::new(RichText::new(tr!("Detener búfer de repetición", "Stop Replay Buffer")).color(Color32::WHITE)).fill(PRIMARY);
                if ui.add_sized([full - height - 4.0, height], stop).on_hover_text(hint).clicked() {
                    self.handle(&ctx, Action::ToggleReplay);
                }
                let tip = format!("{} {}", tr!("Guardar repetición", "Save Replay"), hotkey_hint(&self.config.hotkeys.save_replay));
                if icon_button(ui, Icon::Save, height, true, false).on_hover_text(tip).clicked() {
                    self.handle(&ctx, Action::SaveReplay);
                }
            } else {
                let start = Button::new(tr!("Iniciar búfer de repetición", "Start Replay Buffer"));
                let tip = tr!("Guarda en memoria los últimos {} s, para guardarlos cuando quieras. {}", "Keeps the last {} s in memory, to save whenever you want. {}", self.config.replay_seconds, hint);
                if ui.add_enabled_ui(!saving, |ui| ui.add_sized([full, height], start)).inner.on_hover_text(tip).clicked() {
                    self.handle(&ctx, Action::ToggleReplay);
                }
            }
        });
        ui.add_space(2.0);
        if ui.add_sized([full, height], Button::new(tr!("Ajustes", "Settings"))).clicked() {
            self.open_settings();
        }
        ui.add_space(2.0);
        if ui.add_sized([full, height], Button::new(tr!("Salir", "Exit"))).clicked() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            if let Some(status) = &self.status {
                let color = if status.error { RED } else { TEXT_MUTED };
                let label = ui.add(
                    egui::Label::new(RichText::new(&status.text).small().color(color)).truncate().sense(Sense::click()),
                );
                if let Some(file) = &status.file
                    && label.on_hover_text(tr!("Mostrar en la carpeta", "Show in folder")).clicked()
                {
                    crate::platform::sys::show_in_folder(file);
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 14.0;
                self.recording_indicator(ui);
                ui.label(RichText::new(format!("CPU: {:.1}%", self.cpu.percent)).small().color(TEXT_MUTED));
                if let Some(release) = &self.update {
                    let text = tr!("Nueva versión {} disponible", "New version {} available", release.version);
                    let link = ui.add(egui::Label::new(RichText::new(text).small().color(PRIMARY_LIGHT).underline()).sense(Sense::click()));
                    if link.clicked() {
                        self.update_dialog = true;
                    }
                }
            });
        });
    }

    fn recording_indicator(&self, ui: &mut egui::Ui) {
        if self.is_replaying() {
            ui.label(RichText::new(tr!("Búfer de repetición activo", "Replay buffer active")).small().color(PRIMARY_LIGHT));
        }
        let (Some(session), RecState::Active { recording: Some(_), .. }) = (self.active_session(), &self.rec) else {
            status_icon(ui, Icon::Record, GREY3, "00:00:00");
            return;
        };
        let shared = &session.shared;
        if !shared.encoder_ready.load(Ordering::Acquire) {
            // Hardware encoder start-up takes 0.2–1 s (more when cold); nothing is recorded yet.
            ui.label(RichText::new(tr!("Preparando…", "Starting…")).small().color(TEXT_MUTED));
            ui.spinner();
            return;
        }
        let (recorded, paused) = {
            let outputs = shared.outputs.lock().unwrap();
            (outputs.recorded(), outputs.file_paused())
        };
        let secs = recorded.as_secs();
        let time = format!("{:02}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60);
        if paused {
            status_icon(ui, Icon::Pause, YELLOW, &time);
        } else {
            status_icon(ui, Icon::Record, RED, &time);
        }
        if let Some((encoded, lagged)) = shared.encoder.lock().unwrap().as_ref().map(|e| e.stats())
            && lagged > 0
        {
            let pct = lagged as f64 * 100.0 / (encoded + lagged).max(1) as f64;
            ui.label(RichText::new(tr!("Fotogramas perdidos {} ({:.1}%)", "Dropped frames {} ({:.1}%)", lagged, pct)).small().color(YELLOW))
                .on_hover_text(tr!("El equipo no da abasto: prueba a bajar la resolución o los FPS en Ajustes › Vídeo", "This computer can't keep up: try a lower resolution or FPS in Settings › Video"));
        }
    }

    // ------------------------------------------------------------------ settings dialog

    fn settings_dialog(&mut self, ctx: &egui::Context) {
        if self.settings.is_none() {
            return;
        }
        // A recording may have started or stopped since the dialog opened.
        self.sync_hotkeys();
        let Some(dialog) = &mut self.settings else { return };
        let recording = matches!(self.rec, RecState::Active { .. });
        // Read before the dialog runs: Escape there ends the wait for a hotkey, and must not then
        // also close the dialog.
        let capturing = dialog.capturing.is_some();
        let mut decision = None;
        let response = egui::Modal::new(egui::Id::unique("settings"))
            .frame(egui::Frame::new().fill(GREY7).stroke(Stroke::new(1.0, GREY4)).corner_radius(6).inner_margin(12))
            .show(ctx, |ui| {
                ui.set_width(660.0);
                ui.heading(tr!("Ajustes", "Settings"));
                ui.add_space(8.0);
                // Fixed body size: a modal has unbounded height, so nothing may grow to fill it.
                let body = 300.0;
                ui.horizontal_top(|ui| {
                    ui.allocate_ui_with_layout(vec2(130.0, body), Layout::top_down(Align::Min), |ui| {
                        for (page, name) in [
                            (SettingsPage::General, "General"),
                            (SettingsPage::Output, tr!("Salida", "Output")),
                            (SettingsPage::Audio, "Audio"),
                            (SettingsPage::Video, tr!("Vídeo", "Video")),
                            (SettingsPage::Hotkeys, tr!("Atajos", "Hotkeys")),
                        ] {
                            let selected = dialog.page == page;
                            let button = Button::new(name)
                                .fill(if selected { PRIMARY } else { Color32::TRANSPARENT })
                                .min_size(vec2(130.0, 28.0));
                            if ui.add(button).clicked() {
                                // A hotkey wait only makes sense on its own page.
                                (dialog.page, dialog.capturing) = (page, None);
                            }
                        }
                    });
                    let (line, _) = ui.allocate_exact_size(vec2(9.0, body), Sense::hover());
                    ui.painter().vline(line.center().x, line.y_range(), Stroke::new(1.0, GREY4));
                    ui.allocate_ui_with_layout(vec2(ui.available_width(), body), Layout::top_down(Align::Min), |ui| {
                        ui.set_min_height(body);
                        if recording {
                            ui.label(RichText::new(tr!("Detén la grabación y el búfer de repetición para cambiar estos ajustes.", "Stop recording and the replay buffer to change these settings.")).color(YELLOW));
                            ui.add_space(6.0);
                        }
                        ui.add_enabled_ui(!recording, |ui| {
                            settings_page(ui, dialog, &self.system_devices, &self.mic_devices);
                        });
                    });
                });
                ui.add_space(10.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.add(Button::new(tr!("Cancelar", "Cancel")).min_size(vec2(90.0, 26.0))).clicked() {
                        decision = Some(false);
                    }
                    let ok = Button::new(RichText::new(tr!("Aceptar", "OK")).color(Color32::WHITE)).fill(PRIMARY);
                    if ui.add(ok.min_size(vec2(90.0, 26.0))).clicked() {
                        decision = Some(true);
                    }
                });
            });
        if response.should_close() && decision.is_none() && !capturing {
            decision = Some(false);
        }
        match decision {
            Some(true) => {
                let draft = self.settings.take().expect("dialog is open").draft;
                self.apply_settings(draft);
                self.sync_hotkeys();
            }
            Some(false) => {
                self.settings = None;
                self.sync_hotkeys();
            }
            None => {}
        }
    }

    /// Waits for the settings dialog to close: OK there would save its older copy of the config.
    fn update_dialog(&mut self, ctx: &egui::Context) {
        let Some(release) = self.update.as_ref().filter(|_| self.update_dialog && self.settings.is_none()) else { return };
        // An installed copy can update itself; a portable one, or after a failure, gets the website.
        let installer = release.installer.as_ref();
        let downloading = matches!(self.updating, Updating::Downloading(_));
        let busy = self.is_session_active();
        let mut skip = false;
        let mut start = None;
        let response = egui::Modal::new(egui::Id::unique("update"))
            .frame(egui::Frame::new().fill(GREY7).stroke(Stroke::new(1.0, GREY4)).corner_radius(6).inner_margin(16))
            .show(ctx, |ui| {
                // Long texts (an error from Windows) wrap instead of widening the dialog.
                ui.set_max_width(MAX_DIALOG_WIDTH);
                ui.heading(tr!("Nueva versión disponible", "New version available"));
                ui.add_space(8.0);
                ui.label(tr!(
                    "Ya está disponible Obs Lite {}. Tienes la {}.",
                    "Obs Lite {} is available. You have {}.",
                    release.version,
                    env!("CARGO_PKG_VERSION")
                ));
                match &self.updating {
                    Updating::Failed(e) => {
                        ui.add_space(6.0);
                        ui.label(RichText::new(e).color(RED));
                    }
                    _ if installer.is_some() => {
                        ui.add_space(6.0);
                        ui.label(RichText::new(tr!("Obs Lite se cierra, se actualiza y se vuelve a abrir.", "Obs Lite closes, updates and opens again.")).color(TEXT_MUTED));
                    }
                    _ => {}
                }
                ui.add_space(14.0);
                // The buttons, the widest row, set the dialog's width (it differs by language).
                ui.horizontal(|ui| {
                    ui.add_enabled_ui(!downloading, |ui| {
                        if ui.add(Button::new(tr!("No recordar", "Don't remind me")).min_size(vec2(0.0, 26.0))).clicked() {
                            skip = true;
                            ui.close();
                        }
                        if ui.add(Button::new(tr!("Cerrar", "Close")).min_size(vec2(90.0, 26.0))).clicked() {
                            ui.close();
                        }
                    });
                    match installer.filter(|_| !matches!(self.updating, Updating::Failed(_))) {
                        Some(installer) => {
                            let text = if downloading { tr!("Descargando…", "Downloading…") } else { tr!("Actualizar ahora", "Update now") };
                            let button = Button::new(RichText::new(text).color(Color32::WHITE)).fill(PRIMARY).min_size(vec2(90.0, 26.0));
                            let mut response = ui.add_enabled(!downloading && !busy, button);
                            if busy {
                                response = response.on_disabled_hover_text(tr!(
                                    "Detén la grabación y el búfer de repetición primero.",
                                    "Stop the recording and the replay buffer first."
                                ));
                            }
                            if response.clicked() {
                                start = Some(installer.clone());
                            }
                            // For whoever prefers to download it themselves.
                            let web = ui.add_enabled(!downloading, Button::new(tr!("Web", "Web")).min_size(vec2(0.0, 26.0)));
                            if web.on_hover_text(update::download_page()).clicked() {
                                open_url(update::download_page());
                                ui.close();
                            }
                        }
                        None => {
                            let download = Button::new(RichText::new(tr!("Descargar", "Download")).color(Color32::WHITE)).fill(PRIMARY);
                            if ui.add(download.min_size(vec2(90.0, 26.0))).on_hover_text(update::download_page()).clicked() {
                                open_url(update::download_page());
                                ui.close();
                            }
                        }
                    }
                });
            });
        if skip {
            self.config.skipped_version = Some(release.version.clone());
            self.config.save();
        }
        #[cfg(windows)]
        if let Some(installer) = start {
            let (tx, rx) = mpsc::channel();
            let ctx = ctx.clone();
            thread::spawn(move || {
                let _ = tx.send(update::download(&installer));
                ctx.request_repaint();
            });
            self.updating = Updating::Downloading(rx);
        }
        #[cfg(not(windows))]
        let _ = start;
        // While downloading, Escape or a click outside does not close it: it closes Obs Lite.
        if response.should_close() && !downloading {
            self.update_dialog = false;
        }
    }
}

/// Opens a web page in the default browser (only the update check, on Windows, has any).
fn open_url(url: &str) {
    #[cfg(windows)]
    crate::platform::sys::open_url(url);
    #[cfg(not(windows))]
    let _ = url;
}

fn settings_page(ui: &mut egui::Ui, dialog: &mut SettingsDialog, system: &[Device], mic: &[Device]) {
    let SettingsDialog { draft: c, page, capturing } = dialog;
    let grid = |id: &str| egui::Grid::new(id).num_columns(2).spacing([16.0, 10.0]);
    match page {
        SettingsPage::General => {
            group_title(ui, "General");
            grid("general").show(ui, |ui| {
                ui.label(tr!("Idioma", "Language"));
                let options: Vec<_> = std::iter::once(None).chain(Language::ALL.map(Some)).collect();
                // Japanese and Chinese names are boxes unless a font for them is loaded.
                let body = egui::TextStyle::Body.resolve(ui.style());
                let names = Language::ALL.map(|l| {
                    if ui.ctx().fonts_mut(|f| f.has_glyphs(&body, l.name())) { l.name() } else { l.english_name() }
                });
                let name = |l: Option<Language>| match l {
                    None => tr!("Automático (idioma del sistema)", "Automatic (system language)").to_owned(),
                    Some(l) => names[Language::ALL.iter().position(|&a| a == l).unwrap_or_default()].to_owned(),
                };
                combo(ui, "language", &mut c.language, &options, name, 260.0);
                ui.end_row();
                ui.label(tr!("Bandeja del sistema", "System Tray"));
                ui.checkbox(&mut c.minimize_to_tray, tr!("Minimizar a la bandeja del sistema", "Minimize to the system tray"));
                ui.end_row();
                ui.label(tr!("Notificaciones", "Notifications"));
                ui.checkbox(&mut c.notifications, tr!("Mostrar notificaciones", "Show notifications"));
                ui.end_row();
                // Neither applies on Linux: the Flatpak has no network access, and Wayland
                // cannot keep a window out of screen captures.
                if cfg!(windows) {
                    ui.label(tr!("Actualizaciones", "Updates"));
                    ui.checkbox(&mut c.check_updates, tr!("Buscar versiones nuevas al iniciar", "Check for new versions at startup"));
                    ui.end_row();
                    ui.label(tr!("Captura", "Capture"));
                    ui.checkbox(&mut c.hide_from_capture, tr!("Ocultar Obs Lite de la captura de pantalla", "Hide Obs Lite from screen capture"));
                    ui.end_row();
                }
            });
        }
        SettingsPage::Output => {
            group_title(ui, tr!("Grabación", "Recording"));
            grid("output").show(ui, |ui| {
                ui.label(tr!("Ruta de grabación", "Recording Path"));
                ui.horizontal(|ui| {
                    let shown = crate::platform::sys::display_path(&c.output_dir);
                    let mut path = shown.display().to_string();
                    // A folder granted through the folder picker (in the Linux sandbox) shows
                    // where it really is, which cannot be typed back in: only Browse changes it.
                    let editable = shown == c.output_dir;
                    let field = egui::TextEdit::singleline(&mut path).desired_width(290.0).interactive(editable);
                    if ui.add(field).changed() {
                        c.output_dir = PathBuf::from(path);
                    }
                    if ui.button(tr!("Examinar", "Browse")).clicked()
                        && let Some(dir) = rfd::FileDialog::new().set_directory(&c.output_dir).pick_folder()
                    {
                        c.output_dir = dir;
                    }
                });
                ui.end_row();
                ui.label(tr!("Calidad de grabación", "Recording Quality"));
                combo(ui, "quality", &mut c.quality, &Quality::ALL, |q| q.label().into(), 360.0);
                ui.end_row();
                ui.label(tr!("Formato de grabación", "Recording Format"));
                ui.label("MP4");
                ui.end_row();
                ui.label(tr!("Codificador", "Encoder"));
                ui.label(tr!("H.264 por hardware (por software si la GPU no tiene)", "Hardware H.264 (software if the GPU has none)"));
                ui.end_row();
            });
            ui.add_space(8.0);
            group_title(ui, tr!("Búfer de repetición", "Replay Buffer"));
            grid("replay").show(ui, |ui| {
                ui.label(tr!("Tiempo máximo de repetición", "Maximum Replay Time"));
                ui.add(egui::DragValue::new(&mut c.replay_seconds).range(5..=600).suffix(" s"));
                ui.end_row();
            });
        }
        SettingsPage::Audio => {
            group_title(ui, tr!("Dispositivos de audio globales", "Global Audio Devices"));
            grid("audio").show(ui, |ui| {
                ui.label(tr!("Audio del escritorio", "Desktop Audio"));
                device_combo(ui, "sysdev", &mut c.system_audio, &mut c.system_device, system);
                ui.end_row();
                ui.label(tr!("Dispositivo de audio Mic/auxiliar", "Mic/Auxiliary Audio"));
                device_combo(ui, "micdev", &mut c.mic, &mut c.mic_device, mic);
                ui.end_row();
                ui.label("");
                ui.checkbox(&mut c.mic_denoise, tr!("Supresión de ruido del micrófono (RNNoise)", "Microphone noise suppression (RNNoise)"));
                ui.end_row();
            });
        }
        SettingsPage::Video => {
            group_title(ui, tr!("Vídeo", "Video"));
            grid("video").show(ui, |ui| {
                ui.label(tr!("Resolución de salida (Escalada)", "Output (Scaled) Resolution"));
                combo(ui, "res", &mut c.resolution, &Resolution::ALL, |r| r.label().into(), 200.0);
                ui.end_row();
                ui.label(tr!("Valores comunes de FPS", "Common FPS Values"));
                combo(ui, "fps", &mut c.fps, &[30, 60], |f| f.to_string(), 200.0);
                ui.end_row();
            });
        }
        SettingsPage::Hotkeys => {
            group_title(ui, tr!("Atajos globales", "Global Hotkeys"));
            let Hotkeys { record, pause, screenshot, mute_mic, replay, save_replay } = &mut c.hotkeys;
            let rows = [
                (tr!("Iniciar / Detener Grabación", "Start / Stop Recording"), record),
                (tr!("Pausar / Reanudar Grabación", "Pause / Resume Recording"), pause),
                (tr!("Iniciar / Detener búfer de repetición", "Start / Stop Replay Buffer"), replay),
                (tr!("Guardar repetición", "Save Replay"), save_replay),
                (tr!("Hacer captura de pantalla", "Take Screenshot"), screenshot),
                (tr!("Silenciar / Activar Mic/Aux", "Mute / Unmute Mic/Aux"), mute_mic),
            ];
            grid("hotkeys").show(ui, |ui| {
                let mut slots = Vec::new();
                let mut set = None;
                for (i, (label, slot)) in rows.into_iter().enumerate() {
                    ui.label(label);
                    if hotkey_field(ui, i, slot, capturing) {
                        set = Some(i);
                    }
                    slots.push(slot);
                    ui.end_row();
                }
                if let Some(row) = set {
                    take_from_others(&mut slots, row);
                }
            });
            ui.add_space(6.0);
            ui.label(RichText::new(tr!("Funcionan aunque Obs Lite esté minimizado o en segundo plano.", "They work even when Obs Lite is minimized or in the background.")).small().color(TEXT_MUTED));
            #[cfg(target_os = "linux")]
            ui.label(
                RichText::new(tr!(
                    "El escritorio guarda los atajos: Obs Lite le propone estos, y se pueden cambiar en la configuración del sistema.",
                    "The desktop keeps the shortcuts: Obs Lite proposes these, and they can be changed in the system settings."
                ))
                .small()
                .color(TEXT_MUTED),
            );
        }
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll(ctx);
        self.save_changed_settings();
        let hidden = preview_hidden(ctx.input(|i| i.viewport().visible()), self.last_drawn.elapsed());
        // A disabled preview makes no pictures either, except while a region is being picked on it.
        let no_preview = hidden || (!self.config.preview && !self.picking_region);
        if let Some(session) = self.active_session().or(self.preview.as_ref()) {
            session.shared.preview_hidden.store(no_preview, Ordering::Relaxed);
        }
        if let Some(camera) = &self.camera {
            camera.shared.hidden.store(no_preview, Ordering::Relaxed);
        }
        // Shown again without a picture, as when the source was changed with the preview off: a
        // still source sends no new frame, so its capture starts again, which sends one.
        if self.preview_was_off && !no_preview && self.texture.is_none() {
            self.restart_preview(ctx);
        }
        self.preview_was_off = no_preview;
        // The meters fall only while drawn: hidden, they would keep the window waking 15 times a
        // second. They start again from silence when it shows.
        if hidden {
            self.meters = [0.0; 3];
            self.meter_db = [[-60.0; 2]; 3];
            self.meter_peak_db = [[-60.0; 2]; 3];
            self.meter_peak_hold = [[0.0; 2]; 3];
        }
        ctx.request_repaint_after(repaint_interval(self.active_session().is_some(), &self.meters));
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.last_drawn = Instant::now();
        let ctx = ui.ctx().clone();
        self.update_texture(&ctx);
        self.update_camera_texture(&ctx);
        let bar = egui::Frame::new().fill(GREY7).inner_margin(Margin::symmetric(8, 3));
        egui::Panel::top("menu").frame(bar).show(ui, |ui| self.menu_bar(ui));
        egui::Panel::bottom("status").frame(bar.inner_margin(Margin::symmetric(10, 4))).show(ui, |ui| self.status_bar(ui));
        egui::Panel::bottom("docks")
            .frame(egui::Frame::new().fill(GREY7).inner_margin(Margin::symmetric(4, 4)))
            .resizable(false)
            .exact_size(DOCK_HEIGHT)
            .show(ui, |ui| self.docks(ui));
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(GREY8).inner_margin(Margin::same(6)))
            .show(ui, |ui| self.preview_area(ui));
        self.settings_dialog(&ctx);
        self.update_dialog(&ctx);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        // Saved first, in case finishing the recording hangs.
        self.config.save();
        if let Some(path) = finish_on_exit(std::mem::replace(&mut self.rec, RecState::Idle)) {
            self.recording_finished(&path);
            self.config.save();
        }
        for job in self.jobs.drain(..) {
            let _ = job.join();
        }
    }
}

fn saved(text: String, file: PathBuf) -> Status {
    Status { text, file: Some(file), error: false }
}

fn failed(text: String) -> Status {
    Status { text, file: None, error: true }
}

/// Never leaves the MP4 half-written when the app closes mid-recording or mid-save. Returns the
/// recording if it was finished whole.
fn finish_on_exit(rec: RecState) -> Option<PathBuf> {
    match rec {
        RecState::Active { session, mixer, .. } => {
            drop(mixer);
            let (encoder, _) = session.stop();
            encoder?.finish()?.finish().ok()
        }
        RecState::Saving(rx) => rx.recv_timeout(Duration::from_secs(10)).ok()?.ok(),
        RecState::Idle => None,
    }
}

impl CpuMeter {
    fn update(&mut self) {
        let now = Instant::now();
        if self.last.is_some_and(|(at, _)| now.duration_since(at) < Duration::from_secs(1)) {
            return;
        }
        let Some(cpu) = crate::platform::sys::process_cpu_time() else { return };
        if let Some((at, before)) = self.last {
            let cores = thread::available_parallelism().map_or(1, |n| n.get()) as f64;
            let wall = now.duration_since(at).as_secs_f64() * 1e7; // 100 ns units
            self.percent = (cpu.saturating_sub(before)) as f64 / wall / cores * 100.0;
        }
        self.last = Some((now, cpu));
    }
}

/// Whether the window is not shown, so the capture need not make preview pictures. Windows says
/// when the window is minimized (`visible`); Wayland never does, but there the compositor stops
/// asking for frames, so the window is not drawn. A shown window draws at least once a second
/// (`repaint_interval`).
fn preview_hidden(visible: Option<bool>, since_drawn: Duration) -> bool {
    visible == Some(false) || since_drawn > Duration::from_secs(3)
}

/// How soon to draw again. Meters move at 15 fps while there is sound; the recording timer
/// counts whole seconds, so a quarter of a second keeps it on time; a silent, idle window only
/// needs the CPU figure, once a second (an input that starts to make sound wakes it at once, and
/// the preview and camera wake it for new pictures).
fn repaint_interval(active: bool, meters: &[f32]) -> Duration {
    if meters.iter().any(|m| *m > METER_FLOOR) {
        Duration::from_millis(66)
    } else if active {
        Duration::from_millis(250)
    } else {
        Duration::from_secs(1)
    }
}

/// A file in `dir` named after the current time (after `prefix`): never one that exists or was
/// named before this run, since two saves can come in the same second and files are written
/// in the background.
fn new_output(dir: &Path, prefix: Option<&str>, ext: &str, named: &mut HashSet<PathBuf>) -> PathBuf {
    let time = time_stamp(crate::platform::sys::local_time());
    let stem = prefix.map_or_else(|| time.clone(), |p| format!("{p} {time}"));
    unused_name(dir, &stem, ext, named)
}

/// A local time (year, month, day, hour, minute, second) as file names show it:
/// `2026-10-18 17-43-13`.
fn time_stamp([year, month, day, hour, minute, second]: [u32; 6]) -> String {
    format!("{year:04}-{month:02}-{day:02} {hour:02}-{minute:02}-{second:02}")
}

/// `dir/stem.ext`, or `dir/stem (2).ext` and so on if that is taken.
fn unused_name(dir: &Path, stem: &str, ext: &str, named: &mut HashSet<PathBuf>) -> PathBuf {
    let path = (1..)
        .map(|n| dir.join(if n == 1 { format!("{stem}.{ext}") } else { format!("{stem} ({n}).{ext}") }))
        .find(|p| !named.contains(p) && !p.exists())
        .expect("an unused name");
    named.insert(path.clone());
    path
}

/// A typed recording path that is empty or relative would put recordings wherever Obs Lite was
/// started from: the previous folder is kept instead.
fn typed_output_dir(typed: PathBuf, previous: &Path) -> PathBuf {
    if typed.is_absolute() { typed } else { previous.to_owned() }
}

/// The volume sliders' handle, a little smaller than egui's (9.6 at this height).
const VOLUME_HANDLE_RADIUS: f32 = 7.0;

/// A mixer volume slider `width` wide: 100 % in the middle, up to +12 dB for a quiet source, with
/// a mark at 100 %. Drawn here rather than with egui's slider, which jumps to any click: this one
/// moves only when dragged by its handle, so a stray click changes nothing, and a double click
/// goes back to 100 %. Only the handle lights up, under the pointer or dragged; the cursor stays
/// the same. With focus (Tab) the arrow keys step it. Whether it changed.
fn volume_slider(ui: &mut egui::Ui, volume: &mut f32, muted: bool, width: f32) -> bool {
    const STEP: f32 = 0.05;
    let old = *volume;
    let (rect, mut response) = ui.allocate_exact_size(vec2(width, ui.spacing().interact_size.y), egui::Sense::click_and_drag());
    let radius = VOLUME_HANDLE_RADIUS;
    let track = rect.left() + radius..=rect.right() - radius;
    let handle_x = |v: f32| egui::remap_clamp(v, 0.0..=MAX_VOLUME, track.clone());

    // Where the handle was taken, from its center, kept for the drag; none if taken beside it.
    let grab_id = response.id.with("grab");
    if response.drag_started() {
        let offset = ui.input(|i| i.pointer.press_origin()).map(|p| p.x - handle_x(old)).filter(|o| o.abs() <= radius + 2.0);
        ui.data_mut(|d| d.insert_temp(grab_id, offset));
    }
    let grab = ui.data(|d| d.get_temp::<Option<f32>>(grab_id)).flatten().filter(|_| response.dragged());
    if let (Some(offset), Some(p)) = (grab, response.interact_pointer_pos()) {
        *volume = egui::remap_clamp(p.x - offset, track.clone(), 0.0..=MAX_VOLUME);
    }
    if response.drag_stopped() {
        ui.data_mut(|d| d.remove::<Option<f32>>(grab_id));
    }
    if response.double_clicked() {
        *volume = 1.0;
    }
    if response.has_focus() {
        // The arrows step the volume instead of moving the focus.
        let filter = egui::EventFilter { horizontal_arrows: true, ..Default::default() };
        ui.memory_mut(|m| m.set_focus_lock_filter(response.id, filter));
        let steps = ui.input(|i| i.num_presses(egui::Key::ArrowRight) as f32 - i.num_presses(egui::Key::ArrowLeft) as f32);
        if steps != 0.0 {
            // On whole steps, so that 100 % stays exactly 100 %.
            *volume = ((*volume / STEP).round() + steps).clamp(0.0, MAX_VOLUME / STEP) * STEP;
        }
    }
    if *volume != old {
        response.mark_changed();
    }
    response.widget_info(|| egui::WidgetInfo::slider(true, f64::from(*volume), ""));

    let x = handle_x(*volume);
    let on_handle = response.hover_pos().is_some_and(|p| (p.x - x).abs() <= radius + 2.0);
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        let corner = ui.visuals().widgets.inactive.corner_radius;
        let y = rect.center().y;
        // The mark first, so it shows above and below the rail and the handle covers it.
        painter.line_segment([pos2(rect.center().x, y - radius), pos2(rect.center().x, y + radius)], Stroke::new(1.5, TEXT_MUTED));
        let rail_radius = ui.spacing().slider_rail_height / 2.0;
        let rail = Rect::from_min_max(pos2(rect.left(), y - rail_radius), pos2(rect.right(), y + rail_radius));
        painter.rect_filled(rail, corner, GREY7);
        painter.rect_filled(Rect::from_min_max(rail.min, pos2(x, rail.max.y)), corner, if muted { GREY3 } else { PRIMARY_LIGHT });
        let lit = grab.is_some() || on_handle || response.has_focus();
        let (fill, stroke, grow) = if lit { (GREY6, Stroke::new(1.5, Color32::WHITE), 1.0) } else { (GREY7, Stroke::new(1.0, TEXT_LIGHT), 0.0) };
        painter.circle(pos2(x, y), radius + grow, fill, stroke);
    }
    *volume != old
}

/// Slider position (0..MAX_VOLUME) to linear gain; squared for a more natural loudness curve.
fn channel_gain(volume: f32, muted: bool) -> f32 {
    if muted { 0.0 } else { volume * volume }
}

/// `id` if it is one of `devices`.
fn connected<'a>(id: &'a Option<String>, devices: &[Device]) -> Option<&'a str> {
    id.as_deref().filter(|id| devices.iter().any(|d| d.id == *id))
}

/// Desktop audio leaves out the application captured on its own (`app`), which it would
/// otherwise repeat. Leaving a process out is not tied to an output device, so with a chosen
/// one (`system_device`) desktop audio stays that device's whole output.
fn system_kind(app: Option<InputKind>, system_device: Option<&str>) -> InputKind {
    match (app, system_device) {
        (Some(InputKind::Application(pid)), None) => InputKind::SystemExcept(pid),
        _ => InputKind::System,
    }
}

/// Where `region` of a `source`-sized image falls on the preview `canvas`.
fn region_rect(region: Region, canvas: Rect, source: (u32, u32)) -> Rect {
    let scale = vec2(canvas.width() / source.0 as f32, canvas.height() / source.1 as f32);
    let min = canvas.min + vec2(region.x as f32, region.y as f32) * scale;
    Rect::from_min_size(min, vec2(region.width as f32, region.height as f32) * scale)
}

/// The region a drag over the preview picked; one too short for a region (a mis-click) leaves
/// `previous` as it was.
fn picked_region(previous: Option<Region>, selection: Rect, canvas: Rect, source: (u32, u32)) -> Option<Region> {
    region_from_rect(selection, canvas, source).or(previous)
}

/// The source region under `selection` on the preview `canvas`.
fn region_from_rect(selection: Rect, canvas: Rect, source: (u32, u32)) -> Option<Region> {
    let scale = vec2(source.0 as f32 / canvas.width(), source.1 as f32 / canvas.height());
    let min = (selection.min - canvas.min) * scale;
    let size = selection.size() * scale;
    let px = |v: f32| v.round().max(0.0) as u32;
    Region { x: px(min.x), y: px(min.y), width: px(size.x), height: px(size.y) }.fit(source)
}

/// Dims the preview outside `inner` and outlines it.
fn outline_region(painter: &egui::Painter, canvas: Rect, inner: Rect) {
    let shade = Color32::from_black_alpha(140);
    for part in [
        Rect::from_min_max(canvas.min, pos2(canvas.max.x, inner.min.y)),
        Rect::from_min_max(pos2(canvas.min.x, inner.max.y), canvas.max),
        Rect::from_min_max(pos2(canvas.min.x, inner.min.y), pos2(inner.min.x, inner.max.y)),
        Rect::from_min_max(pos2(inner.max.x, inner.min.y), pos2(canvas.max.x, inner.max.y)),
    ] {
        if part.is_positive() {
            painter.rect_filled(part, 0.0, shade);
        }
    }
    painter.rect_stroke(inner, 0.0, Stroke::new(1.5, PRIMARY_LIGHT), egui::StrokeKind::Inside);
}

/// Draws the webcam onto an RGBA screenshot where the recording would show it.
fn paste_camera(rgba: &mut [u8], width: u32, height: u32, frame: &CameraFrame, place: Place) {
    let (x, y, w, h) = camera::overlay_rect((width, height), (frame.width, frame.height), place);
    let scaled = camera::resize(&frame.bgra, (frame.width, frame.height), (w, h));
    // The overlay is at least 2×2: on a picture 1 pixel wide or high it is cut to the picture.
    let (cols, rows) = (w.min(width.saturating_sub(x)) as usize, h.min(height.saturating_sub(y)) as usize);
    if cols == 0 {
        return;
    }
    for (row, src) in scaled.chunks(w as usize * 4).enumerate().take(rows) {
        let start = ((y as usize + row) * width as usize + x as usize) * 4;
        for (dst, &[b, g, r, a]) in rgba[start..start + cols * 4].as_chunks_mut::<4>().0.iter_mut().zip(src.as_chunks::<4>().0) {
            *dst = [r, g, b, a];
        }
    }
}

/// An OBS-style dock: titled panel with a border.
fn dock(ui: &mut egui::Ui, title: &str, size: Vec2, content: impl FnOnce(&mut egui::Ui)) {
    ui.allocate_ui_with_layout(size, Layout::top_down(Align::Min), |ui| {
        egui::Frame::new().fill(GREY6).stroke(Stroke::new(1.0, GREY4)).corner_radius(4).show(ui, |ui| {
            ui.set_min_size(size - vec2(2.0, 2.0));
            ui.set_max_width(size.x - 2.0);
            egui::Frame::new().fill(GREY7).inner_margin(Margin::symmetric(8, 4)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new(title).strong());
            });
            egui::Frame::new().inner_margin(Margin::same(8)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.set_height(ui.available_height());
                content(ui);
            });
        });
    });
}

/// A selected list item, as in the OBS Sources list.
fn list_row(ui: &mut egui::Ui, text: &str) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), 26.0), Sense::click());
    ui.painter().rect_filled(rect, 3.0, PRIMARY);
    let mut job = egui::text::LayoutJob::simple_singleline(text.to_owned(), FontId::proportional(13.5), Color32::WHITE);
    job.wrap = egui::text::TextWrapping::truncate_at_width(rect.width() - 16.0);
    let galley = ui.painter().layout_job(job);
    let top = rect.center().y - galley.size().y / 2.0;
    ui.painter().galley(pos2(rect.left() + 8.0, top), galley, Color32::WHITE);
    response.on_hover_text(format!("{text}
{}", tr!("Clic derecho para ver sus opciones", "Right-click for its options")))
}

fn group_title(ui: &mut egui::Ui, title: &str) {
    ui.label(RichText::new(title).strong().size(14.0));
    ui.add_space(4.0);
}

/// OBS-style stereo volume meter: dual L/R bars with colour zones, peak hold, and dB scale.
fn meter(ui: &mut egui::Ui, db: [f32; 2], peak_db: [f32; 2], muted: bool) {
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(vec2(width, 20.0), Sense::hover());
    let bars_top = rect.top();
    let bar_h = 4.0;
    let gap = 1.0;
    let bars_bottom = bars_top + bar_h * 2.0 + gap;
    let painter = ui.painter();
    let x_of = |db: f32| rect.left() + width * ((db + 60.0) / 60.0).clamp(0.0, 1.0);
    let zones = if muted {
        [
            (-60.0, -20.0, GREY4, GREY1),
            (-20.0, -9.0, GREY4, GREY1),
            (-9.0, 0.0, GREY4, GREY1),
        ]
    } else {
        [
            (-60.0, -20.0, GREEN_DIM, GREEN),
            (-20.0, -9.0, YELLOW_DIM, YELLOW),
            (-9.0, 0.0, RED_DIM, RED),
        ]
    };
    for ch in 0..2 {
        let y0 = bars_top + ch as f32 * (bar_h + gap);
        let bar = Rect::from_min_size(pos2(rect.left(), y0), vec2(width, bar_h));
        let level = x_of(db[ch]);
        for (from, to, dim, lit) in zones {
            let zone = Rect::from_x_y_ranges(x_of(from)..=x_of(to), bar.y_range());
            painter.rect_filled(zone, 0.0, dim);
            if level > zone.left() {
                painter.rect_filled(Rect::from_x_y_ranges(zone.left()..=level.min(zone.right()), bar.y_range()), 0.0, lit);
            }
        }
        if !muted && peak_db[ch] > -60.0 {
            let px = x_of(peak_db[ch]).clamp(bar.left() + 1.0, bar.right() - 1.0);
            let peak_color = if peak_db[ch] >= -9.0 {
                RED
            } else if peak_db[ch] >= -20.0 {
                YELLOW
            } else {
                GREEN
            };
            painter.line_segment([pos2(px, bar.top()), pos2(px, bar.bottom())], Stroke::new(2.0, peak_color));
        }
    }
    for tick in [-60, -50, -40, -30, -20, -10, 0] {
        let x = x_of(tick as f32);
        painter.line_segment([pos2(x, bars_bottom + 1.0), pos2(x, bars_bottom + 3.0)], Stroke::new(1.0, GREY1));
        let align = match tick {
            -60 => Align2::LEFT_TOP,
            0 => Align2::RIGHT_TOP,
            _ => Align2::CENTER_TOP,
        };
        painter.text(pos2(x, bars_bottom + 3.0), align, tick.to_string(), FontId::proportional(9.0), TEXT_MUTED);
    }
}

#[derive(Clone, Copy)]
enum Icon {
    Record,
    Pause,
    Play,
    Save,
}

/// Draws an icon centred on `c`; drawn with shapes because the bundled fonts lack these glyphs.
fn paint_icon(painter: &egui::Painter, icon: Icon, c: egui::Pos2, s: f32, color: Color32) {
    match icon {
        Icon::Record => {
            painter.circle_filled(c, s * 0.8, color);
        }
        Icon::Pause => {
            let bar = vec2(s * 0.55, s * 1.8);
            painter.rect_filled(Rect::from_center_size(c - vec2(s * 0.45, 0.0), bar), 1.0, color);
            painter.rect_filled(Rect::from_center_size(c + vec2(s * 0.45, 0.0), bar), 1.0, color);
        }
        Icon::Play => {
            let pts = vec![c + vec2(-s * 0.7, -s), c + vec2(-s * 0.7, s), c + vec2(s, 0.0)];
            painter.add(egui::Shape::convex_polygon(pts, color, Stroke::NONE));
        }
        Icon::Save => {
            // A downward arrow onto a tray.
            let stroke = Stroke::new(1.6, color);
            painter.line_segment([c + vec2(0.0, -s), c + vec2(0.0, s * 0.35)], stroke);
            let head = vec![c + vec2(-s * 0.55, -s * 0.05), c + vec2(s * 0.55, -s * 0.05), c + vec2(0.0, s * 0.55)];
            painter.add(egui::Shape::convex_polygon(head, color, Stroke::NONE));
            painter.line_segment([c + vec2(-s, s), c + vec2(s, s)], stroke);
        }
    }
}

/// Square button with a drawn icon (the pause button next to tr!("Detener Grabación", "Stop Recording")).
fn icon_button(ui: &mut egui::Ui, icon: Icon, size: f32, enabled: bool, checked: bool) -> egui::Response {
    let button = Button::new("").min_size(vec2(size, size)).fill(if checked { PRIMARY } else { GREY4 });
    let response = ui.add_enabled(enabled, button);
    let color = if enabled { Color32::WHITE } else { TEXT_MUTED };
    paint_icon(ui.painter(), icon, response.rect.center(), 6.0, color);
    response
}

/// Speaker button that turns red with a cross when muted.
fn mute_button(ui: &mut egui::Ui, muted: bool) -> egui::Response {
    let response = ui.add(
        Button::new("")
            .min_size(vec2(28.0, 22.0))
            .corner_radius(CornerRadius::same(4))
            .fill(if muted { RED_DIM } else { GREY4 }),
    );
    let c = response.rect.center() - vec2(2.5, 0.0);
    let color = if muted { RED } else { TEXT_LIGHT };
    let painter = ui.painter();

    // Rounded speaker base + tapered cone.
    painter.rect_filled(Rect::from_min_max(c + vec2(-6.5, -2.8), c + vec2(-2.8, 2.8)), CornerRadius::same(1), color);
    let cone = vec![
        c + vec2(-3.2, -2.8),
        c + vec2(1.4, -6.2),
        c + vec2(2.0, -5.8),
        c + vec2(2.0, 5.8),
        c + vec2(1.4, 6.2),
        c + vec2(-3.2, 2.8),
    ];
    painter.add(egui::Shape::convex_polygon(cone, color, Stroke::NONE));

    if muted {
        let stroke = Stroke::new(1.8, color);
        painter.line_segment([c + vec2(5.0, -3.0), c + vec2(10.5, 3.0)], stroke);
        painter.line_segment([c + vec2(10.5, -3.0), c + vec2(5.0, 3.0)], stroke);
    } else {
        let stroke = Stroke::new(1.5, color);
        let arc_origin = c + vec2(2.2, 0.0);
        for (radius, max_angle) in [(3.6f32, 0.72f32), (6.6f32, 0.82f32)] {
            const STEPS: usize = 12;
            let pts: Vec<egui::Pos2> = (0..=STEPS)
                .map(|i| {
                    let t = i as f32 / STEPS as f32;
                    let a = -max_angle + 2.0 * max_angle * t;
                    arc_origin + vec2(a.cos() * radius, a.sin() * radius)
                })
                .collect();
            painter.add(egui::Shape::line(pts, stroke));
        }
    }
    response
}

fn status_icon(ui: &mut egui::Ui, icon: Icon, color: Color32, text: &str) {
    ui.label(RichText::new(text).small().monospace().color(if color == GREY3 { TEXT_MUTED } else { Color32::WHITE }));
    let (rect, _) = ui.allocate_exact_size(vec2(12.0, 12.0), Sense::hover());
    paint_icon(ui.painter(), icon, rect.center(), 5.0, color);
}

fn combo<T: Copy + PartialEq>(
    ui: &mut egui::Ui,
    id: &str,
    value: &mut T,
    options: &[T],
    label: impl Fn(T) -> String,
    width: f32,
) {
    ComboBox::from_id_salt(id).width(width).selected_text(label(*value)).show_ui(ui, |ui| {
        for &option in options {
            ui.selectable_value(value, option, label(option));
        }
    });
}

/// OBS-style device picker: "(Por defecto)", "Deshabilitado" or a specific device.
fn device_combo(ui: &mut egui::Ui, id: &str, enabled: &mut bool, device: &mut Option<String>, devices: &[Device]) {
    let default = tr!("(Por defecto)", "Default");
    let disabled = tr!("Deshabilitado", "Disabled");
    let current = if !*enabled {
        disabled.to_owned()
    } else {
        device
            .as_ref()
            .and_then(|id| devices.iter().find(|d| &d.id == id))
            .map_or(default.to_owned(), |d| d.name.clone())
    };
    ComboBox::from_id_salt(id).width(330.0).truncate().selected_text(current).show_ui(ui, |ui| {
        if ui.selectable_label(*enabled && device.is_none(), default).clicked() {
            (*enabled, *device) = (true, None);
        }
        if ui.selectable_label(!*enabled, disabled).clicked() {
            *enabled = false;
        }
        for d in devices {
            let selected = *enabled && device.as_deref() == Some(d.id.as_str());
            if ui.selectable_label(selected, &d.name).clicked() {
                (*enabled, *device) = (true, Some(d.id.clone()));
            }
        }
    });
}

/// Sets the interface language and the fonts it needs. The bundled fonts have no Chinese or
/// Japanese characters, so those take the system's; without one the text would be empty boxes,
/// so Obs Lite shows in English and says why.
fn apply_language(
    ctx: &egui::Context,
    choice: Option<Language>,
    cjk_font: impl FnOnce(Language) -> Option<(Vec<u8>, u32)>,
) -> Option<String> {
    let language = choice.unwrap_or_else(Language::system);
    let mut fonts = egui::FontDefinitions::default();
    let font = if language.needs_cjk_font() { cjk_font(language) } else { None };
    let found = font.is_some() || !language.needs_cjk_font();
    if let Some((bytes, index)) = font {
        fonts.font_data.insert("cjk".into(), Arc::new(egui::FontData::from_blob(Arc::new(bytes), index)));
        for family in fonts.families.values_mut() {
            family.push("cjk".into());
        }
    }
    ctx.set_fonts(fonts);
    i18n::set(if found { language } else { Language::English });
    (!found).then(|| format!("No font with {} characters was found, so Obs Lite shows in English.", language.english_name()))
}

fn apply_theme(ctx: &egui::Context) {
    let mut v = egui::Visuals::dark();
    v.panel_fill = GREY7;
    v.window_fill = GREY7;
    v.window_stroke = Stroke::new(1.0, GREY4);
    v.extreme_bg_color = GREY8;
    v.faint_bg_color = GREY6;
    v.selection.bg_fill = PRIMARY;
    v.selection.stroke = Stroke::new(1.0, Color32::WHITE);
    v.hyperlink_color = PRIMARY_LIGHT;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, GREY4);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, Color32::WHITE);
    for (w, fill) in [
        (&mut v.widgets.inactive, GREY4),
        (&mut v.widgets.hovered, GREY3),
        (&mut v.widgets.active, GREY7),
        (&mut v.widgets.open, GREY3),
    ] {
        w.bg_fill = fill;
        w.weak_bg_fill = fill;
        w.corner_radius = CornerRadius::same(4);
        w.fg_stroke = Stroke::new(1.0, Color32::WHITE);
    }
    v.widgets.inactive.bg_stroke = Stroke::NONE;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0, GREY1);
    v.widgets.active.bg_stroke = Stroke::new(1.0, PRIMARY);
    ctx.set_visuals(v);
    ctx.global_style_mut(|style| {
        style.spacing.item_spacing = vec2(6.0, 4.0);
        style.spacing.button_padding = vec2(10.0, 4.0);
        style.spacing.interact_size.y = 24.0;
    });
    ctx.set_theme(egui::ThemePreference::Dark);
}

/// "(Ctrl+Alt+R)" for tooltips, or nothing when unassigned.
fn hotkey_hint(hotkey: &Option<String>) -> String {
    hotkey.as_ref().map_or(String::new(), |h| format!("({h})"))
}

/// OBS-style hotkey field: click it, then press the combination; Escape cancels, × clears.
/// One hotkey's button; true when a new combination was just set.
fn hotkey_field(ui: &mut egui::Ui, row: usize, slot: &mut Option<String>, capturing: &mut Option<usize>) -> bool {
    let mut set = false;
    ui.horizontal(|ui| {
        let waiting = *capturing == Some(row);
        let text = if waiting {
            tr!("Pulsa una combinación…", "Press a combination…").to_owned()
        } else {
            slot.clone().unwrap_or_else(|| tr!("(ninguno)", "(none)").to_owned())
        };
        let button = Button::new(RichText::new(text).monospace()).min_size(vec2(220.0, 24.0));
        if ui.add(button.fill(if waiting { PRIMARY } else { GREY4 })).clicked() {
            *capturing = Some(row);
        }
        if ui.add_enabled(slot.is_some(), Button::new("×")).on_hover_text(tr!("Quitar", "Clear")).clicked() {
            *slot = None;
        }
        if waiting {
            // Ctrl, Alt and Shift arrive as key presses of their own before the actual key.
            let pressed = ui.input(|i| {
                i.events.iter().find_map(|e| match e {
                    egui::Event::Key { key: egui::Key::Escape, pressed: true, .. } => Some(None),
                    egui::Event::Key { key, pressed: true, modifiers, .. } => hotkeys::format(*modifiers, *key).map(Some),
                    _ => None,
                })
            });
            if let Some(text) = pressed {
                if text.is_some() {
                    *slot = text;
                    set = true;
                }
                *capturing = None;
            }
        }
    });
    set
}

/// A combination set for one action is taken from any other that had it: the system would
/// refuse the second registration, and blame another application.
fn take_from_others(slots: &mut [&mut Option<String>], row: usize) {
    let taken = slots[row].clone();
    for (i, slot) in slots.iter_mut().enumerate() {
        if i != row && **slot == taken {
            **slot = None;
        }
    }
}

/// An audio input that stopped with an error (its device was unplugged, say).
fn input_failed(input: &Option<Input>) -> bool {
    input.as_ref().is_some_and(|i| i.shared.error().is_some())
}

/// Whether OK in Settings restarts an audio input: its device changed, or it failed (unplugged,
/// then plugged back in). Not while recording: the mixer reads the inputs it started with, so a
/// new one would move the meter while the recording stayed silent. Starting the next session
/// tries a failed input again.
fn restart_on_ok(changed: bool, failed: bool, session_active: bool) -> bool {
    !session_active && (changed || failed)
}

/// Whether the global hotkeys should be registered (see `App::sync_hotkeys`).
fn hotkeys_wanted(settings_open: bool, session_active: bool) -> bool {
    !settings_open || session_active
}

/// Whether the application's audio has to be captured again: the process captured is not the
/// one running now (the application started, restarted or exited since), or its capture failed.
fn app_audio_stale(captured: Option<u32>, running: Option<u32>, failed: bool) -> bool {
    captured != running || failed
}

/// Why a recording session is stopped.
enum StopReason {
    /// The user stopped it.
    User,
    /// The capture ended by itself: the source went away, or it failed.
    Ended,
    /// The encoder failed.
    EncoderFailed(String),
}

/// What the status line says when a session stops, given the error the capture ended with
/// (if any) and whether a recording is being saved; `None` keeps the usual messages.
fn stop_message(why: &StopReason, capture_error: Option<&str>, recording: bool) -> Option<String> {
    match (why, capture_error) {
        // A recording being saved says what went wrong once it is saved.
        (StopReason::User, _) | (StopReason::EncoderFailed(_), _) if recording => None,
        (StopReason::User, _) => None,
        (StopReason::EncoderFailed(e), _) => Some(tr!("Búfer de repetición detenido: {}", "Replay buffer stopped: {}", e)),
        // E.g. the encoder could not be made for the first frame.
        (StopReason::Ended, Some(e)) if recording => Some(tr!("La captura se detuvo: {}; guardando…", "Capture stopped: {}; saving…", e)),
        (StopReason::Ended, Some(e)) => {
            Some(tr!("La captura se detuvo: {}; búfer de repetición detenido.", "Capture stopped: {}; replay buffer stopped.", e))
        }
        (StopReason::Ended, None) if recording => {
            Some(tr!("La fuente dejó de estar disponible; guardando…", "The source is no longer available; saving…").into())
        }
        (StopReason::Ended, None) => Some(
            tr!("La fuente dejó de estar disponible; búfer de repetición detenido.", "The source is no longer available; replay buffer stopped.")
                .into(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use super::*;

    /// The interface language is global; tests that depend on it take this lock.
    use crate::i18n::TEST_LOCK as LANGUAGE;

    fn test_app() -> App {
        App {
            config: Config::default(),
            sources: Vec::new(),
            selected: None,
            system_devices: Vec::new(),
            mic_devices: Vec::new(),
            preview: None,
            rec: RecState::Idle,
            system: None,
            mic: None,
            app_audio: None,
            audio_apps: Vec::new(),
            cameras: Vec::new(),
            camera: None,
            camera_texture: None,
            camera_seq: None,
            saved_settings: String::new(),
            settings_checked: Instant::now(),
            camera_ended_shown: false,
            meters: [0.0; 3],
            meter_db: [[-60.0; 2]; 3],
            meter_peak_db: [[-60.0; 2]; 3],
            meter_peak_hold: [[0.0; 2]; 3],
            meter_last: Instant::now(),
            ctx: egui::Context::default(),
            last_drawn: Instant::now(),
            texture: None,
            texture_seq: None,
            window_gone: None,
            picking_region: false,
            preview_was_off: false,
            region_drag: None,
            camera_drag: None,
            status: None,
            settings: None,
            cpu: CpuMeter { last: None, percent: 0.0 },
            actions: Arc::new(Mutex::new(Vec::new())),
            hotkeys: None,
            hotkeys_bound: false,
            bound_actions: Arc::default(),
            native_window: None,
            tray: None,
            tray_commands: Arc::new(Mutex::new(Vec::new())),
            hidden: false,
            update: None,
            update_check: None,
            update_dialog: false,
            updating: Updating::No,
            jobs: Vec::new(),
            named: HashSet::new(),
        }
    }

    #[test]
    fn a_selection_on_the_preview_maps_to_source_pixels() {
        // A 200×100 preview of a 1920×960 source.
        let canvas = Rect::from_min_size(pos2(100.0, 50.0), vec2(200.0, 100.0));
        let selection = Rect::from_min_max(pos2(150.0, 75.0), pos2(250.0, 125.0));
        let region = region_from_rect(selection, canvas, (1920, 960)).unwrap();
        assert_eq!(region, Region { x: 480, y: 240, width: 960, height: 480 });
        assert_eq!(region_rect(region, canvas, (1920, 960)), selection);
        // A click without a drag selects nothing.
        let click = Rect::from_min_max(pos2(150.0, 75.0), pos2(150.5, 75.5));
        assert_eq!(region_from_rect(click, canvas, (1920, 960)), None);
    }

    #[test]
    fn a_drag_too_short_for_a_region_keeps_the_one_there_was() {
        let canvas = Rect::from_min_size(pos2(100.0, 50.0), vec2(200.0, 100.0));
        let previous = Some(Region { x: 0, y: 0, width: 800, height: 600 });
        // A mis-click while choosing another region lost it, and nothing said so.
        let click = Rect::from_min_max(pos2(150.0, 75.0), pos2(150.5, 75.5));
        assert_eq!(picked_region(previous, click, canvas, (1920, 960)), previous);
        let drag = Rect::from_min_max(pos2(150.0, 75.0), pos2(250.0, 125.0));
        assert_eq!(picked_region(previous, drag, canvas, (1920, 960)), Some(Region { x: 480, y: 240, width: 960, height: 480 }));
    }

    #[test]
    fn exit_waits_for_the_screenshot_being_written() {
        let dir = std::env::temp_dir().join(format!("obs-lite-shot-{}", std::process::id()));
        let mut app = test_app();
        app.config.output_dir = dir.clone();
        app.save_screenshot(&egui::Context::default(), 2, 2, vec![255; 2 * 2 * 4]);
        // Exiting right after taking a screenshot left a PNG cut short: the thread writing it
        // was not one exit waits for.
        assert_eq!(app.jobs.len(), 1, "not a job exit waits for");
        let status = app.jobs.pop().unwrap().join().unwrap();
        let png = std::fs::read_dir(&dir).unwrap().next().expect("a screenshot").unwrap().path();
        let decoded = png::Decoder::new(std::io::BufReader::new(std::fs::File::open(&png).unwrap())).read_info();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(!status.error, "{}", status.text);
        assert_eq!(status.file.as_deref(), Some(png.as_path()));
        assert_eq!(decoded.unwrap().info().width, 2);
    }

    #[test]
    fn exit_waits_for_the_recording_being_saved() {
        let (tx, rx) = mpsc::channel();
        let saved = Arc::new(AtomicBool::new(false));
        let saver = thread::spawn({
            let saved = saved.clone();
            move || {
                thread::sleep(Duration::from_millis(100));
                saved.store(true, Ordering::SeqCst);
                let _ = tx.send(Ok(PathBuf::from("rec.mp4")));
            }
        });
        assert_eq!(finish_on_exit(RecState::Saving(rx)), Some(PathBuf::from("rec.mp4")));
        assert!(saved.load(Ordering::SeqCst), "exited before the recording was finalized");
        saver.join().unwrap();
    }

    #[test]
    fn a_volume_or_mute_change_is_saved_without_waiting_for_exit() {
        let mut app = test_app();
        app.saved_settings = serde_json::to_string(&app.config).unwrap();
        // Signing out or shutting down Windows ends Obs Lite without its exit, which saved them.
        app.config.mic_muted = true;
        app.config.system_volume = 0.25;
        app.settings_checked -= Duration::from_secs(2);
        app.save_changed_settings();
        let saved = Config::load();
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join(format!("obs-lite-test-{}", std::process::id())));
        assert!(saved.mic_muted && saved.system_volume == 0.25, "not saved");
    }

    #[test]
    fn ok_in_settings_does_not_swap_an_input_the_recording_reads() {
        // The mixer reads the inputs it was started with: a new one would move the meter while
        // the recording stays silent. The device is tried again when the next session starts.
        assert!(!restart_on_ok(false, true, true));
        assert!(restart_on_ok(false, true, false), "an input that failed is tried again");
        assert!(restart_on_ok(true, false, false));
        assert!(!restart_on_ok(false, false, false));
    }

    #[test]
    fn dragging_the_webcam_moves_or_resizes_it() {
        let area = (1920, 1080);
        let from = camera::overlay_rect(area, (640, 480), Place::default());
        // Moved 600 pixels left and 300 up, the size kept.
        let drag = CameraDrag { from, resize: false, moved: egui::Vec2::ZERO };
        let moved = camera::overlay_rect(area, (640, 480), drag.place(area, egui::vec2(-600.0, -300.0)));
        assert_eq!((moved.0, moved.1, moved.2, moved.3), (from.0 - 600, from.1 - 300, from.2, from.3));
        // By its corner, 192 pixels wider: the top left stays, the aspect too.
        let drag = CameraDrag { from: (100, 100, 576, 432), resize: true, moved: egui::Vec2::ZERO };
        let resized = camera::overlay_rect(area, (640, 480), drag.place(area, egui::vec2(192.0, 144.0)));
        assert_eq!(resized, (100, 100, 768, 576));
    }

    #[test]
    fn hotkeys_stay_registered_while_settings_are_locked() {
        // Settings open while recording: everything there is locked, and Stop and Pause must
        // still work from a game.
        assert!(hotkeys_wanted(true, true));
        // Settings open otherwise: let go, so a combination can be typed there.
        assert!(!hotkeys_wanted(true, false));
        assert!(hotkeys_wanted(false, false));
        let mut app = test_app();
        app.settings = Some(SettingsDialog { draft: Config::default(), page: SettingsPage::General, capturing: None });
        app.sync_hotkeys();
        assert!(!app.hotkeys_bound);
        app.settings = None;
        app.sync_hotkeys();
        assert!(app.hotkeys_bound);
    }

    #[test]
    fn a_camera_that_stopped_is_left_out_and_the_user_told() {
        let _language = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        let ctx = egui::Context::default();
        let mut app = test_app();
        app.config.camera = Some(CameraConfig { device: "cam".into(), name: "Cam".into(), place: Place { x: 1.0, y: 1.0, width: 0.2 } });
        app.camera = Some(Camera::start_with(|_, _| Err("unplugged".into()), true, None));
        let start = Instant::now();
        while !app.camera.as_ref().unwrap().shared.ended() && start.elapsed() < Duration::from_secs(1) {
            thread::sleep(Duration::from_millis(5));
        }
        app.poll(&ctx);
        assert!(app.overlay().is_none(), "screenshots and new recordings would still get the camera");
        let status = app.status.as_ref().expect("a status");
        assert!(status.text.contains("unplugged"), "status: {}", status.text);
    }

    #[test]
    fn application_audio_follows_the_application_to_its_new_process() {
        // (process captured, process of that application running now, capture failed)
        assert!(app_audio_stale(None, Some(2), false), "started after obs-lite");
        assert!(app_audio_stale(Some(1), Some(2), false), "restarted: a new process");
        assert!(app_audio_stale(Some(1), None, false), "exited: desktop audio must take it back");
        assert!(app_audio_stale(Some(1), Some(1), true), "its capture failed");
        assert!(!app_audio_stale(Some(1), Some(1), false));
        assert!(!app_audio_stale(None, None, false));
    }

    #[test]
    fn opening_the_add_menu_does_not_pick_a_source() {
        let _language = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        let mut app = test_app();
        app.config.region = Some(Region { x: 100, y: 100, width: 800, height: 600 });
        app.source_lost("gone".into());
        // The + menu lists the sources again: the region drawn on the window that went away
        // must not end up recording another source the user never chose.
        app.refresh_source_list();
        assert!(app.selected.is_none(), "{:?} chosen without the user", app.selected);
    }

    #[test]
    fn a_recording_saved_whole_is_not_repaired_at_the_next_start() {
        let _language = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        let ctx = egui::Context::default();
        for (result, kept) in [(Ok(PathBuf::from("rec.mp4")), false), (Err("disk full".to_owned()), true)] {
            let mut app = test_app();
            app.config.last_recording = Some(PathBuf::from("rec.mp4"));
            let (tx, rx) = mpsc::channel();
            tx.send(result).unwrap();
            app.rec = RecState::Saving(rx);
            app.poll(&ctx);
            assert_eq!(app.config.last_recording.is_some(), kept);
        }
    }

    #[test]
    fn a_session_that_ended_says_why() {
        let _language = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        let encoder = "could not start the H.264 encoder";
        for recording in [false, true] {
            // Without an error the source went away; with one, that error is what is shown.
            let gone = stop_message(&StopReason::Ended, None, recording).unwrap();
            let message = stop_message(&StopReason::Ended, Some(encoder), recording).unwrap();
            assert!(message.contains(encoder) && !message.contains(&gone[..gone.find(';').unwrap()]), "{message}");
        }
        let message = stop_message(&StopReason::EncoderFailed(encoder.into()), None, false).unwrap();
        assert!(message.contains(encoder), "{message}");
        assert!(stop_message(&StopReason::User, None, false).is_none());
    }

    #[test]
    fn saved_message_survives_a_source_that_is_gone() {
        let _language = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        let ctx = egui::Context::default();
        let mut app = test_app();
        // The recorded window was closed: its handle no longer exists.
        app.selected = Some(SourceId::Window(0));
        let (tx, rx) = mpsc::channel();
        tx.send(Ok(PathBuf::from("rec.mp4"))).unwrap();
        app.rec = RecState::Saving(rx);
        app.poll(&ctx);
        let status = app.status.as_ref().expect("status");
        assert!(status.text.starts_with("Grabación guardada"), "status: {}", status.text);
        assert_eq!(status.file.as_deref(), Some(std::path::Path::new("rec.mp4")));
        // A new window of the same name is looked for a moment (a game switching to full screen
        // opens one), then the closed window is no longer the source.
        #[cfg(any(windows, target_os = "macos"))]
        {
            assert!(app.window_gone.is_some(), "a new window is not looked for");
            let now = Instant::now();
            app.window_gone = Some((now, now));
            app.restart_preview(&ctx);
        }
        assert!(app.selected.is_none(), "the closed window is still shown as the source");
        let status = app.status.as_ref().expect("status");
        assert!(status.text.starts_with("Grabación guardada"), "status: {}", status.text);
    }

    #[test]
    fn a_new_release_opens_the_dialog_unless_skipped() {
        let ctx = egui::Context::default();
        let release = Release { version: "9.0.0".into(), installer: None };
        for (skipped, dialog) in [(None, true), (Some("8.0.0"), true), (Some("9.0.0"), false)] {
            let mut app = test_app();
            app.config.skipped_version = skipped.map(str::to_owned);
            let (tx, rx) = mpsc::channel();
            tx.send(Some(release.clone())).unwrap();
            app.update_check = Some(rx);
            app.poll(&ctx);
            assert_eq!(app.update_dialog, dialog, "skipped version: {skipped:?}");
            assert_eq!(app.update.as_ref(), Some(&release), "the status bar link is always shown");
        }
        let mut app = test_app();
        let (tx, rx) = mpsc::channel();
        tx.send(None).unwrap();
        app.update_check = Some(rx);
        app.poll(&ctx);
        assert!(!app.update_dialog, "no newer release");
    }

    #[test]
    fn a_failed_update_download_is_told() {
        let _language = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        i18n::set(Language::English);
        let ctx = egui::Context::default();
        let mut app = test_app();
        let (tx, rx) = mpsc::channel();
        tx.send(Err("the file does not match its SHA-256".into())).unwrap();
        app.updating = Updating::Downloading(rx);
        app.poll(&ctx);
        match &app.updating {
            Updating::Failed(e) => assert_eq!(e, "Could not download the update: the file does not match its SHA-256"),
            _ => panic!("not failed"),
        }
        i18n::set(Language::Spanish);
    }

    #[test]
    fn update_dialog_buttons_stay_inside_it_in_every_language() {
        let _language = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        let installer = crate::update::Installer { url: "https://example.com".into(), sha256: String::new() };
        let error = "Could not download the update: ".to_owned() + &"a long message from Windows ".repeat(8);
        let cases = |l| [(l, None, false), (l, Some(installer.clone()), false), (l, Some(installer.clone()), true)];
        for (language, installer, failed) in Language::ALL.into_iter().flat_map(cases) {
            i18n::set(language);
            let mut app = test_app();
            if failed {
                app.updating = Updating::Failed(error.clone());
            }
            let can_update = installer.is_some() && !failed;
            app.update = Some(Release { version: "10.10.10".into(), installer });
            app.update_dialog = true;
            let ctx = egui::Context::default();
            let input = || egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(1280.0, 720.0))),
                ..Default::default()
            };
            // The first passes size the dialog.
            let mut shapes = Vec::new();
            for _ in 0..3 {
                let mut output = ctx.run_ui(input(), |ui| app.update_dialog(ui.ctx()));
                output.textures_delta.clear(); // no renderer
                shapes = output.shapes;
            }
            let mut flat = Vec::new();
            let mut pending: Vec<egui::Shape> = shapes.into_iter().map(|c| c.shape).collect();
            while let Some(shape) = pending.pop() {
                match shape {
                    egui::Shape::Vec(inner) => pending.extend(inner),
                    shape => flat.push(shape),
                }
            }
            let title = tr!("Nueva versión disponible", "New version available");
            let title_pos = flat
                .iter()
                .find_map(|s| match s {
                    egui::Shape::Text(t) if t.galley.text() == title => Some(t.pos),
                    _ => None,
                })
                .expect("dialog title drawn");
            // All but the backdrop and the frame, the shapes around the title.
            let left = flat
                .iter()
                .map(egui::Shape::visual_bounding_rect)
                .filter(|r| r.is_positive() && !r.contains(title_pos))
                .map(|r| r.min.x)
                .fold(f32::INFINITY, f32::min);
            assert!(left >= title_pos.x - 0.5, "{language:?}: something starts at x = {left}, left of the title at {}", title_pos.x);
            let update_now = tr!("Actualizar ahora", "Update now");
            let drawn = flat.iter().any(|s| matches!(s, egui::Shape::Text(t) if t.galley.text() == update_now));
            assert_eq!(drawn, can_update, "{language:?}: Update now is offered only with an installer, and not after a failure");
            // Nor does anything stick out of the width the dialog is kept to.
            let right = flat
                .iter()
                .map(egui::Shape::visual_bounding_rect)
                .filter(|r| r.is_positive() && !r.contains(title_pos))
                .map(|r| r.max.x)
                .fold(f32::NEG_INFINITY, f32::max);
            let width = right - title_pos.x;
            assert!(width <= MAX_DIALOG_WIDTH + 0.5, "{language:?}: the dialog content is {width} wide");
        }
        i18n::set(Language::Spanish);
    }

    #[test]
    fn chinese_or_japanese_without_a_font_shows_in_english() {
        let _language = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        let ctx = egui::Context::default();
        let warning = apply_language(&ctx, Some(Language::Japanese), |_| None);
        assert_eq!(i18n::current(), Language::English);
        assert!(warning.is_some_and(|w| w.contains("Japanese")));
        let warning = apply_language(&ctx, Some(Language::German), |_| panic!("German needs no extra font"));
        assert_eq!((warning, i18n::current()), (None, Language::German));
        i18n::set(Language::Spanish);
    }

    #[test]
    fn the_system_font_draws_chinese_and_japanese() {
        let _language = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        for language in [Language::Japanese, Language::ChineseSimplified, Language::ChineseTraditional] {
            // Not every machine has one; then the test above covers what happens.
            let Some(font) = crate::platform::sys::cjk_font(language) else { continue };
            let ctx = egui::Context::default();
            assert_eq!(apply_language(&ctx, Some(language), |_| Some(font)), None);
            // Fonts change at the next pass.
            ctx.run_ui(egui::RawInput::default(), |_| {}).textures_delta.clear();
            let font_id = FontId::proportional(14.0);
            assert!(ctx.fonts_mut(|f| f.has_glyphs(&font_id, language.name())), "{language:?}");
            assert!(ctx.fonts_mut(|f| f.has_glyphs(&font_id, tr!("Ajustes", "Settings"))), "{language:?}");
        }
        i18n::set(Language::Spanish);
    }

    #[test]
    fn a_recording_cut_short_is_repaired_at_start_up() {
        let _language = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("obs-lite-recover-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cut.mp4");
        // Writing stopped inside the last fragment's data.
        let (mut file, _, _) = crate::mp4::tests::fragmented();
        file.truncate(file.len() - 42);
        std::fs::write(&path, file).unwrap();

        let mut app = test_app();
        app.config.last_recording = Some(path.clone());
        app.recover_last_recording();
        let status = app.status.as_ref().expect("a status");
        assert!(status.text.starts_with("Se recuperó la grabación interrumpida"), "status: {}", status.text);
        assert_eq!(status.file.as_deref(), Some(path.as_path()));
        assert!(app.config.last_recording.is_none(), "repaired once");
        assert!(!crate::mp4::repair(&path).unwrap(), "now a regular MP4");

        // A recording that finished (so is regular), or that is gone: nothing to say.
        for last in [path.clone(), dir.join("gone.mp4")] {
            let mut app = test_app();
            app.config.last_recording = Some(last);
            app.recover_last_recording();
            assert!(app.status.is_none());
            assert!(app.config.last_recording.is_none());
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// One pass of the settings dialog with `events` as input.
    fn settings_pass(ctx: &egui::Context, app: &mut App, events: Vec<egui::Event>) {
        let mut output = ctx.run_ui(egui::RawInput { events, ..Default::default() }, |ui| app.settings_dialog(ui.ctx()));
        output.textures_delta.clear();
    }

    /// One pass of the Sources dock with `events` as input; the texts drawn, and where.
    fn sources_pass(ctx: &egui::Context, app: &mut App, events: Vec<egui::Event>) -> Vec<(String, egui::Pos2)> {
        let input = egui::RawInput { events, screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(400.0, 300.0))), ..Default::default() };
        let mut output = ctx.run_ui(input, |ui| app.sources_dock(ui));
        output.textures_delta.clear();
        let mut texts = Vec::new();
        let mut pending: Vec<egui::Shape> = output.shapes.into_iter().map(|c| c.shape).collect();
        while let Some(shape) = pending.pop() {
            match shape {
                egui::Shape::Vec(inner) => pending.extend(inner),
                egui::Shape::Text(t) => texts.push((t.galley.text().to_owned(), t.visual_bounding_rect().center())),
                _ => {}
            }
        }
        texts
    }

    /// A click of `button` at `at`: pressed in one pass, released in the next.
    fn click(ctx: &egui::Context, app: &mut App, at: egui::Pos2, button: egui::PointerButton) -> Vec<(String, egui::Pos2)> {
        let event = |pressed| egui::Event::PointerButton { pos: at, button, pressed, modifiers: egui::Modifiers::NONE };
        sources_pass(ctx, app, vec![egui::Event::PointerMoved(at), event(true)]);
        sources_pass(ctx, app, vec![event(false)]);
        sources_pass(ctx, app, Vec::new())
    }

    #[test]
    fn a_source_is_changed_by_right_clicking_it() {
        let _language = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        let mut app = test_app();
        app.sources = vec![Source { id: SourceId::Monitor(1), label: "Display 1".into() }];
        app.selected = Some(SourceId::Monitor(1));
        app.config.camera = Some(CameraConfig { device: "cam".into(), name: "Cam".into(), place: Place::default() });
        let ctx = egui::Context::default();
        sources_pass(&ctx, &mut app, Vec::new());
        let texts = sources_pass(&ctx, &mut app, Vec::new());
        let find = |texts: &[(String, egui::Pos2)], start: &str| texts.iter().find(|(t, _)| t.starts_with(start)).map(|(_, at)| *at);
        let remove = tr!("Quitar cámara", "Remove Camera");
        assert!(find(&texts, remove).is_none(), "no options before the right click");
        // Right-click the camera's row, then its option.
        let row = find(&texts, tr!("Dispositivo de captura de vídeo", "Video Capture Device")).expect("camera row drawn");
        let texts = click(&ctx, &mut app, row, egui::PointerButton::Secondary);
        let option = find(&texts, remove).expect("the camera's options open on a right click");
        assert!(find(&texts, tr!("Seleccionar región…", "Select Region…")).is_none(), "only the camera's options");
        click(&ctx, &mut app, option, egui::PointerButton::Primary);
        assert!(app.config.camera.is_none(), "the camera was not removed");
        // The screen's row has its own.
        let texts = sources_pass(&ctx, &mut app, Vec::new());
        let row = find(&texts, tr!("Captura de pantalla", "Display Capture")).expect("source row drawn");
        let texts = click(&ctx, &mut app, row, egui::PointerButton::Secondary);
        assert!(find(&texts, tr!("Seleccionar región…", "Select Region…")).is_some());
    }

    #[test]
    fn escape_while_waiting_for_a_hotkey_keeps_the_dialog_open() {
        let _language = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        let mut app = test_app();
        app.settings = Some(SettingsDialog { draft: Config::default(), page: SettingsPage::Hotkeys, capturing: Some(0) });
        let escape = egui::Event::Key { key: egui::Key::Escape, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE };
        let ctx = egui::Context::default();
        settings_pass(&ctx, &mut app, Vec::new());
        settings_pass(&ctx, &mut app, vec![escape.clone()]);
        let dialog = app.settings.as_ref().expect("still open");
        assert!(dialog.capturing.is_none(), "the wait for a hotkey ended");
        // Another Escape, with no wait, closes it.
        settings_pass(&ctx, &mut app, vec![escape]);
        assert!(app.settings.is_none());
    }

    #[test]
    fn a_hotkey_set_for_one_action_is_taken_from_another() {
        // F9 was just set for the first action, and the second had it.
        let (mut a, mut b, mut c) = (Some("F9".to_owned()), Some("F9".to_owned()), None);
        take_from_others(&mut [&mut a, &mut b, &mut c], 0);
        assert_eq!((a.as_deref(), b, c), (Some("F9"), None, None));
    }

    #[test]
    fn the_tray_does_not_start_a_session_while_settings_is_open() {
        let _language = LANGUAGE.lock().unwrap_or_else(|e| e.into_inner());
        let mut app = test_app();
        app.settings = Some(SettingsDialog { draft: Config::default(), page: SettingsPage::General, capturing: None });
        app.tray_commands.lock().unwrap().push(TrayCommand::ToggleRecording);
        app.poll(&egui::Context::default());
        let status = app.status.as_ref().expect("a status");
        assert!(status.text.contains("ajustes"), "status: {}", status.text);
        assert!(matches!(app.rec, RecState::Idle));
    }

    #[test]
    fn outputs_named_in_the_same_second_get_different_names() {
        let dir = std::env::temp_dir().join(format!("obs-lite-names-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let name = |n: &str| dir.join(n);
        let mut named = HashSet::new();
        assert_eq!(unused_name(&dir, "Replay 1", "mp4", &mut named), name("Replay 1.mp4"));
        // The first is still being written in the background: its name is taken anyway.
        assert_eq!(unused_name(&dir, "Replay 1", "mp4", &mut named), name("Replay 1 (2).mp4"));
        // Files from another run.
        std::fs::write(name("Replay 1.mp4"), b"").unwrap();
        std::fs::write(name("Replay 1 (2).mp4"), b"").unwrap();
        assert_eq!(unused_name(&dir, "Replay 1", "mp4", &mut HashSet::new()), name("Replay 1 (3).mp4"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_typed_recording_path_must_be_absolute() {
        let previous = Config::default().output_dir;
        assert_eq!(typed_output_dir(PathBuf::new(), &previous), previous);
        assert_eq!(typed_output_dir(PathBuf::from("Videos"), &previous), previous);
        let typed = std::env::temp_dir().join("recordings");
        assert_eq!(typed_output_dir(typed.clone(), &previous), typed);
    }

    #[test]
    fn mute_silences_regardless_of_volume() {
        assert_eq!(channel_gain(1.0, true), 0.0);
        assert_eq!(channel_gain(0.5, true), 0.0);
    }

    #[test]
    fn no_preview_pictures_for_a_window_that_is_not_shown() {
        let just = Duration::from_millis(200);
        assert!(!preview_hidden(Some(true), just));
        assert!(!preview_hidden(None, just), "Wayland: drawn recently, so shown");
        assert!(preview_hidden(Some(false), just), "minimized");
        assert!(preview_hidden(None, Duration::from_secs(4)), "Wayland: no frames asked for");
        assert!(!preview_hidden(None, Duration::from_millis(1500)), "an idle window draws once a second");
    }

    #[test]
    fn a_silent_idle_window_repaints_rarely() {
        let fast = Duration::from_millis(66);
        assert_eq!(repaint_interval(false, &[0.0, 0.0, 0.0]), Duration::from_secs(1));
        assert_eq!(repaint_interval(false, &[0.0, 0.2, 0.0]), fast, "a meter is moving");
        assert_eq!(repaint_interval(false, &[0.002, 0.0, 0.0]), fast, "a meter is still falling");
        assert_eq!(repaint_interval(true, &[0.0; 3]), Duration::from_millis(250), "the recording timer counts whole seconds");
        assert_eq!(repaint_interval(true, &[0.2, 0.0, 0.0]), fast, "a meter moves while recording");
    }

    #[test]
    fn desktop_audio_leaves_out_the_application_captured_on_its_own() {
        assert_eq!(system_kind(Some(InputKind::Application(42)), None), InputKind::SystemExcept(42));
        assert_eq!(system_kind(None, None), InputKind::System, "no application captured");
        assert_eq!(system_kind(Some(InputKind::Application(42)), Some("speakers")), InputKind::System, "a chosen output device");
    }

    #[test]
    fn the_volume_slider_moves_only_when_dragged_by_its_handle() {
        let ctx = egui::Context::default();
        let mut time = 0.0;
        let mut volume = 1.0;
        // One frame with these events; returns where the slider is.
        let mut frame = |events: Vec<egui::Event>, volume: &mut f32| {
            time += 0.05;
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(400.0, 100.0))),
                time: Some(time),
                events,
                ..Default::default()
            };
            let mut rect = Rect::NOTHING;
            let mut output = ctx.run_ui(input, |ui| {
                volume_slider(ui, volume, false, 200.0);
                rect = ui.min_rect();
            });
            output.textures_delta.clear(); // no renderer
            // Where the handle is drawn.
            let handle = output.shapes.iter().find_map(|c| match &c.shape {
                egui::Shape::Circle(circle) => Some(circle.center.x),
                _ => None,
            });
            (rect, handle.unwrap_or(f32::NAN))
        };
        fn button(pos: egui::Pos2, pressed: bool) -> egui::Event {
            egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() }
        }
        fn click(frame: &mut impl FnMut(Vec<egui::Event>, &mut f32) -> (Rect, f32), pos: egui::Pos2, volume: &mut f32) {
            frame(vec![egui::Event::PointerMoved(pos)], volume);
            frame(vec![button(pos, true)], volume);
            frame(vec![button(pos, false)], volume);
        }

        let (rect, at_100) = frame(vec![], &mut volume);
        assert!((at_100 - rect.center().x).abs() < 0.5, "100 % is drawn in the middle");
        // A click on the rail beside the handle changes nothing, not even for a frame while held.
        let beside = pos2(rect.left() + rect.width() * 0.85, rect.center().y);
        frame(vec![egui::Event::PointerMoved(beside)], &mut volume);
        for (events, when) in [(vec![button(beside, true)], "pressed"), (vec![], "held"), (vec![button(beside, false)], "released")] {
            let (_, drawn) = frame(events, &mut volume);
            assert_eq!(volume, 1.0, "{when} beside the handle");
            assert_eq!(drawn, at_100, "{when} beside the handle, the handle is drawn where it was");
        }

        // Taken a little right of its center and dragged 50 points: it moves 50 points, no jump.
        let handle = rect.center() + vec2(3.0, 0.0);
        frame(vec![egui::Event::PointerMoved(handle)], &mut volume);
        frame(vec![button(handle, true)], &mut volume);
        frame(vec![egui::Event::PointerMoved(handle + vec2(20.0, 0.0))], &mut volume);
        frame(vec![egui::Event::PointerMoved(handle + vec2(50.0, 0.0))], &mut volume);
        frame(vec![button(handle + vec2(50.0, 0.0), false)], &mut volume);
        let track = rect.width() - 2.0 * VOLUME_HANDLE_RADIUS;
        let dragged = 1.0 + 50.0 / track * MAX_VOLUME;
        assert!((volume - dragged).abs() < 0.01, "dragged to {volume}, expected {dragged}");

        // Pressed beside the handle and dragged: nothing either.
        let start = pos2(rect.left() + rect.width() * 0.1, rect.center().y);
        frame(vec![egui::Event::PointerMoved(start)], &mut volume);
        frame(vec![button(start, true)], &mut volume);
        frame(vec![egui::Event::PointerMoved(start + vec2(40.0, 0.0))], &mut volume);
        frame(vec![button(start + vec2(40.0, 0.0), false)], &mut volume);
        assert!((volume - dragged).abs() < 0.01, "a drag from beside the handle moved it to {volume}");

        // A double click anywhere on it goes back to 100 %.
        click(&mut frame, start, &mut volume);
        click(&mut frame, start, &mut volume);
        assert_eq!(volume, 1.0, "a double click goes back to 100 %");

        // Reached with Tab, the right arrow steps it up.
        let key = |key| egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: Default::default() };
        let right = key(egui::Key::ArrowRight);
        frame(vec![key(egui::Key::Tab)], &mut volume);
        frame(vec![right.clone()], &mut volume);
        frame(vec![right], &mut volume);
        assert!((volume - 1.1).abs() < 1e-4, "two steps up: {volume}");
        let left = key(egui::Key::ArrowLeft);
        frame(vec![left.clone()], &mut volume);
        frame(vec![left], &mut volume);
        assert_eq!(volume, 1.0, "two steps down again: exactly 100 %");
    }

    #[test]
    fn volume_uses_a_squared_curve() {
        assert_eq!(channel_gain(1.0, false), 1.0);
        assert_eq!(channel_gain(0.5, false), 0.25);
        assert_eq!(channel_gain(0.0, false), 0.0);
        // The slider's end boosts a quiet source by 12 dB.
        assert!((20.0 * channel_gain(MAX_VOLUME, false).log10() - 12.04).abs() < 0.01);
    }

    #[test]
    fn files_are_named_after_the_local_time() {
        assert_eq!(time_stamp([2026, 1, 2, 3, 4, 5]), "2026-01-02 03-04-05");
        assert_eq!(time_stamp([2026, 12, 31, 23, 59, 59]), "2026-12-31 23-59-59");
        let [year, month, day, hour, minute, second] = crate::platform::sys::local_time();
        assert!(year >= 2026, "{year}");
        assert!((1..=12).contains(&month) && (1..=31).contains(&day), "{month}-{day}");
        assert!(hour < 24 && minute < 60 && second <= 60, "{hour}:{minute}:{second}");
    }

    #[test]
    fn a_chosen_device_that_is_not_connected_stays_chosen() {
        let mut app = test_app();
        app.config.mic_device = Some("usb-mic".into());
        app.refresh_devices();
        assert_eq!(app.config.mic_device.as_deref(), Some("usb-mic"), "the choice was forgotten");
        assert_eq!(app.channel(InputKind::Microphone).1, None, "the default microphone is used meanwhile");
        // Plugged in again.
        app.mic_devices.push(Device { id: "usb-mic".into(), name: "USB".into() });
        assert_eq!(app.channel(InputKind::Microphone).1.as_deref(), Some("usb-mic"));
    }

    #[test]
    fn the_webcam_is_pasted_on_a_screenshot_of_any_size() {
        let frame = CameraFrame { width: 4, height: 3, bgra: [10, 20, 30, 255].repeat(12) };
        // A window 1 pixel wide or high crashed Obs Lite on the screenshot.
        for (width, height) in [(1, 1), (1, 500), (500, 1), (2, 2), (640, 360)] {
            let mut rgba = vec![0; width as usize * height as usize * 4];
            paste_camera(&mut rgba, width, height, &frame, Place::default());
            assert!(rgba.chunks(4).any(|p| p == [30, 20, 10, 255]), "{width}x{height}: no webcam");
        }
    }
}
