//! Global hotkeys on macOS (stubbed in Phase 1; implemented in Phase 3 via `global-hotkey`).

use eframe::egui::Key;

use crate::hotkeys::Binding;

pub fn supports(_key: Key) -> bool {
    true
}

pub struct GlobalHotkeys;

impl GlobalHotkeys {
    pub fn new(_on_press: impl Fn(usize) + Send + Sync + 'static) -> Result<Self, String> {
        Ok(Self)
    }

    pub fn bind(&mut self, _bindings: &[Binding]) -> Vec<String> {
        Vec::new()
    }

    pub fn take_error(&self) -> Option<String> {
        None
    }

    pub fn unbind(&mut self) {}
}
