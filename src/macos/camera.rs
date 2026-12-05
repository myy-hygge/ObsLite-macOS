//! Webcam capture on macOS via AVFoundation (`AVCaptureSession` + `AVCaptureVideoDataOutput`),
//! delivering top-down 32-bit BGRA frames to `CameraShared::deliver`.

use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchQueueAttr};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool, ProtocolObject};
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_av_foundation::{
    AVAuthorizationStatus, AVCaptureConnection, AVCaptureDevice, AVCaptureDeviceInput, AVCaptureOutput,
    AVCaptureSession, AVCaptureSessionPreset1280x720, AVCaptureVideoDataOutput,
    AVCaptureVideoDataOutputSampleBufferDelegate, AVMediaTypeVideo,
};
use objc2_core_media::CMSampleBuffer;
use objc2_core_video::{
    CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow, CVPixelBufferGetHeight, CVPixelBufferGetWidth,
    CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
    kCVPixelFormatType_32BGRA, kCVReturnSuccess,
};
use objc2_foundation::{NSDictionary, NSNumber, NSObject, NSObjectProtocol, NSString};

use crate::camera::{CameraDevice, CameraFrame, CameraShared};

/// macOS may prompt for camera access on the first open, so don't block the UI thread if dropped early.
pub const OPENING_ASKS_USER: bool = true;

/// Lists connected video capture devices (e.g. FaceTime HD Camera, USB webcams).
pub fn list_devices() -> Vec<CameraDevice> {
    #[allow(deprecated)]
    let devices = unsafe {
        let Some(media_type) = AVMediaTypeVideo else { return Vec::new() };
        AVCaptureDevice::devicesWithMediaType(media_type)
    };
    devices
        .iter()
        .map(|d| unsafe {
            CameraDevice {
                id: d.uniqueID().to_string(),
                name: d.localizedName().to_string(),
            }
        })
        .collect()
}

struct CameraBridge {
    shared: *const CameraShared,
    repaint: Option<eframe::egui::Context>,
}
unsafe impl Send for CameraBridge {}
unsafe impl Sync for CameraBridge {}

struct CameraDelegateIvars {
    bridge: Arc<CameraBridge>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[ivars = CameraDelegateIvars]
    struct CameraDelegate;

    unsafe impl NSObjectProtocol for CameraDelegate {}

    unsafe impl AVCaptureVideoDataOutputSampleBufferDelegate for CameraDelegate {
        #[unsafe(method(captureOutput:didOutputSampleBuffer:fromConnection:))]
        fn did_output_sample_buffer(
            &self,
            _output: &AVCaptureOutput,
            sample_buffer: &CMSampleBuffer,
            _connection: &AVCaptureConnection,
        ) {
            let bridge = &self.ivars().bridge;
            let shared = unsafe { &*bridge.shared };
            if shared.stopped() {
                return;
            }
            let Some(img) = (unsafe { sample_buffer.image_buffer() }) else { return };
            if unsafe { CVPixelBufferLockBaseAddress(&img, CVPixelBufferLockFlags::ReadOnly) } != kCVReturnSuccess {
                return;
            }
            let w = CVPixelBufferGetWidth(&img) as u32;
            let h = CVPixelBufferGetHeight(&img) as u32;
            let stride = CVPixelBufferGetBytesPerRow(&img);
            let base = CVPixelBufferGetBaseAddress(&img) as *const u8;
            if w > 0 && h > 0 && !base.is_null() && stride >= w as usize * 4 {
                let row_bytes = w as usize * 4;
                let src = unsafe { std::slice::from_raw_parts(base, stride * h as usize) };
                let mut bgra = Vec::with_capacity(row_bytes * h as usize);
                for y in 0..h as usize {
                    bgra.extend_from_slice(&src[y * stride..y * stride + row_bytes]);
                }
                shared.deliver(CameraFrame { width: w, height: h, bgra }, bridge.repaint.as_ref());
            }
            unsafe { CVPixelBufferUnlockBaseAddress(&img, CVPixelBufferLockFlags::ReadOnly) };
        }
    }
);

impl CameraDelegate {
    fn new(bridge: Arc<CameraBridge>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(CameraDelegateIvars { bridge });
        unsafe { msg_send![super(this), init] }
    }
}

fn ensure_camera_permission(media_type: &NSString) -> Result<(), String> {
    let status = unsafe { AVCaptureDevice::authorizationStatusForMediaType(media_type) };
    match status {
        AVAuthorizationStatus::Authorized => Ok(()),
        AVAuthorizationStatus::NotDetermined => {
            let (tx, rx) = mpsc::channel::<bool>();
            let tx = Mutex::new(Some(tx));
            let block = RcBlock::new(move |granted: Bool| {
                if let Some(tx) = tx.lock().unwrap().take() {
                    let _ = tx.send(granted.as_bool());
                }
            });
            unsafe {
                AVCaptureDevice::requestAccessForMediaType_completionHandler(media_type, &block);
            }
            match rx.recv_timeout(Duration::from_secs(60)) {
                Ok(true) => Ok(()),
                Ok(false) => Err("camera access denied in macOS Privacy & Security settings".to_owned()),
                Err(_) => Err("timed out waiting for camera permission".to_owned()),
            }
        }
        _ => Err("camera access denied in macOS Privacy & Security settings".to_owned()),
    }
}

/// Opens `device` (AVCaptureDevice `uniqueID`) and streams BGRA frames until `shared.stopped()`.
pub fn capture(device_id: &str, shared: &CameraShared, repaint: Option<&eframe::egui::Context>) -> Result<(), String> {
    let media_type = unsafe { AVMediaTypeVideo }.ok_or("AVMediaTypeVideo unavailable")?;
    ensure_camera_permission(media_type)?;
    shared.set_opened();

    let ns_id = NSString::from_str(device_id);
    let device = unsafe { AVCaptureDevice::deviceWithUniqueID(&ns_id) }
        .or_else(|| unsafe { AVCaptureDevice::defaultDeviceWithMediaType(media_type) })
        .ok_or_else(|| format!("camera '{device_id}' is not connected"))?;

    let input = unsafe { AVCaptureDeviceInput::deviceInputWithDevice_error(&device) }
        .map_err(|e| e.localizedDescription().to_string())?;

    let session = unsafe { AVCaptureSession::new() };
    unsafe {
        if session.canSetSessionPreset(AVCaptureSessionPreset1280x720) {
            session.setSessionPreset(AVCaptureSessionPreset1280x720);
        }
        if !session.canAddInput(&input) {
            return Err("cannot add camera input to AVCaptureSession".to_owned());
        }
        session.addInput(&input);
    }

    let output = unsafe { AVCaptureVideoDataOutput::new() };
    // Ask AVFoundation for 32-bit BGRA frames directly (matches `CameraFrame.bgra`).
    let k_pixel_fmt = NSString::from_str("PixelFormatType");
    let v_bgra = NSNumber::new_u32(kCVPixelFormatType_32BGRA);
    let keys: [&NSString; 1] = [&k_pixel_fmt];
    let vals: [&AnyObject; 1] = [&v_bgra];
    let settings = NSDictionary::from_slices(&keys, &vals);
    unsafe {
        output.setVideoSettings(Some(&settings));
        output.setAlwaysDiscardsLateVideoFrames(true);
        if !session.canAddOutput(&output) {
            return Err("cannot add video output to AVCaptureSession".to_owned());
        }
        session.addOutput(&output);
    }

    let bridge = Arc::new(CameraBridge {
        shared: shared as *const CameraShared,
        repaint: repaint.cloned(),
    });
    let delegate = CameraDelegate::new(bridge);
    let queue = DispatchQueue::new("io.github.25Dark25.ObsLite.camera", DispatchQueueAttr::SERIAL);
    let proto = ProtocolObject::from_ref(&*delegate);
    unsafe {
        output.setSampleBufferDelegate_queue(Some(proto), Some(&queue));
        session.startRunning();
    }

    while !shared.stopped() {
        thread::sleep(Duration::from_millis(50));
    }

    unsafe {
        session.stopRunning();
        output.setSampleBufferDelegate_queue(None, None);
    }
    drop(session);
    drop(output);
    drop(delegate);
    drop(queue);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_cameras_works() {
        let cams = list_devices();
        eprintln!("Detected macOS cameras: {cams:?}");
    }
}
