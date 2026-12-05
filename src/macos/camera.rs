//! Webcam capture on macOS (stubbed in Phase 1; implemented in Phase 4).

use crate::camera::{CameraDevice, CameraShared};

pub const OPENING_ASKS_USER: bool = false;

pub fn list_devices() -> Vec<CameraDevice> {
    Vec::new()
}

pub fn capture(_device: &str, _shared: &CameraShared, _repaint: Option<&eframe::egui::Context>) -> Result<(), String> {
    Err("webcam capture is not implemented on macOS yet".to_owned())
}
