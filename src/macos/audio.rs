//! Audio capture on macOS:
//! - Desktop audio (`InputKind::System`) via ScreenCaptureKit audio-only `SCStream` (no BlackHole required).
//! - Microphone (`InputKind::Microphone`) via AVFoundation (`AVCaptureSession` + `AVCaptureAudioDataOutput`).
//!
//! Both paths deliver 48 kHz interleaved stereo `f32` samples to `InputShared::deliver`.

use std::error::Error;
use std::ptr::{self, NonNull};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchQueueAttr};
use objc2::rc::Retained;
use objc2::runtime::{Bool, ProtocolObject};
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_av_foundation::{
    AVAuthorizationStatus, AVCaptureAudioDataOutput, AVCaptureAudioDataOutputSampleBufferDelegate,
    AVCaptureConnection, AVCaptureDevice, AVCaptureDeviceInput, AVCaptureOutput, AVCaptureSession, AVMediaTypeAudio,
};
use objc2_core_audio_types::{
    AudioBuffer, AudioBufferList, kAudioFormatFlagIsFloat, kAudioFormatFlagIsSignedInteger,
};
use objc2_core_foundation::CFRetained;
use objc2_core_graphics::CGMainDisplayID;
use objc2_core_media::{
    CMAudioFormatDescriptionGetStreamBasicDescription, CMBlockBuffer, CMSampleBuffer, CMTime,
    kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment,
};
use objc2_foundation::{NSArray, NSError, NSObject, NSObjectProtocol, NSString};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCRunningApplication, SCStream, SCStreamConfiguration, SCStreamDelegate,
    SCStreamOutput, SCStreamOutputType,
};

use crate::audio::{CHANNELS, Device, InputKind, InputShared, SAMPLE_RATE};

/// Lists available input devices.
///
/// On macOS, ScreenCaptureKit captures the system audio mix globally rather than per output
/// endpoint, so `System` returns an empty list (Settings shows "Default"). Microphones are
/// enumerated via AVFoundation.
pub fn list_devices(kind: InputKind) -> Vec<Device> {
    if kind != InputKind::Microphone {
        return Vec::new();
    }
    #[allow(deprecated)]
    let devices = unsafe {
        let Some(media_type) = AVMediaTypeAudio else { return Vec::new() };
        AVCaptureDevice::devicesWithMediaType(media_type)
    };
    devices
        .iter()
        .map(|d| unsafe {
            Device {
                id: d.uniqueID().to_string(),
                name: d.localizedName().to_string(),
            }
        })
        .collect()
}

/// Captures 48 kHz stereo `f32` PCM until `shared.stopped()` becomes true.
pub fn capture(kind: InputKind, device_id: Option<&str>, shared: &InputShared) -> Result<(), Box<dyn Error>> {
    match kind {
        InputKind::System => capture_sck_audio(None, false, shared),
        InputKind::SystemExcept(pid) => capture_sck_audio(Some(pid), false, shared),
        InputKind::Application(pid) => capture_sck_audio(Some(pid), true, shared),
        InputKind::Microphone => capture_mic(device_id, shared),
    }
}

// ---------------------------------------------------------------------------
// Shared CMSampleBuffer -> 48 kHz interleaved stereo f32 extraction
// ---------------------------------------------------------------------------

fn extract_pcm_f32_stereo(sample: &CMSampleBuffer) -> Option<Vec<f32>> {
    let desc = unsafe { sample.format_description() }?;
    let asbd_ptr = unsafe { CMAudioFormatDescriptionGetStreamBasicDescription(&desc) };
    let asbd = unsafe { asbd_ptr.as_ref()? };

    let mut needed: usize = 0;
    let status = unsafe {
        sample.audio_buffer_list_with_retained_block_buffer(
            &mut needed,
            ptr::null_mut(),
            0,
            None,
            None,
            0,
            ptr::null_mut(),
        )
    };
    if status != 0 || needed < std::mem::size_of::<AudioBufferList>() {
        return None;
    }

    // Allocate an 8-byte aligned backing buffer for the variable-length AudioBufferList.
    let mut storage = vec![0u64; needed.div_ceil(8)];
    let list_ptr = storage.as_mut_ptr().cast::<AudioBufferList>();
    let mut raw_block: *mut CMBlockBuffer = ptr::null_mut();
    let status = unsafe {
        sample.audio_buffer_list_with_retained_block_buffer(
            ptr::null_mut(),
            list_ptr,
            needed,
            None,
            None,
            kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment,
            &mut raw_block,
        )
    };
    let _block_guard = NonNull::new(raw_block).map(|p| unsafe { CFRetained::from_raw(p) });
    if status != 0 {
        return None;
    }

    let list = unsafe { &*list_ptr };
    let num_buffers = list.mNumberBuffers as usize;
    if num_buffers == 0 {
        return None;
    }
    let buffers: &[AudioBuffer] =
        unsafe { std::slice::from_raw_parts(list.mBuffers.as_ptr(), num_buffers) };

    let is_float = (asbd.mFormatFlags & kAudioFormatFlagIsFloat) != 0;
    let is_signed_int = (asbd.mFormatFlags & kAudioFormatFlagIsSignedInteger) != 0;
    let channels = asbd.mChannelsPerFrame.max(1) as usize;

    let stereo = if is_float && asbd.mBitsPerChannel == 32 {
        if num_buffers >= 2 {
            // Non-interleaved (planar) stereo/multi-channel f32 (ScreenCaptureKit default).
            let b0 = &buffers[0];
            let b1 = &buffers[1];
            if b0.mData.is_null() || b1.mData.is_null() {
                return None;
            }
            let n0 = b0.mDataByteSize as usize / 4;
            let n1 = b1.mDataByteSize as usize / 4;
            let frames = n0.min(n1);
            let left = unsafe { std::slice::from_raw_parts(b0.mData.cast::<f32>(), frames) };
            let right = unsafe { std::slice::from_raw_parts(b1.mData.cast::<f32>(), frames) };
            let mut out = Vec::with_capacity(frames * 2);
            for i in 0..frames {
                out.push(left[i]);
                out.push(right[i]);
            }
            out
        } else {
            // Single buffer: interleaved (or mono).
            let b0 = &buffers[0];
            if b0.mData.is_null() {
                return None;
            }
            let total = b0.mDataByteSize as usize / 4;
            let data = unsafe { std::slice::from_raw_parts(b0.mData.cast::<f32>(), total) };
            if channels == 1 {
                let mut out = Vec::with_capacity(total * 2);
                for &s in data {
                    out.push(s);
                    out.push(s);
                }
                out
            } else {
                let frames = total / channels;
                let mut out = Vec::with_capacity(frames * 2);
                for f in 0..frames {
                    out.push(data[f * channels]);
                    out.push(data[f * channels + 1]);
                }
                out
            }
        }
    } else if is_signed_int && asbd.mBitsPerChannel == 16 {
        let b0 = &buffers[0];
        if b0.mData.is_null() {
            return None;
        }
        let total = b0.mDataByteSize as usize / 2;
        let data = unsafe { std::slice::from_raw_parts(b0.mData.cast::<i16>(), total) };
        let scale = 1.0 / 32768.0;
        if channels == 1 {
            let mut out = Vec::with_capacity(total * 2);
            for &s in data {
                let v = s as f32 * scale;
                out.push(v);
                out.push(v);
            }
            out
        } else {
            let frames = total / channels;
            let mut out = Vec::with_capacity(frames * 2);
            for f in 0..frames {
                out.push(data[f * channels] as f32 * scale);
                out.push(data[f * channels + 1] as f32 * scale);
            }
            out
        }
    } else if is_signed_int && asbd.mBitsPerChannel == 32 {
        let b0 = &buffers[0];
        if b0.mData.is_null() {
            return None;
        }
        let total = b0.mDataByteSize as usize / 4;
        let data = unsafe { std::slice::from_raw_parts(b0.mData.cast::<i32>(), total) };
        let scale = 1.0 / 2_147_483_648.0;
        if channels == 1 {
            let mut out = Vec::with_capacity(total * 2);
            for &s in data {
                let v = s as f32 * scale;
                out.push(v);
                out.push(v);
            }
            out
        } else {
            let frames = total / channels;
            let mut out = Vec::with_capacity(frames * 2);
            for f in 0..frames {
                out.push(data[f * channels] as f32 * scale);
                out.push(data[f * channels + 1] as f32 * scale);
            }
            out
        }
    } else {
        return None;
    };

    let src_rate = asbd.mSampleRate;
    if src_rate > 0.0 && (src_rate - SAMPLE_RATE as f64).abs() > 1.0 {
        Some(resample_stereo(&stereo, src_rate, SAMPLE_RATE as f64))
    } else {
        Some(stereo)
    }
}

/// Linear resampling of interleaved stereo `f32` from `src_rate` to `dst_rate`.
fn resample_stereo(input: &[f32], src_rate: f64, dst_rate: f64) -> Vec<f32> {
    let in_frames = input.len() / 2;
    if in_frames < 2 {
        return input.to_vec();
    }
    let out_frames = ((in_frames as f64 * dst_rate / src_rate).round() as usize).max(1);
    let step = src_rate / dst_rate;
    let mut out = Vec::with_capacity(out_frames * 2);
    for i in 0..out_frames {
        let pos = i as f64 * step;
        let idx = (pos as usize).min(in_frames - 1);
        let next = (idx + 1).min(in_frames - 1);
        let frac = (pos - idx as f64) as f32;
        let l = input[idx * 2] + (input[next * 2] - input[idx * 2]) * frac;
        let r = input[idx * 2 + 1] + (input[next * 2 + 1] - input[idx * 2 + 1]) * frac;
        out.push(l);
        out.push(r);
    }
    out
}

// ---------------------------------------------------------------------------
// Desktop Audio via ScreenCaptureKit audio-only SCStream
// ---------------------------------------------------------------------------

struct SharedBridge {
    /// Raw pointer to `InputShared`, valid for the entire lifetime of `capture()`.
    shared: *const InputShared,
    last_audio: Mutex<Instant>,
    error: Mutex<Option<String>>,
}
unsafe impl Send for SharedBridge {}
unsafe impl Sync for SharedBridge {}

struct SckAudioIvars {
    bridge: Arc<SharedBridge>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[ivars = SckAudioIvars]
    struct SckAudioHandler;

    unsafe impl NSObjectProtocol for SckAudioHandler {}

    unsafe impl SCStreamOutput for SckAudioHandler {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn did_output_sample_buffer(
            &self,
            _stream: &SCStream,
            sample_buffer: &CMSampleBuffer,
            r#type: SCStreamOutputType,
        ) {
            if r#type == SCStreamOutputType::Audio
                && let Some(samples) = extract_pcm_f32_stereo(sample_buffer)
                && !samples.is_empty()
            {
                let shared = unsafe { &*self.ivars().bridge.shared };
                if !shared.stopped() {
                    shared.deliver(samples);
                    *self.ivars().bridge.last_audio.lock().unwrap() = Instant::now();
                }
            }
        }
    }

    unsafe impl SCStreamDelegate for SckAudioHandler {
        #[unsafe(method(stream:didStopWithError:))]
        fn did_stop_with_error(&self, _stream: &SCStream, error: &NSError) {
            *self.ivars().bridge.error.lock().unwrap() = Some(error.localizedDescription().to_string());
        }
    }
);

impl SckAudioHandler {
    fn new(bridge: Arc<SharedBridge>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(SckAudioIvars { bridge });
        unsafe { msg_send![super(this), init] }
    }
}

fn capture_sck_audio(target_pid: Option<u32>, include_only: bool, shared: &InputShared) -> Result<(), Box<dyn Error>> {
    let content = super::capture::shareable_content()?;
    let displays = unsafe { content.displays() };
    let main_id = CGMainDisplayID();
    let display: Retained<SCDisplay> = displays
        .iter()
        .find(|d| unsafe { d.displayID() } == main_id)
        .or_else(|| displays.firstObject())
        .ok_or("no display available for system audio capture")?;

    let empty_windows = NSArray::new();
    let filter = match target_pid {
        None => unsafe {
            SCContentFilter::initWithDisplay_excludingWindows(SCContentFilter::alloc(), &display, &empty_windows)
        },
        Some(pid) => {
            let apps = unsafe { content.applications() };
            let target_app: Option<Retained<SCRunningApplication>> =
                apps.iter().find(|a| unsafe { a.processID() } == pid as libc::pid_t);
            match (target_app, include_only) {
                (Some(app), true) => {
                    let app_arr = NSArray::from_slice(&[&*app]);
                    unsafe {
                        SCContentFilter::initWithDisplay_includingApplications_exceptingWindows(
                            SCContentFilter::alloc(),
                            &display,
                            &app_arr,
                            &empty_windows,
                        )
                    }
                }
                (Some(app), false) => {
                    let app_arr = NSArray::from_slice(&[&*app]);
                    unsafe {
                        SCContentFilter::initWithDisplay_excludingApplications_exceptingWindows(
                            SCContentFilter::alloc(),
                            &display,
                            &app_arr,
                            &empty_windows,
                        )
                    }
                }
                (None, true) => return Err(format!("application pid {pid} is no longer running").into()),
                (None, false) => unsafe {
                    SCContentFilter::initWithDisplay_excludingWindows(
                        SCContentFilter::alloc(),
                        &display,
                        &empty_windows,
                    )
                },
            }
        }
    };

    let config = unsafe { SCStreamConfiguration::new() };
    unsafe {
        // Minimal video dimensions; we only attach the audio output so video is discarded.
        config.setWidth(2);
        config.setHeight(2);
        config.setMinimumFrameInterval(CMTime::new(1, 1));
        config.setCapturesAudio(true);
        config.setExcludesCurrentProcessAudio(true);
        config.setSampleRate(SAMPLE_RATE as isize);
        config.setChannelCount(CHANNELS as isize);
    }

    let bridge = Arc::new(SharedBridge {
        shared: shared as *const InputShared,
        last_audio: Mutex::new(Instant::now()),
        error: Mutex::new(None),
    });
    let handler = SckAudioHandler::new(bridge.clone());
    let delegate = ProtocolObject::from_ref(&*handler);
    let stream = unsafe {
        SCStream::initWithFilter_configuration_delegate(SCStream::alloc(), &filter, &config, Some(delegate))
    };

    let queue = DispatchQueue::new("io.github.25Dark25.ObsLite.audio-system", DispatchQueueAttr::SERIAL);
    let output = ProtocolObject::from_ref(&*handler);
    unsafe {
        stream
            .addStreamOutput_type_sampleHandlerQueue_error(output, SCStreamOutputType::Audio, Some(&queue))
            .map_err(|e| e.localizedDescription().to_string())?;
    }

    let (tx, rx) = mpsc::channel::<Result<(), String>>();
    let tx = Mutex::new(Some(tx));
    let start_block = RcBlock::new(move |err: *mut NSError| {
        let Some(tx) = tx.lock().unwrap().take() else { return };
        if err.is_null() {
            let _ = tx.send(Ok(()));
        } else {
            let _ = tx.send(Err(unsafe { &*err }.localizedDescription().to_string()));
        }
    });
    unsafe {
        stream.startCaptureWithCompletionHandler(Some(&start_block));
    }
    match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(())) => {}
        Ok(Err(e)) => return Err(e.into()),
        Err(_) => return Err("timed out starting system audio capture".into()),
    }

    let mut result: Result<(), Box<dyn Error>> = Ok(());
    while !shared.stopped() {
        if let Some(e) = bridge.error.lock().unwrap().take() {
            result = Err(e.into());
            break;
        }
        if bridge.last_audio.lock().unwrap().elapsed() > Duration::from_millis(120) {
            shared.silent();
        }
        thread::sleep(Duration::from_millis(50));
    }

    let (stx, srx) = mpsc::channel::<()>();
    let stx = Mutex::new(Some(stx));
    let stop_block = RcBlock::new(move |_err: *mut NSError| {
        if let Some(tx) = stx.lock().unwrap().take() {
            let _ = tx.send(());
        }
    });
    unsafe {
        stream.stopCaptureWithCompletionHandler(Some(&stop_block));
    }
    let _ = srx.recv_timeout(Duration::from_secs(2));
    // Keep handler/queue alive until stream has fully stopped so `bridge.shared` stays valid.
    drop(stream);
    drop(handler);
    drop(queue);
    result
}

// ---------------------------------------------------------------------------
// Microphone Capture via AVFoundation (`AVCaptureSession` + `AVCaptureAudioDataOutput`)
// ---------------------------------------------------------------------------

struct MicIvars {
    bridge: Arc<SharedBridge>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[ivars = MicIvars]
    struct MicDelegate;

    unsafe impl NSObjectProtocol for MicDelegate {}

    unsafe impl AVCaptureAudioDataOutputSampleBufferDelegate for MicDelegate {
        #[unsafe(method(captureOutput:didOutputSampleBuffer:fromConnection:))]
        fn did_output_sample_buffer(
            &self,
            _output: &AVCaptureOutput,
            sample_buffer: &CMSampleBuffer,
            _connection: &AVCaptureConnection,
        ) {
            if let Some(samples) = extract_pcm_f32_stereo(sample_buffer)
                && !samples.is_empty()
            {
                let shared = unsafe { &*self.ivars().bridge.shared };
                if !shared.stopped() {
                    shared.deliver(samples);
                    *self.ivars().bridge.last_audio.lock().unwrap() = Instant::now();
                }
            }
        }
    }
);

impl MicDelegate {
    fn new(bridge: Arc<SharedBridge>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(MicIvars { bridge });
        unsafe { msg_send![super(this), init] }
    }
}

fn ensure_mic_permission(media_type: &NSString) -> Result<(), Box<dyn Error>> {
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
                Ok(false) => Err("microphone access denied in macOS Privacy & Security settings".into()),
                Err(_) => Err("timed out waiting for microphone permission".into()),
            }
        }
        _ => Err("microphone access denied in macOS Privacy & Security settings".into()),
    }
}

fn capture_mic(device_id: Option<&str>, shared: &InputShared) -> Result<(), Box<dyn Error>> {
    let media_type = unsafe { AVMediaTypeAudio }.ok_or("AVMediaTypeAudio unavailable")?;
    ensure_mic_permission(media_type)?;

    let device = match device_id {
        Some(id) => {
            let ns_id = NSString::from_str(id);
            unsafe { AVCaptureDevice::deviceWithUniqueID(&ns_id) }
                .ok_or_else(|| format!("microphone '{id}' is not connected"))?
        }
        None => unsafe { AVCaptureDevice::defaultDeviceWithMediaType(media_type) }
            .ok_or("no default microphone available")?,
    };

    let input = unsafe { AVCaptureDeviceInput::deviceInputWithDevice_error(&device) }
        .map_err(|e| e.localizedDescription().to_string())?;

    let session = unsafe { AVCaptureSession::new() };
    unsafe {
        if !session.canAddInput(&input) {
            return Err("cannot add microphone input to AVCaptureSession".into());
        }
        session.addInput(&input);
    }

    let output = unsafe { AVCaptureAudioDataOutput::new() };
    // Leave `audioSettings` as `None` so AVFoundation delivers the mic's native PCM format
    // (e.g. 1-channel mono on MacBook Pro Microphone) without rejecting channel count changes;
    // `extract_pcm_f32_stereo` upmixes mono->stereo and resamples to 48 kHz cleanly.
    unsafe {
        if !session.canAddOutput(&output) {
            return Err("cannot add audio output to AVCaptureSession".into());
        }
        session.addOutput(&output);
    }

    let bridge = Arc::new(SharedBridge {
        shared: shared as *const InputShared,
        last_audio: Mutex::new(Instant::now()),
        error: Mutex::new(None),
    });
    let delegate = MicDelegate::new(bridge.clone());
    let queue = DispatchQueue::new("io.github.25Dark25.ObsLite.audio-mic", DispatchQueueAttr::SERIAL);
    let proto = ProtocolObject::from_ref(&*delegate);
    unsafe {
        output.setSampleBufferDelegate_queue(Some(proto), Some(&queue));
        session.startRunning();
    }

    while !shared.stopped() {
        if bridge.last_audio.lock().unwrap().elapsed() > Duration::from_millis(120) {
            shared.silent();
        }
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
    fn list_microphones_works() {
        let mics = list_devices(InputKind::Microphone);
        eprintln!("Detected macOS microphones: {mics:?}");
    }

    #[test]
    fn resample_stereo_preserves_length_ratio() {
        // 441 frames at 44.1 kHz (10 ms) -> ~480 frames at 48 kHz.
        let input = vec![0.5f32; 441 * 2];
        let out = resample_stereo(&input, 44_100.0, 48_000.0);
        assert_eq!(out.len(), 480 * 2);
    }
}
