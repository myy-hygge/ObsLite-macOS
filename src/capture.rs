//! Capture sources, recording settings and picture helpers shared by every platform. The
//! capture session itself is platform code (`platform::capture`).

use crate::camera::Place;
use crate::config::{Quality, Region, Resolution};
use crate::i18n::tr;

pub use crate::platform::capture::{Session, list_audio_apps, list_sources};
#[cfg(any(windows, target_os = "macos"))]
pub use crate::platform::capture::window_open;
#[cfg(target_os = "linux")]
pub use crate::platform::capture::forget_choice;

/// Asks for one repaint, for a new picture to show. egui answers an immediate request with two
/// repaints (to let layout settle), which a picture does not need; pictures arrive several times
/// a second, so the second one would be most of the idle drawing.
pub fn repaint_for_picture(ctx: &eframe::egui::Context) {
    ctx.request_repaint_after(std::time::Duration::from_millis(1));
}

/// The part of a `size` source that is recorded or captured: all of it without a region. A region
/// that no longer fits the source (a window made smaller) is an error: recording the whole
/// source instead would show what the region was drawn to leave out.
pub fn recorded_area(region: Option<Region>, size: (u32, u32)) -> Result<Option<Region>, String> {
    match region {
        None => Ok(None),
        Some(region) => region
            .fit(size)
            .map(Some)
            .ok_or_else(|| tr!("la región ya no cabe en la fuente; selecciónala de nuevo", "the region no longer fits the source; select it again").to_owned()),
    }
}

/// Preview width until the UI reports how wide the preview is drawn.
pub(crate) const PREVIEW_DEFAULT_WIDTH: usize = 640;

// Windows lists displays and windows itself; on Linux the portal picks them.
#[cfg_attr(target_os = "linux", allow(dead_code))]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SourceId {
    Monitor(isize),
    Window(isize),
    /// Chosen by the user in the ScreenCast portal's dialog.
    #[cfg(target_os = "linux")]
    Portal,
}

#[derive(Clone, Debug)]
pub struct Source {
    pub id: SourceId,
    pub label: String,
}

/// An application whose audio can be captured on its own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioApp {
    pub pid: u32,
    /// Executable name, e.g. "Spotify.exe": what the settings remember.
    pub exe: String,
    pub title: String,
}

#[derive(Clone)]
pub struct RecordConfig {
    pub quality: Quality,
    pub resolution: Resolution,
    pub audio: bool,
    pub region: Option<Region>,
    pub overlay: Option<Place>,
}

pub struct PreviewFrame {
    pub size: [usize; 2],
    pub rgba: Vec<u8>,
    pub seq: u64,
}

pub struct SessionOptions {
    pub source: SourceId,
    pub fps: u32,
    pub cursor: bool,
    /// Preview updates per second; 0 disables the preview.
    pub preview_fps: u32,
    pub record: Option<RecordConfig>,
}

/// Area-average downscale of BGRA rows (`pitch` bytes apart) to `size` opaque RGBA. Every
/// source pixel counts, so text stays legible; picking one pixel per block did not. This runs
/// for every preview picture, so the rows of each output row are first added up as plain
/// numbers (which the compiler vectorizes), and only then grouped into output columns.
pub(crate) fn downscale(bgra: &[u8], (w, h): (usize, usize), pitch: usize, size: (usize, usize)) -> Vec<u8> {
    let (pw, ph) = size;
    // Source column x belongs to output column x * pw / w; `starts[c]..starts[c + 1]` are
    // the source columns of output column c (empty when the preview is wider than the source).
    let starts: Vec<usize> = (0..=pw).map(|c| (c * w).div_ceil(pw)).collect();
    let mut rows = vec![0u32; w * 4];
    let mut rgba = Vec::with_capacity(pw * ph * 4);
    for y in 0..ph {
        let (top, bottom) = (y * h / ph, ((y + 1) * h / ph).max(y * h / ph + 1));
        rows.fill(0);
        for sy in top..bottom {
            for (sum, &v) in rows.iter_mut().zip(&bgra[sy * pitch..sy * pitch + w * 4]) {
                *sum += v as u32;
            }
        }
        for span in starts.windows(2) {
            let mut bgr = [0u32; 3];
            for px in rows[span[0] * 4..span[1] * 4].as_chunks::<4>().0 {
                bgr = [bgr[0] + px[0], bgr[1] + px[1], bgr[2] + px[2]];
            }
            let n = (((bottom - top) * (span[1] - span[0])) as u32).max(1);
            rgba.extend_from_slice(&[(bgr[2] / n) as u8, (bgr[1] / n) as u8, (bgr[0] / n) as u8, 255]);
        }
    }
    rgba
}

/// Converts BGRA rows (`pitch` bytes apart) into tightly packed opaque RGBA.
pub(crate) fn bgra_to_rgba(bgra: &[u8], width: usize, height: usize, pitch: usize) -> Vec<u8> {
    let mut rgba = Vec::with_capacity(width * height * 4);
    for row in bgra.chunks(pitch).take(height) {
        for px in row[..width * 4].as_chunks::<4>().0 {
            rgba.extend_from_slice(&[px[2], px[1], px[0], 255]);
        }
    }
    rgba
}

/// Cuts `region` out of a packed RGBA image that is `width` pixels wide.
pub fn crop_rgba(rgba: &[u8], width: u32, region: Region) -> Vec<u8> {
    let (x, w) = (region.x as usize * 4, region.width as usize * 4);
    let rows = rgba.chunks(width as usize * 4).skip(region.y as usize).take(region.height as usize);
    rows.flat_map(|row| &row[x..x + w]).copied().collect()
}

/// How a captured frame goes onto a recording `input` pixels in size.
#[cfg(any(windows, test))]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Placement {
    /// The frame is the recording's size.
    Copy,
    /// Copy what fits from this corner of the frame, black where it does not cover.
    Crop((u32, u32)),
    /// A window resized while recording: scale it to fit.
    Scale,
}

/// Where a `frame`-sized picture goes: `region` is the top-left corner of the recorded region,
/// if there is one. A recording is even-sized, so an odd frame loses its last column or row.
#[cfg(any(windows, test))]
pub(crate) fn placement(frame: (u32, u32), input: (u32, u32), region: Option<(u32, u32)>) -> Placement {
    match region {
        Some((0, 0)) | None if frame == input => Placement::Copy,
        Some(origin) => Placement::Crop(origin),
        None if (frame.0 & !1, frame.1 & !1) == input => Placement::Crop((0, 0)),
        None => Placement::Scale,
    }
}

/// Writes an RGBA image as PNG.
pub fn write_png(path: &std::path::Path, width: u32, height: u32, rgba: &[u8]) -> Result<(), String> {
    let file = std::fs::File::create(path).map_err(|e| e.to_string())?;
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
    writer.write_image_data(rgba).map_err(|e| e.to_string())?;
    writer.finish().map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_region_that_no_longer_fits_is_refused_not_dropped() {
        let region = Region { x: 800, y: 100, width: 400, height: 300 };
        assert_eq!(recorded_area(None, (1920, 1080)), Ok(None));
        assert_eq!(recorded_area(Some(region), (1920, 1080)), Ok(Some(region)));
        // The window was made narrower than where the region starts: the whole window was
        // recorded, what the region was drawn to leave out included.
        assert!(recorded_area(Some(region), (640, 1080)).is_err());
    }

    #[test]
    fn an_odd_sized_frame_is_cropped_not_scaled() {
        assert_eq!(placement((1001, 701), (1000, 700), None), Placement::Crop((0, 0)));
        assert_eq!(placement((1000, 700), (1000, 700), None), Placement::Copy);
        assert_eq!(placement((1000, 700), (1000, 700), Some((0, 0))), Placement::Copy);
        assert_eq!(placement((1920, 1080), (1000, 700), Some((8, 4))), Placement::Crop((8, 4)));
        // A window resized while recording.
        assert_eq!(placement((1200, 800), (1000, 700), None), Placement::Scale);
        assert_eq!(placement((999, 700), (1000, 700), None), Placement::Scale);
    }

    #[test]
    fn bgra_rows_with_padding_become_packed_rgba() {
        // 2×2 image, rows padded to 12 bytes.
        let bgra = [1, 2, 3, 4, 5, 6, 7, 8, 0, 0, 0, 0, 9, 10, 11, 12, 13, 14, 15, 16, 0, 0, 0, 0];
        assert_eq!(
            bgra_to_rgba(&bgra, 2, 2, 12),
            [3, 2, 1, 255, 7, 6, 5, 255, 11, 10, 9, 255, 15, 14, 13, 255]
        );
    }

    #[test]
    fn preview_downscale_averages_every_pixel() {
        // 4×2 BGRA, rows padded to 20 bytes: left half black/white columns, right half grey.
        let mut bgra = Vec::new();
        for _ in 0..2 {
            bgra.extend_from_slice(&[0, 0, 0, 255, 255, 255, 255, 255, 100, 100, 100, 255, 100, 100, 100, 255, 9, 9, 9, 9]);
        }
        // Half size: each output pixel is the mean of a 2×2 block.
        assert_eq!(downscale(&bgra, (4, 2), 20, (2, 1)), [127, 127, 127, 255, 100, 100, 100, 255]);
        // Same size: a plain BGRA to RGBA copy.
        let same = downscale(&bgra, (4, 2), 20, (4, 2));
        assert_eq!(same, bgra_to_rgba(&bgra, 4, 2, 20));
    }

    /// The straightforward version `downscale` must match: each source pixel added to its
    /// output column one by one.
    fn reference_downscale(bgra: &[u8], (w, h): (usize, usize), pitch: usize, size: (usize, usize)) -> Vec<u8> {
        let (pw, ph) = size;
        let column: Vec<usize> = (0..w).map(|x| x * pw / w).collect();
        let mut sums = vec![0u32; pw * 3];
        let mut counts = vec![0u32; pw];
        let mut rgba = Vec::with_capacity(pw * ph * 4);
        for y in 0..ph {
            let (top, bottom) = (y * h / ph, ((y + 1) * h / ph).max(y * h / ph + 1));
            sums.fill(0);
            counts.fill(0);
            for sy in top..bottom {
                let row = &bgra[sy * pitch..sy * pitch + w * 4];
                for (&c, &[b, g, r, _]) in column.iter().zip(row.as_chunks::<4>().0) {
                    sums[c * 3] += r as u32;
                    sums[c * 3 + 1] += g as u32;
                    sums[c * 3 + 2] += b as u32;
                    counts[c] += 1;
                }
            }
            for (rgb, &n) in sums.as_chunks::<3>().0.iter().zip(&counts) {
                let n = n.max(1);
                rgba.extend_from_slice(&[(rgb[0] / n) as u8, (rgb[1] / n) as u8, (rgb[2] / n) as u8, 255]);
            }
        }
        rgba
    }

    #[test]
    fn preview_downscale_matches_the_straightforward_average() {
        // Odd sizes and ratios, padded rows, varied pixel values.
        let (w, h, pitch) = (37, 23, 37 * 4 + 12);
        let bgra: Vec<u8> = (0..pitch * h).map(|i| (i * 7 % 251) as u8).collect();
        for size in [(37, 23), (36, 22), (20, 11), (13, 8), (5, 3), (1, 1)] {
            assert_eq!(downscale(&bgra, (w, h), pitch, size), reference_downscale(&bgra, (w, h), pitch, size), "{size:?}");
        }
    }

    #[test]
    #[ignore = "timing, run by hand: cargo test --release preview_downscale_speed -- --ignored --nocapture"]
    fn preview_downscale_speed() {
        let (w, h) = (1920, 1080);
        let bgra: Vec<u8> = (0..w * h * 4).map(|i| (i * 7 % 251) as u8).collect();
        for (name, f) in [("new", downscale as fn(&[u8], (usize, usize), usize, (usize, usize)) -> Vec<u8>), ("reference", reference_downscale)] {
            let start = std::time::Instant::now();
            for _ in 0..50 {
                std::hint::black_box(f(&bgra, (w, h), w * 4, (868, 488)));
            }
            println!("{name}: {:.2} ms", start.elapsed().as_secs_f64() * 1e3 / 50.0);
        }
    }

    #[test]
    fn crop_keeps_only_the_region() {
        // 3×2 image whose pixels are numbered 0..6 in the red channel.
        let rgba: Vec<u8> = (0..6).flat_map(|i| [i, 0, 0, 255]).collect();
        let region = Region { x: 1, y: 0, width: 2, height: 2 };
        assert_eq!(crop_rgba(&rgba, 3, region), [1, 0, 0, 255, 2, 0, 0, 255, 4, 0, 0, 255, 5, 0, 0, 255]);
    }

    #[test]
    fn png_round_trips() {
        let path = std::env::temp_dir().join(format!("obs-lite-test-{}.png", std::process::id()));
        let rgba = [255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255];
        write_png(&path, 2, 2, &rgba).unwrap();
        let decoder = png::Decoder::new(std::io::BufReader::new(std::fs::File::open(&path).unwrap()));
        let mut reader = decoder.read_info().unwrap();
        let mut out = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut out).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!((info.width, info.height), (2, 2));
        assert_eq!(out, rgba);
    }
}
