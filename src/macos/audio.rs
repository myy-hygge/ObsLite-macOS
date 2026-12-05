//! Audio capture on macOS (stubbed in Phase 1; implemented in Phase 2).

use std::error::Error;
use std::thread;
use std::time::Duration;

use crate::audio::{Device, InputKind, InputShared};

pub fn list_devices(_kind: InputKind) -> Vec<Device> {
    Vec::new()
}

/// Phase 1 stub: stays silent until stopped so `--selftest` and UI recording work video-only.
pub fn capture(_kind: InputKind, _device_id: Option<&str>, shared: &InputShared) -> Result<(), Box<dyn Error>> {
    while !shared.stopped() {
        shared.silent();
        thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}
