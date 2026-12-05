//! H.264 encoding via Apple VideoToolbox and crash-safe fragmented MP4 muxing via `shiguredo_mp4`.
//!
//! ScreenCaptureKit delivers frames only when the screen changes, so each captured BGRA frame is
//! copied into a pooled buffer and a CFR producer thread (`video-frames`) hands the latest picture
//! to `VTCompressionSession` at `1 / fps` of `media::Clock` time. VideoToolbox emits AVCC H.264
//! packets directly into `media::Outputs<Mp4>`, which feeds both the recording file and the replay
//! buffer. Recordings are written as 500 ms fragmented MP4 segments and defragmented in place on
//! normal stop via `crate::mp4::defragment`.

use std::ffi::c_void;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use objc2_audio_toolbox::{
    AudioConverterDispose, AudioConverterFillComplexBuffer, AudioConverterNew, AudioConverterRef,
    AudioConverterSetProperty, kAudioConverterEncodeBitRate,
};
use objc2_core_audio_types::{
    AudioBuffer, AudioBufferList, AudioStreamBasicDescription, AudioStreamPacketDescription,
    kAudioFormatFlagIsPacked, kAudioFormatFlagIsSignedInteger, kAudioFormatLinearPCM, kAudioFormatMPEG4AAC,
};
use objc2_core_foundation::{
    CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType, kCFBooleanFalse, kCFBooleanTrue,
};
use objc2_core_media::{
    CMFormatDescription, CMSampleBuffer, CMTime, CMTimeFlags, CMVideoFormatDescriptionGetH264ParameterSetAtIndex,
    kCMSampleAttachmentKey_NotSync, kCMTimeInvalid, kCMVideoCodecType_H264,
};
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferCreate, CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow,
    CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
    kCVPixelFormatType_32BGRA, kCVReturnSuccess,
};
use objc2_video_toolbox::{
    VTCompressionSession, VTEncodeInfoFlags, VTSessionCopyProperty, VTSessionSetProperty,
    kVTCompressionPropertyKey_AllowFrameReordering, kVTCompressionPropertyKey_AverageBitRate,
    kVTCompressionPropertyKey_ColorPrimaries, kVTCompressionPropertyKey_ExpectedFrameRate,
    kVTCompressionPropertyKey_MaxFrameDelayCount, kVTCompressionPropertyKey_MaxKeyFrameInterval,
    kVTCompressionPropertyKey_ProfileLevel, kVTCompressionPropertyKey_RealTime,
    kVTCompressionPropertyKey_TransferFunction, kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder,
    kVTCompressionPropertyKey_YCbCrMatrix, kVTEncodeFrameOptionKey_ForceKeyFrame,
    kVTProfileLevel_H264_High_AutoLevel, kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder,
};
use shiguredo_mp4::boxes::{
    AudioSampleEntryFields, Avc1Box, AvccBox, EsdsBox, Mp4aBox, SampleEntry, VisualSampleEntryFields,
};
use shiguredo_mp4::descriptors::{DecoderConfigDescriptor, DecoderSpecificInfo, EsDescriptor, SlConfigDescriptor};
use shiguredo_mp4::mux::{Fmp4SegmentMuxer, Sample};
use shiguredo_mp4::{FixedPointNumber, TrackKind, Uint};

use crate::audio::{CHANNELS, SAMPLE_RATE};
use crate::camera::{self, PixelRect, Place};
use crate::media::{self, Clock, Muxer, Packet, TICKS_PER_SECOND};

pub type Outputs = media::Outputs<Mp4>;
pub type PendingFile = media::PendingFile<Mp4>;

/// Queued frames allowed in flight before the producer skips a slot.
const QUEUED_FRAMES: u64 = 16;
/// Pooled CPU pictures: newest + spare for concurrent capture/encoding.
const MAX_PICTURES: usize = 6;
/// Fragment duration in 100 ns ticks (500 ms, matching Windows and Linux).
const FRAGMENT_TICKS: i64 = TICKS_PER_SECOND / 2;
/// Video track timescale in MP4 (90 kHz, standard for H.264).
const VIDEO_TIMESCALE: u32 = 90_000;
/// Samples per AAC-LC frame (1024 frames per channel).
const AAC_SAMPLES_PER_FRAME: usize = 1024;
/// Bytes of S16LE interleaved stereo PCM per AAC-LC frame (1024 * 2 ch * 2 bytes = 4096).
const AAC_FRAME_BYTES: usize = AAC_SAMPLES_PER_FRAME * CHANNELS * 2;
/// Target AAC-LC bitrate (192 kbps, matching Windows and Linux).
const AAC_BITRATE: u32 = 192_000;

pub struct EncoderSettings {
    pub origin: (u32, u32),
    pub input: (u32, u32),
    pub output: (u32, u32),
    pub fps: u32,
    pub bitrate: u32,
    pub audio: bool,
    pub overlay: Option<Place>,
}

/// Captured BGRA frame slice.
pub struct FrameRef<'a> {
    pub data: &'a [u8],
    pub size: (u32, u32),
    pub stride: usize,
}

/// Stream format metadata passed to `Mp4::create`.
#[derive(Clone, Debug)]
pub enum StreamFormat {
    Video { width: u16, height: u16, sps: Vec<u8>, pps: Vec<u8> },
    Audio { sample_rate: u32, channels: u16 },
}

/// Raw pointer wrapper to send `VTCompressionSession` across the producer thread.
/// VideoToolbox sessions are thread-safe for encoding calls; we serialize lifecycle on stop.
struct VtSession(CFRetained<VTCompressionSession>);
unsafe impl Send for VtSession {}
unsafe impl Sync for VtSession {}

struct Inner {
    pictures: Mutex<Vec<Arc<Vec<u8>>>>,
    latest: Mutex<Option<Arc<Vec<u8>>>>,
    overlay: Mutex<Option<(Vec<u8>, PixelRect)>>,
    ready: AtomicBool,
    clock: Arc<Clock>,
    encoded: AtomicU64,
    lagged: AtomicU64,
    in_flight: AtomicU64,
    stop: AtomicBool,
    fps: u64,
    origin: (u32, u32),
    input: (u32, u32),
    output_size: (u32, u32),
    output: Arc<Mutex<Outputs>>,
}

struct CallbackContext {
    inner: Arc<Inner>,
}

pub struct Encoder {
    inner: Arc<Inner>,
    session: Option<Arc<VtSession>>,
    audio: Option<Mutex<AacEncoder>>,
    callback_ctx: *mut CallbackContext,
    producer: Option<JoinHandle<()>>,
    overlay: Mutex<Option<Place>>,
    name: String,
}

unsafe impl Send for Encoder {}
unsafe impl Sync for Encoder {}

impl Encoder {
    /// Creates a VideoToolbox H.264 encoder and starts `clock` (setting `started`).
    pub fn new(
        s: EncoderSettings,
        clock: Arc<Clock>,
        started: Arc<AtomicBool>,
        outputs: Arc<Mutex<Outputs>>,
    ) -> Result<Self, String> {
        let fps = s.fps.max(1);
        let audio = if s.audio {
            let aac = AacEncoder::new()?;
            outputs
                .lock()
                .unwrap()
                .set_audio_format(Some(StreamFormat::Audio { sample_rate: SAMPLE_RATE, channels: CHANNELS as u16 }));
            Some(Mutex::new(aac))
        } else {
            None
        };

        let inner = Arc::new(Inner {
            pictures: Mutex::new(Vec::new()),
            latest: Mutex::new(None),
            overlay: Mutex::new(None),
            ready: AtomicBool::new(false),
            clock,
            encoded: AtomicU64::new(0),
            lagged: AtomicU64::new(0),
            in_flight: AtomicU64::new(0),
            stop: AtomicBool::new(false),
            fps: fps as u64,
            origin: s.origin,
            input: s.input,
            output_size: s.output,
            output: outputs,
        });

        let callback_ctx = Box::into_raw(Box::new(CallbackContext { inner: inner.clone() }));
        let (session, hardware) = match create_vt_session(s.output, fps, s.bitrate, callback_ctx) {
            Ok(v) => v,
            Err(e) => {
                // SAFETY: session was not created, so callback will never fire.
                unsafe { drop(Box::from_raw(callback_ctx)) };
                return Err(e);
            }
        };
        let session = Arc::new(VtSession(session));
        let name = if hardware {
            "VideoToolbox H.264 (hardware)".to_owned()
        } else {
            "VideoToolbox H.264 (software)".to_owned()
        };

        // Time starts now so encoder setup is not counted as lag.
        inner.clock.restart();
        started.store(true, Ordering::Release);

        let producer = thread::Builder::new()
            .name("video-frames".into())
            .spawn({
                let inner = inner.clone();
                let session = session.clone();
                move || produce_frames(&inner, &session)
            })
            .map_err(|e| e.to_string())?;

        Ok(Self {
            inner,
            session: Some(session),
            audio,
            callback_ctx,
            producer: Some(producer),
            overlay: Mutex::new(s.overlay),
            name,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Copies the recorded part of a captured BGRA frame into a free pooled buffer.
    pub fn push_frame(&self, frame: &FrameRef) {
        let bytes = self.inner.input.0 as usize * self.inner.input.1 as usize * 4;
        let mut pictures = self.inner.pictures.lock().unwrap();
        let Some(free) = free_picture(&mut pictures, bytes) else { return };
        let picture = Arc::get_mut(&mut pictures[free]).expect("nothing else holds a free picture");
        copy_region(frame, self.inner.origin, picture, self.inner.input);
        *self.inner.latest.lock().unwrap() = Some(pictures[free].clone());
        self.inner.ready.store(true, Ordering::Release);
    }

    pub fn overlay_rect(&self, camera: (u32, u32)) -> Option<PixelRect> {
        self.overlay.lock().unwrap().map(|place| camera::overlay_rect(self.inner.input, camera, place))
    }

    pub fn set_overlay_place(&self, place: Place) {
        if let Some(current) = self.overlay.lock().unwrap().as_mut() {
            *current = place;
        }
    }

    pub fn clear_overlay(&self) {
        *self.inner.overlay.lock().unwrap() = None;
    }

    pub fn push_overlay(&self, rect: PixelRect, pixels: &[u8]) {
        *self.inner.overlay.lock().unwrap() = Some((pixels.to_vec(), rect));
    }

    /// Encodes interleaved 16-bit stereo PCM from the shared `audio::Mixer` into AAC-LC packets.
    pub fn push_audio(&self, pcm: Vec<u8>) {
        let Some(audio) = &self.audio else { return };
        let mut aac = audio.lock().unwrap();
        match aac.encode(&pcm) {
            Ok(packets) if !packets.is_empty() => {
                self.inner.output.lock().unwrap().audio(packets);
            }
            Ok(_) => {}
            Err(e) => {
                self.inner.output.lock().unwrap().record_error(e);
            }
        }
    }

    pub fn stats(&self) -> (u64, u64) {
        (self.inner.encoded.load(Ordering::Relaxed), self.inner.lagged.load(Ordering::Relaxed))
    }

    pub fn finish(mut self) -> Option<PendingFile> {
        self.stop();
        self.inner.output.lock().unwrap().take_file()
    }

    fn stop(&mut self) {
        self.inner.stop.store(true, Ordering::Release);
        if let Some(producer) = self.producer.take() {
            let _ = producer.join();
        }
        if let Some(session) = self.session.take() {
            unsafe {
                session.0.complete_frames(kCMTimeInvalid);
                session.0.invalidate();
            }
            drop(session);
        }
        if !self.callback_ctx.is_null() {
            // SAFETY: session has been completed and invalidated; no more callbacks will fire.
            unsafe { drop(Box::from_raw(self.callback_ctx)) };
            self.callback_ctx = ptr::null_mut();
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        self.stop();
        if let Some(file) = self.inner.output.lock().unwrap().take_file() {
            let _ = file.finish();
        }
    }
}

fn create_vt_session(
    (width, height): (u32, u32),
    fps: u32,
    bitrate: u32,
    callback_ctx: *mut CallbackContext,
) -> Result<(CFRetained<VTCompressionSession>, bool), String> {
    let spec: CFRetained<CFDictionary<CFString, CFBoolean>> = unsafe {
        CFDictionary::from_slices(
            &[kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder],
            &[kCFBooleanTrue.expect("kCFBooleanTrue")],
        )
    };

    let mut raw_session: *mut VTCompressionSession = ptr::null_mut();
    let status = unsafe {
        VTCompressionSession::create(
            None,
            width as i32,
            height as i32,
            kCMVideoCodecType_H264,
            Some(spec.as_opaque()),
            None,
            None,
            Some(vt_output_callback),
            callback_ctx.cast::<c_void>(),
            NonNull::from(&mut raw_session),
        )
    };
    if status != 0 || raw_session.is_null() {
        return Err(format!("VTCompressionSession::create failed (OSStatus {status})"));
    }
    // SAFETY: `VTCompressionSession::create` follows the Create Rule (+1 retained).
    let session = unsafe { CFRetained::from_raw(NonNull::new_unchecked(raw_session)) };

    let set_bool = |key: &CFString, value: bool| {
        let cf_val: &CFBoolean = if value {
            unsafe { kCFBooleanTrue.expect("kCFBooleanTrue") }
        } else {
            unsafe { kCFBooleanFalse.expect("kCFBooleanFalse") }
        };
        unsafe { VTSessionSetProperty(&session, key, Some(cf_val.as_ref())) }
    };
    let set_i32 = |key: &CFString, value: i32| {
        let num = CFNumber::new_i32(value);
        unsafe { VTSessionSetProperty(&session, key, Some(num.as_ref())) }
    };

    unsafe {
        let _ = set_bool(kVTCompressionPropertyKey_RealTime, true);
        let _ = set_bool(kVTCompressionPropertyKey_AllowFrameReordering, false);
        let _ = set_i32(kVTCompressionPropertyKey_MaxFrameDelayCount, 0);
        let _ = set_i32(kVTCompressionPropertyKey_AverageBitRate, bitrate as i32);
        let _ = set_i32(kVTCompressionPropertyKey_ExpectedFrameRate, fps as i32);
        let _ = set_i32(kVTCompressionPropertyKey_MaxKeyFrameInterval, (fps * 2) as i32);
        let _ = VTSessionSetProperty(
            &session,
            kVTCompressionPropertyKey_ProfileLevel,
            Some(kVTProfileLevel_H264_High_AutoLevel.as_ref()),
        );
        // Signal BT.709 colorimetry for sharp HD playback.
        let bt709 = CFString::from_static_str("ITU_R_709_2");
        let _ = VTSessionSetProperty(&session, kVTCompressionPropertyKey_ColorPrimaries, Some(bt709.as_ref()));
        let _ = VTSessionSetProperty(&session, kVTCompressionPropertyKey_TransferFunction, Some(bt709.as_ref()));
        let _ = VTSessionSetProperty(&session, kVTCompressionPropertyKey_YCbCrMatrix, Some(bt709.as_ref()));
    }

    let prep = unsafe { session.prepare_to_encode_frames() };
    if prep != 0 {
        unsafe { session.invalidate() };
        return Err(format!("VTCompressionSession::prepare_to_encode_frames failed (OSStatus {prep})"));
    }

    let hardware = is_using_hardware(&session);
    Ok((session, hardware))
}

fn is_using_hardware(session: &VTCompressionSession) -> bool {
    let mut out: *const CFType = ptr::null();
    let status = unsafe {
        VTSessionCopyProperty(
            session,
            kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder,
            None,
            (&mut out as *mut *const CFType).cast::<c_void>(),
        )
    };
    if status != 0 || out.is_null() {
        return false;
    }
    let val = unsafe { CFRetained::from_raw(NonNull::new_unchecked(out as *mut CFType)) };
    val.downcast::<CFBoolean>().is_ok_and(|b| b.value())
}

unsafe extern "C-unwind" fn vt_output_callback(
    output_callback_ref_con: *mut c_void,
    _source_frame_ref_con: *mut c_void,
    status: i32,
    _info_flags: VTEncodeInfoFlags,
    sample_buffer: *mut CMSampleBuffer,
) {
    if output_callback_ref_con.is_null() {
        return;
    }
    let ctx = unsafe { &*(output_callback_ref_con as *const CallbackContext) };
    ctx.inner.in_flight.fetch_sub(1, Ordering::Relaxed);
    if status != 0 {
        ctx.inner.output.lock().unwrap().record_error(format!("VideoToolbox encode error (OSStatus {status})"));
        return;
    }
    let Some(sample) = (unsafe { sample_buffer.as_ref() }) else { return };
    let Some(packet) = sample_to_packet(sample) else { return };
    let (w, h) = ctx.inner.output_size;
    ctx.inner.output.lock().unwrap().video(packet, || extract_video_format(sample, w as u16, h as u16));
}

fn sample_to_packet(sample: &CMSampleBuffer) -> Option<Packet> {
    let block = unsafe { sample.data_buffer() }?;
    let len = unsafe { block.data_length() };
    if len == 0 {
        return None;
    }
    let mut bytes = vec![0u8; len];
    let status = unsafe { block.copy_data_bytes(0, len, NonNull::new(bytes.as_mut_ptr().cast())?) };
    if status != 0 {
        return None;
    }
    let pts = unsafe { sample.presentation_time_stamp() };
    let dur = unsafe { sample.duration() };
    let time = cmtime_to_ticks(pts)?;
    let duration = cmtime_to_ticks(dur).unwrap_or(0);
    let key = is_sample_keyframe(sample);
    Some(Packet { data: bytes.into(), time, duration, key })
}

fn cmtime_to_ticks(t: CMTime) -> Option<i64> {
    if !t.flags.contains(CMTimeFlags::Valid) || t.timescale <= 0 {
        return None;
    }
    Some((t.value as i128 * TICKS_PER_SECOND as i128 / t.timescale as i128) as i64)
}

fn is_sample_keyframe(sample: &CMSampleBuffer) -> bool {
    let Some(attachments) = (unsafe { sample.sample_attachments_array(false) }) else {
        return true;
    };
    if attachments.count() == 0 {
        return true;
    }
    let dict_ptr = unsafe { attachments.value_at_index(0) };
    if dict_ptr.is_null() {
        return true;
    }
    let dict = unsafe { &*(dict_ptr as *const CFDictionary) };
    let key: &CFType = unsafe { kCMSampleAttachmentKey_NotSync.as_ref() };
    let val_ptr = unsafe { dict.value(key as *const CFType as *const c_void) };
    if val_ptr.is_null() {
        return true;
    }
    let val = unsafe { &*(val_ptr as *const CFBoolean) };
    !val.value()
}

fn extract_video_format(sample: &CMSampleBuffer, width: u16, height: u16) -> Result<StreamFormat, String> {
    let desc = unsafe { sample.format_description() }.ok_or("no VideoToolbox format description")?;
    let (sps, pps) = h264_sps_pps(&desc)?;
    Ok(StreamFormat::Video { width, height, sps, pps })
}

fn h264_sps_pps(desc: &CMFormatDescription) -> Result<(Vec<u8>, Vec<u8>), String> {
    let read_set = |idx: usize| -> Result<Vec<u8>, String> {
        let mut ptr: *const u8 = ptr::null();
        let mut size: usize = 0;
        let status = unsafe {
            CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                desc,
                idx,
                &mut ptr,
                &mut size,
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        if status != 0 || ptr.is_null() || size == 0 {
            return Err(format!("failed to read H.264 parameter set {idx} (OSStatus {status})"));
        }
        Ok(unsafe { std::slice::from_raw_parts(ptr, size) }.to_vec())
    };
    Ok((read_set(0)?, read_set(1)?))
}

fn produce_frames(inner: &Inner, session: &VtSession) {
    let fps = inner.fps;
    let mut n = 0u64;
    let frame_ticks = TICKS_PER_SECOND / fps as i64;
    let (iw, ih) = inner.input;

    while !inner.stop.load(Ordering::Acquire) {
        let now = inner.clock.elapsed();
        let due = Duration::from_nanos(n * 1_000_000_000 / fps);
        if !inner.ready.load(Ordering::Acquire) || now < due {
            thread::sleep(due.saturating_sub(now).clamp(Duration::from_millis(1), Duration::from_millis(5)));
            continue;
        }
        let current = (now.as_nanos() * fps as u128 / 1_000_000_000) as u64;
        if current > n + 1 {
            inner.lagged.fetch_add(current - n, Ordering::Relaxed);
            n = current;
        }
        if inner.in_flight.load(Ordering::Relaxed) > QUEUED_FRAMES {
            inner.lagged.fetch_add(1, Ordering::Relaxed);
            n += 1;
            continue;
        }
        let Some(picture) = inner.latest.lock().unwrap().clone() else { continue };

        let cv_buf = match create_pixel_buffer(iw, ih) {
            Ok(b) => b,
            Err(e) => {
                inner.output.lock().unwrap().record_error(e);
                break;
            }
        };
        let overlay = inner.overlay.lock().unwrap().clone();
        if let Err(e) = fill_pixel_buffer(&cv_buf, &picture, (iw, ih), overlay.as_ref()) {
            inner.output.lock().unwrap().record_error(e);
            break;
        }

        let force_key = inner.output.lock().unwrap().take_keyframe_request();
        let props = force_key.then(force_keyframe_props);

        let pts = unsafe { CMTime::new(n as i64 * frame_ticks, TICKS_PER_SECOND as i32) };
        let dur = unsafe { CMTime::new(frame_ticks, TICKS_PER_SECOND as i32) };
        inner.in_flight.fetch_add(1, Ordering::Relaxed);
        let status = unsafe {
            session.0.encode_frame(
                &cv_buf,
                pts,
                dur,
                props.as_deref().map(CFDictionary::as_opaque),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        if status != 0 {
            inner.in_flight.fetch_sub(1, Ordering::Relaxed);
            inner.output.lock().unwrap().record_error(format!("VTCompressionSession::encode_frame failed (OSStatus {status})"));
            break;
        }
        inner.encoded.fetch_add(1, Ordering::Relaxed);
        n += 1;
    }
}

fn force_keyframe_props() -> CFRetained<CFDictionary<CFString, CFBoolean>> {
    unsafe {
        CFDictionary::from_slices(
            &[kVTEncodeFrameOptionKey_ForceKeyFrame],
            &[kCFBooleanTrue.expect("kCFBooleanTrue")],
        )
    }
}

fn create_pixel_buffer(width: u32, height: u32) -> Result<CFRetained<CVPixelBuffer>, String> {
    let mut raw: *mut CVPixelBuffer = ptr::null_mut();
    let status = unsafe {
        CVPixelBufferCreate(
            None,
            width as usize,
            height as usize,
            kCVPixelFormatType_32BGRA,
            None,
            NonNull::from(&mut raw),
        )
    };
    if status != kCVReturnSuccess || raw.is_null() {
        return Err(format!("CVPixelBufferCreate failed ({status})"));
    }
    Ok(unsafe { CFRetained::from_raw(NonNull::new_unchecked(raw)) })
}

fn fill_pixel_buffer(
    buf: &CVPixelBuffer,
    bgra: &[u8],
    (w, h): (u32, u32),
    overlay: Option<&(Vec<u8>, PixelRect)>,
) -> Result<(), String> {
    let lock_status = unsafe { CVPixelBufferLockBaseAddress(buf, CVPixelBufferLockFlags(0)) };
    if lock_status != kCVReturnSuccess {
        return Err(format!("CVPixelBufferLockBaseAddress failed ({lock_status})"));
    }
    let base = CVPixelBufferGetBaseAddress(buf) as *mut u8;
    let bpr = CVPixelBufferGetBytesPerRow(buf);
    let row_bytes = w as usize * 4;
    if !base.is_null() && bpr >= row_bytes {
        let dst = unsafe { std::slice::from_raw_parts_mut(base, bpr * h as usize) };
        for y in 0..h as usize {
            let src_row = &bgra[y * row_bytes..(y + 1) * row_bytes];
            dst[y * bpr..y * bpr + row_bytes].copy_from_slice(src_row);
        }
        if let Some((pixels, rect)) = overlay {
            paste_strided(dst, bpr, *rect, pixels);
        }
    }
    unsafe { CVPixelBufferUnlockBaseAddress(buf, CVPixelBufferLockFlags(0)) };
    Ok(())
}

fn paste_strided(dst: &mut [u8], bpr: usize, (x, y, w, h): PixelRect, pixels: &[u8]) {
    let (x, y, w, h) = (x as usize, y as usize, w as usize, h as usize);
    for row in 0..h {
        let start = (y + row) * bpr + x * 4;
        let Some(slice) = dst.get_mut(start..start + w * 4) else { break };
        slice.copy_from_slice(&pixels[row * w * 4..(row + 1) * w * 4]);
    }
}

fn copy_region(frame: &FrameRef, origin: (u32, u32), canvas: &mut [u8], size: (u32, u32)) {
    let (w, h) = (size.0 as usize, size.1 as usize);
    let (ox, oy) = (origin.0 as usize, origin.1 as usize);
    let (fw, fh) = (frame.size.0 as usize, frame.size.1 as usize);
    let width = fw.saturating_sub(ox).min(w);
    for y in 0..h {
        let row = &mut canvas[y * w * 4..(y + 1) * w * 4];
        let src_y = oy + y;
        if src_y < fh && width > 0 {
            let start = src_y * frame.stride + ox * 4;
            row[..width * 4].copy_from_slice(&frame.data[start..start + width * 4]);
            row[width * 4..].fill(0);
        } else {
            row.fill(0);
        }
    }
}

fn free_picture(pictures: &mut Vec<Arc<Vec<u8>>>, bytes: usize) -> Option<usize> {
    if let Some(i) = pictures.iter().position(|p| Arc::strong_count(p) == 1) {
        return Some(i);
    }
    (pictures.len() < MAX_PICTURES).then(|| {
        pictures.push(Arc::new(vec![0; bytes]));
        pictures.len() - 1
    })
}

// ---------------------------------------------------------------------------
// AudioToolbox AAC-LC Encoder (`AudioConverter`)
// ---------------------------------------------------------------------------

struct AacEncoder {
    converter: AudioConverterRef,
    pcm_buf: Vec<u8>,
    out_buf: Vec<u8>,
    samples_encoded: u64,
}

// SAFETY: `AacEncoder` is only accessed through `Mutex<AacEncoder>`.
unsafe impl Send for AacEncoder {}

struct PcmFeed {
    ptr: *const u8,
    len: usize,
    consumed: bool,
}

const NO_MORE_DATA_ERR: i32 = -1;

unsafe extern "C-unwind" fn aac_input_proc(
    _converter: AudioConverterRef,
    io_number_data_packets: NonNull<u32>,
    io_data: NonNull<AudioBufferList>,
    _out_data_packet_description: *mut *mut AudioStreamPacketDescription,
    in_user_data: *mut c_void,
) -> i32 {
    if in_user_data.is_null() {
        unsafe { *io_number_data_packets.as_ptr() = 0 };
        return NO_MORE_DATA_ERR;
    }
    let feed = unsafe { &mut *(in_user_data as *mut PcmFeed) };
    if feed.consumed || feed.len == 0 {
        unsafe { *io_number_data_packets.as_ptr() = 0 };
        return NO_MORE_DATA_ERR;
    }
    let frames = (feed.len / (CHANNELS * 2)) as u32;
    feed.consumed = true;
    unsafe {
        *io_number_data_packets.as_ptr() = frames;
        let list = &mut *io_data.as_ptr();
        list.mNumberBuffers = 1;
        list.mBuffers[0] = AudioBuffer {
            mNumberChannels: CHANNELS as u32,
            mDataByteSize: feed.len as u32,
            mData: feed.ptr as *mut c_void,
        };
    }
    0
}

impl AacEncoder {
    fn new() -> Result<Self, String> {
        let src = AudioStreamBasicDescription {
            mSampleRate: SAMPLE_RATE as f64,
            mFormatID: kAudioFormatLinearPCM,
            mFormatFlags: kAudioFormatFlagIsSignedInteger | kAudioFormatFlagIsPacked,
            mBytesPerPacket: (CHANNELS * 2) as u32,
            mFramesPerPacket: 1,
            mBytesPerFrame: (CHANNELS * 2) as u32,
            mChannelsPerFrame: CHANNELS as u32,
            mBitsPerChannel: 16,
            mReserved: 0,
        };
        let dst = AudioStreamBasicDescription {
            mSampleRate: SAMPLE_RATE as f64,
            mFormatID: kAudioFormatMPEG4AAC,
            mFormatFlags: 0,
            mBytesPerPacket: 0,
            mFramesPerPacket: AAC_SAMPLES_PER_FRAME as u32,
            mBytesPerFrame: 0,
            mChannelsPerFrame: CHANNELS as u32,
            mBitsPerChannel: 0,
            mReserved: 0,
        };
        let mut converter: AudioConverterRef = ptr::null_mut();
        let status = unsafe {
            AudioConverterNew(
                NonNull::from(&src),
                NonNull::from(&dst),
                NonNull::from(&mut converter),
            )
        };
        if status != 0 || converter.is_null() {
            return Err(format!("AudioConverterNew (AAC) failed (OSStatus {status})"));
        }
        let bitrate = AAC_BITRATE;
        unsafe {
            let _ = AudioConverterSetProperty(
                converter,
                kAudioConverterEncodeBitRate,
                std::mem::size_of::<u32>() as u32,
                NonNull::from(&bitrate).cast::<c_void>(),
            );
        }
        Ok(Self {
            converter,
            pcm_buf: Vec::with_capacity(AAC_FRAME_BYTES * 4),
            out_buf: vec![0u8; 4096],
            samples_encoded: 0,
        })
    }

    fn encode(&mut self, pcm: &[u8]) -> Result<Vec<Packet>, String> {
        self.pcm_buf.extend_from_slice(pcm);
        let mut packets = Vec::new();
        while self.pcm_buf.len() >= AAC_FRAME_BYTES {
            let mut feed = PcmFeed {
                ptr: self.pcm_buf.as_ptr(),
                len: AAC_FRAME_BYTES,
                consumed: false,
            };
            let mut out_packets: u32 = 1;
            let mut out_list = AudioBufferList {
                mNumberBuffers: 1,
                mBuffers: [AudioBuffer {
                    mNumberChannels: CHANNELS as u32,
                    mDataByteSize: self.out_buf.len() as u32,
                    mData: self.out_buf.as_mut_ptr().cast::<c_void>(),
                }],
            };
            let mut packet_desc = AudioStreamPacketDescription {
                mStartOffset: 0,
                mVariableFramesInPacket: 0,
                mDataByteSize: 0,
            };
            let status = unsafe {
                AudioConverterFillComplexBuffer(
                    self.converter,
                    Some(aac_input_proc),
                    (&mut feed as *mut PcmFeed).cast::<c_void>(),
                    NonNull::from(&mut out_packets),
                    NonNull::from(&mut out_list),
                    &mut packet_desc,
                )
            };
            if feed.consumed {
                self.pcm_buf.drain(..AAC_FRAME_BYTES);
            }
            if status != 0 && status != NO_MORE_DATA_ERR {
                return Err(format!("AudioConverterFillComplexBuffer failed (OSStatus {status})"));
            }
            let size = out_list.mBuffers[0].mDataByteSize as usize;
            if out_packets > 0 && size > 0 {
                let time = (self.samples_encoded as i128 * TICKS_PER_SECOND as i128 / SAMPLE_RATE as i128) as i64;
                let duration = (AAC_SAMPLES_PER_FRAME as i128 * TICKS_PER_SECOND as i128 / SAMPLE_RATE as i128) as i64;
                self.samples_encoded += AAC_SAMPLES_PER_FRAME as u64;
                packets.push(Packet {
                    data: self.out_buf[..size].into(),
                    time,
                    duration,
                    key: true,
                });
            }
        }
        Ok(packets)
    }
}

impl Drop for AacEncoder {
    fn drop(&mut self) {
        if !self.converter.is_null() {
            unsafe {
                AudioConverterDispose(self.converter);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Crash-safe Fragmented MP4 Muxer (`shiguredo_mp4` + `crate::mp4::defragment`)
// ---------------------------------------------------------------------------

struct PendingPacket {
    video: bool,
    duration_ticks: i64,
    key: bool,
    data: Arc<[u8]>,
}

struct Mp4State {
    writer: BufWriter<File>,
    muxer: Fmp4SegmentMuxer,
    video_entry: SampleEntry,
    audio_entry: Option<SampleEntry>,
    init_written: bool,
    video_entry_sent: bool,
    audio_entry_sent: bool,
    pending: Vec<PendingPacket>,
    frag_start_ticks: Option<i64>,
}

pub struct Mp4 {
    path: PathBuf,
    start: i64,
    state: Mutex<Mp4State>,
}

impl Muxer for Mp4 {
    type Format = StreamFormat;

    fn create(path: &Path, video: &StreamFormat, audio: Option<&StreamFormat>, start: i64) -> Result<Self, String> {
        let video_entry = make_video_entry(video)?;
        let audio_entry = audio.map(make_audio_entry).transpose()?;
        let file = File::create(path).map_err(|e| e.to_string())?;
        // Hold exclusive lock while writing so `mp4::repair` in another instance skips it.
        let _ = file.try_lock();
        let muxer = Fmp4SegmentMuxer::new().map_err(|e| e.to_string())?;
        Ok(Self {
            path: path.to_owned(),
            start,
            state: Mutex::new(Mp4State {
                writer: BufWriter::new(file),
                muxer,
                video_entry,
                audio_entry,
                init_written: false,
                video_entry_sent: false,
                audio_entry_sent: false,
                pending: Vec::new(),
                frag_start_ticks: None,
            }),
        })
    }

    fn write(&self, video: bool, packet: &Packet) -> Result<(), String> {
        let time = packet.time - self.start;
        if time < 0 {
            return Ok(());
        }
        let mut st = self.state.lock().unwrap();
        let frag_start = *st.frag_start_ticks.get_or_insert(time);
        st.pending.push(PendingPacket {
            video,
            duration_ticks: packet.duration.max(1),
            key: packet.key,
            data: packet.data.clone(),
        });
        if time - frag_start >= FRAGMENT_TICKS {
            // Before writing the init segment, wait for at least one video sample (and audio if enabled).
            let ready_for_init = st.init_written || {
                let has_v = st.pending.iter().any(|p| p.video);
                let has_a = st.audio_entry.is_none() || st.pending.iter().any(|p| !p.video);
                has_v && has_a
            };
            if ready_for_init {
                flush_fragment(&mut st)?;
            }
        }
        Ok(())
    }

    fn finish(self) -> Result<(), String> {
        let mut st = self.state.into_inner().unwrap();
        if !st.pending.is_empty() {
            flush_fragment(&mut st)?;
        }
        st.writer.flush().map_err(|e| e.to_string())?;
        drop(st);
        // Convert fragmented MP4 into regular MP4 in place; if this fails, the fMP4 still plays.
        let _ = crate::mp4::defragment(&self.path);
        Ok(())
    }
}

fn flush_fragment(st: &mut Mp4State) -> Result<(), String> {
    if st.pending.is_empty() {
        return Ok(());
    }
    // `Fmp4SegmentMuxer` requires each track's samples to be contiguous in the segment payload
    // (one `traf`/`trun` run per track), so group video samples first and audio samples second
    // while preserving per-track order.
    st.pending.sort_by_key(|p| !p.video);

    let video_ts = NonZeroU32::new(VIDEO_TIMESCALE).unwrap();
    let audio_ts = NonZeroU32::new(SAMPLE_RATE).unwrap();

    let mut samples = Vec::with_capacity(st.pending.len());
    let mut offset = 0u64;
    for p in &st.pending {
        let (track_kind, timescale, duration, sample_entry) = if p.video {
            let entry = (!st.video_entry_sent).then(|| {
                st.video_entry_sent = true;
                st.video_entry.clone()
            });
            let dur = ((p.duration_ticks as u128 * VIDEO_TIMESCALE as u128) / TICKS_PER_SECOND as u128).max(1) as u32;
            (TrackKind::Video, video_ts, dur, entry)
        } else {
            let entry = (!st.audio_entry_sent).then(|| {
                st.audio_entry_sent = true;
                st.audio_entry.clone().expect("audio track configured")
            });
            let dur = ((p.duration_ticks as u128 * SAMPLE_RATE as u128) / TICKS_PER_SECOND as u128).max(1) as u32;
            (TrackKind::Audio, audio_ts, dur, entry)
        };
        samples.push(Sample {
            track_kind,
            timescale,
            sample_entry,
            duration,
            keyframe: p.key,
            composition_time_offset: None,
            data_offset: offset,
            data_size: p.data.len(),
        });
        offset += p.data.len() as u64;
    }

    let meta = st.muxer.create_media_segment_metadata(&samples).map_err(|e| e.to_string())?;
    if !st.init_written {
        let init = st.muxer.init_segment_bytes().map_err(|e| e.to_string())?;
        st.writer.write_all(&init).map_err(|e| e.to_string())?;
        st.init_written = true;
    }
    st.writer.write_all(&meta).map_err(|e| e.to_string())?;
    for p in &st.pending {
        st.writer.write_all(&p.data).map_err(|e| e.to_string())?;
    }
    st.writer.flush().map_err(|e| e.to_string())?;
    st.pending.clear();
    st.frag_start_ticks = None;
    Ok(())
}

fn make_video_entry(format: &StreamFormat) -> Result<SampleEntry, String> {
    let StreamFormat::Video { width, height, sps, pps } = format else {
        return Err("expected video format".to_owned());
    };
    if sps.len() < 4 {
        return Err("H.264 SPS too short".to_owned());
    }
    let high_profile = matches!(sps[1], 100 | 110 | 122 | 144);
    Ok(SampleEntry::Avc1(Avc1Box {
        visual: VisualSampleEntryFields {
            data_reference_index: VisualSampleEntryFields::DEFAULT_DATA_REFERENCE_INDEX,
            width: *width,
            height: *height,
            horizresolution: VisualSampleEntryFields::DEFAULT_HORIZRESOLUTION,
            vertresolution: VisualSampleEntryFields::DEFAULT_VERTRESOLUTION,
            frame_count: VisualSampleEntryFields::DEFAULT_FRAME_COUNT,
            compressorname: VisualSampleEntryFields::NULL_COMPRESSORNAME,
            depth: VisualSampleEntryFields::DEFAULT_DEPTH,
        },
        avcc_box: AvccBox {
            avc_profile_indication: sps[1],
            profile_compatibility: sps[2],
            avc_level_indication: sps[3],
            length_size_minus_one: Uint::new(3),
            sps_list: vec![sps.clone()],
            pps_list: vec![pps.clone()],
            chroma_format: high_profile.then_some(Uint::new(1)), // 4:2:0
            bit_depth_luma_minus8: high_profile.then_some(Uint::new(0)),
            bit_depth_chroma_minus8: high_profile.then_some(Uint::new(0)),
            sps_ext_list: vec![],
        },
        unknown_boxes: vec![],
    }))
}

fn make_audio_entry(format: &StreamFormat) -> Result<SampleEntry, String> {
    let StreamFormat::Audio { sample_rate, channels } = format else {
        return Err("expected audio format".to_owned());
    };
    // AudioSpecificConfig for AAC-LC, 48 kHz, stereo: [0x11, 0x90].
    let _ = CHANNELS;
    let asc = vec![0x11, 0x90];
    Ok(SampleEntry::Mp4a(Mp4aBox {
        audio: AudioSampleEntryFields {
            data_reference_index: AudioSampleEntryFields::DEFAULT_DATA_REFERENCE_INDEX,
            channelcount: *channels,
            samplesize: AudioSampleEntryFields::DEFAULT_SAMPLESIZE,
            samplerate: FixedPointNumber::new(*sample_rate as u16, 0),
        },
        esds_box: EsdsBox {
            es: EsDescriptor {
                es_id: 2,
                stream_priority: Uint::new(0),
                depends_on_es_id: None,
                url_string: None,
                ocr_es_id: None,
                dec_config_descr: DecoderConfigDescriptor {
                    object_type_indication: DecoderConfigDescriptor::OBJECT_TYPE_INDICATION_AUDIO_ISO_IEC_14496_3,
                    stream_type: DecoderConfigDescriptor::STREAM_TYPE_AUDIO,
                    up_stream: DecoderConfigDescriptor::UP_STREAM_FALSE,
                    buffer_size_db: Uint::new(0),
                    max_bitrate: 192_000,
                    avg_bitrate: 192_000,
                    dec_specific_info: Some(DecoderSpecificInfo { payload: asc }),
                },
                sl_config_descr: SlConfigDescriptor,
            },
        },
        unknown_boxes: vec![],
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fmp4_muxer_defragments_cleanly_with_shared_mp4_module() {
        let path = std::env::temp_dir().join(format!("obs-lite-mac-fmp4-{}.mp4", std::process::id()));
        let video_fmt = StreamFormat::Video {
            width: 320,
            height: 240,
            sps: vec![0x67, 0x64, 0x00, 0x1e],
            pps: vec![0x68, 0xee, 0x3c, 0x80],
        };
        let muxer = Mp4::create(&path, &video_fmt, None, 0).unwrap();
        let step = TICKS_PER_SECOND / 30;
        for i in 0..45i64 {
            let mut payload = vec![0u8; 64];
            let nal_len = (payload.len() - 4) as u32;
            payload[..4].copy_from_slice(&nal_len.to_be_bytes());
            payload[4] = if i % 30 == 0 { 0x65 } else { 0x41 };
            muxer
                .write(true, &Packet { data: payload.into(), time: i * step, duration: step, key: i % 30 == 0 })
                .unwrap();
        }
        muxer.finish().unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert!(bytes.len() > 256);
        assert!(bytes.windows(4).any(|w| w == b"moov"), "defragmented MP4 must have a moov box");
        assert!(!bytes.windows(4).any(|w| w == b"moof"), "defragmented MP4 should have no moof boxes left");
    }

    #[test]
    fn fmp4_muxer_handles_interleaved_video_and_audio_packets() {
        let path = std::env::temp_dir().join(format!("obs-lite-mac-interleaved-{}.mp4", std::process::id()));
        let video_fmt = StreamFormat::Video {
            width: 320,
            height: 240,
            sps: vec![0x67, 0x64, 0x00, 0x1e],
            pps: vec![0x68, 0xee, 0x3c, 0x80],
        };
        let audio_fmt = StreamFormat::Audio { sample_rate: SAMPLE_RATE, channels: CHANNELS as u16 };
        let muxer = Mp4::create(&path, &video_fmt, Some(&audio_fmt), 0).unwrap();
        let v_step = TICKS_PER_SECOND / 30;
        let a_step = (AAC_SAMPLES_PER_FRAME as i64 * TICKS_PER_SECOND) / SAMPLE_RATE as i64;
        for i in 0..45i64 {
            let mut v = vec![0u8; 48];
            let nal_len = (v.len() - 4) as u32;
            v[..4].copy_from_slice(&nal_len.to_be_bytes());
            v[4] = if i % 30 == 0 { 0x65 } else { 0x41 };
            muxer
                .write(true, &Packet { data: v.into(), time: i * v_step, duration: v_step, key: i % 30 == 0 })
                .unwrap();
            muxer
                .write(false, &Packet { data: vec![0x21; 32].into(), time: i * a_step, duration: a_step, key: true })
                .unwrap();
        }
        muxer.finish().unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert!(bytes.windows(4).any(|w| w == b"avc1"));
        assert!(bytes.windows(4).any(|w| w == b"mp4a"));
        assert!(!bytes.windows(4).any(|w| w == b"moof"));
    }

    #[test]
    fn videotoolbox_encodes_a_synthetic_frame() {
        let clock = Arc::new(Clock::new());
        let started = Arc::new(AtomicBool::new(false));
        let outputs: Arc<Mutex<Outputs>> = Arc::default();
        let path = std::env::temp_dir().join(format!("obs-lite-mac-vt-{}.mp4", std::process::id()));
        outputs.lock().unwrap().start_file(path.clone());
        let settings = EncoderSettings {
            origin: (0, 0),
            input: (320, 240),
            output: (320, 240),
            fps: 30,
            bitrate: 1_500_000,
            audio: false,
            overlay: None,
        };
        let encoder = Encoder::new(settings, clock, started, outputs).unwrap();
        let bgra = [0u8, 128, 255, 255].repeat(320 * 240);
        encoder.push_frame(&FrameRef { data: &bgra, size: (320, 240), stride: 320 * 4 });
        thread::sleep(Duration::from_millis(250));
        let (encoded, _) = encoder.stats();
        assert!(encoded > 0, "expected at least 1 encoded frame");
        let pending = encoder.finish().expect("pending file");
        let saved = pending.finish().unwrap();
        let meta = std::fs::metadata(&saved).unwrap();
        let _ = std::fs::remove_file(&saved);
        assert!(meta.len() > 512, "MP4 too small: {}", meta.len());
    }

    #[test]
    fn audiotoolbox_encodes_pcm_to_aac_and_muxes_av_mp4() {
        let clock = Arc::new(Clock::new());
        let started = Arc::new(AtomicBool::new(false));
        let outputs: Arc<Mutex<Outputs>> = Arc::default();
        let path = std::env::temp_dir().join(format!("obs-lite-mac-av-{}.mp4", std::process::id()));
        outputs.lock().unwrap().start_file(path.clone());
        let settings = EncoderSettings {
            origin: (0, 0),
            input: (320, 240),
            output: (320, 240),
            fps: 30,
            bitrate: 1_500_000,
            audio: true,
            overlay: None,
        };
        let encoder = Encoder::new(settings, clock, started, outputs).unwrap();
        let bgra = [40u8, 120, 220, 255].repeat(320 * 240);
        encoder.push_frame(&FrameRef { data: &bgra, size: (320, 240), stride: 320 * 4 });
        // Push ~0.6 s of 440 Hz stereo S16LE sine wave so at least one 500 ms fragment flushes.
        let frames = (SAMPLE_RATE as usize * 6) / 10;
        let pcm: Vec<u8> = (0..frames)
            .flat_map(|i| {
                let s = ((i as f32 * 440.0 * std::f32::consts::TAU / SAMPLE_RATE as f32).sin() * 0.3 * i16::MAX as f32) as i16;
                let b = s.to_le_bytes();
                [b[0], b[1], b[0], b[1]]
            })
            .collect();
        encoder.push_audio(pcm);
        thread::sleep(Duration::from_millis(650));
        let pending = encoder.finish().expect("pending file");
        let saved = pending.finish().unwrap();
        let bytes = std::fs::read(&saved).unwrap();
        let _ = std::fs::remove_file(&saved);
        assert!(bytes.windows(4).any(|w| w == b"avc1"), "missing avc1 video track");
        assert!(bytes.windows(4).any(|w| w == b"mp4a"), "missing mp4a audio track");
        assert!(!bytes.windows(4).any(|w| w == b"moof"), "file should be defragmented");
    }

    #[test]
    fn pause_and_resume_omits_paused_duration_in_mp4() {
        let clock = Arc::new(Clock::new());
        let started = Arc::new(AtomicBool::new(false));
        let outputs: Arc<Mutex<Outputs>> = Arc::default();
        let path = std::env::temp_dir().join(format!("obs-lite-mac-pause-{}.mp4", std::process::id()));
        outputs.lock().unwrap().start_file(path.clone());
        let settings = EncoderSettings {
            origin: (0, 0),
            input: (320, 240),
            output: (320, 240),
            fps: 30,
            bitrate: 1_500_000,
            audio: false,
            overlay: None,
        };
        let encoder = Encoder::new(settings, clock, started, outputs.clone()).unwrap();
        let bgra = [80u8, 160, 240, 255].repeat(320 * 240);
        encoder.push_frame(&FrameRef { data: &bgra, size: (320, 240), stride: 320 * 4 });
        thread::sleep(Duration::from_millis(350));
        outputs.lock().unwrap().set_file_paused(true);
        let during_pause = outputs.lock().unwrap().recorded();
        thread::sleep(Duration::from_millis(450));
        assert_eq!(outputs.lock().unwrap().recorded(), during_pause, "timer must stop while paused");
        outputs.lock().unwrap().set_file_paused(false);
        thread::sleep(Duration::from_millis(500));
        let recorded = outputs.lock().unwrap().recorded();
        let (enc, lag) = encoder.stats();
        let err = outputs.lock().unwrap().encoder_error().map(str::to_owned);
        let failed = outputs.lock().unwrap().failed();
        assert!(
            recorded > during_pause,
            "recording must continue after resume: during_pause={during_pause:?} recorded={recorded:?} enc={enc} lag={lag} failed={failed} err={err:?}"
        );
        assert!(recorded < Duration::from_millis(950), "paused time must be excluded: {recorded:?}");
        let pending = encoder.finish().expect("pending file");
        let saved = pending.finish().unwrap();
        let meta = std::fs::metadata(&saved).unwrap();
        let _ = std::fs::remove_file(&saved);
        assert!(meta.len() > 512);
    }

    #[test]
    fn replay_buffer_saves_valid_mp4_from_ring() {
        let clock = Arc::new(Clock::new());
        let started = Arc::new(AtomicBool::new(false));
        let outputs: Arc<Mutex<Outputs>> = Arc::default();
        outputs.lock().unwrap().set_replay(Some(3));
        let settings = EncoderSettings {
            origin: (0, 0),
            input: (320, 240),
            output: (320, 240),
            fps: 30,
            bitrate: 1_500_000,
            audio: false,
            overlay: None,
        };
        let encoder = Encoder::new(settings, clock, started, outputs.clone()).unwrap();
        let bgra = [30u8, 200, 90, 255].repeat(320 * 240);
        encoder.push_frame(&FrameRef { data: &bgra, size: (320, 240), stride: 320 * 4 });
        thread::sleep(Duration::from_millis(650));
        let replay = outputs.lock().unwrap().replay().expect("replay buffer populated");
        let path = std::env::temp_dir().join(format!("obs-lite-mac-replay-{}.mp4", std::process::id()));
        let saved = replay.save(path).unwrap();
        drop(encoder);
        let bytes = std::fs::read(&saved).unwrap();
        let _ = std::fs::remove_file(&saved);
        assert!(bytes.windows(4).any(|w| w == b"avc1"));
        assert!(!bytes.windows(4).any(|w| w == b"moof"));
    }

    #[test]
    fn truncated_fmp4_is_repaired_by_shared_mp4_repair() {
        let path = std::env::temp_dir().join(format!("obs-lite-mac-crash-{}.mp4", std::process::id()));
        let video_fmt = StreamFormat::Video {
            width: 320,
            height: 240,
            sps: vec![0x67, 0x64, 0x00, 0x1e],
            pps: vec![0x68, 0xee, 0x3c, 0x80],
        };
        let muxer = Mp4::create(&path, &video_fmt, None, 0).unwrap();
        let step = TICKS_PER_SECOND / 30;
        // Write >1 s so at least two 500 ms fragments flush to disk, then drop WITHOUT calling finish()
        // (simulating a sudden crash / kill -9).
        for i in 0..40i64 {
            let mut v = vec![0u8; 48];
            let nal_len = (v.len() - 4) as u32;
            v[..4].copy_from_slice(&nal_len.to_be_bytes());
            v[4] = if i % 30 == 0 { 0x65 } else { 0x41 };
            muxer
                .write(true, &Packet { data: v.into(), time: i * step, duration: step, key: i % 30 == 0 })
                .unwrap();
        }
        drop(muxer);
        // File on disk is still fragmented; `crate::mp4::repair` must recover it cleanly!
        let repaired = crate::mp4::repair(&path).unwrap();
        assert!(repaired, "crashed fMP4 must be detected and repaired");
        let bytes = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert!(bytes.windows(4).any(|w| w == b"moov"));
        assert!(!bytes.windows(4).any(|w| w == b"moof"));
    }
}
