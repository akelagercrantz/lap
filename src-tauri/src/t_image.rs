/**
 * Image processing utilities.
 * project: Lap
 * author:  julyx10
 * date:    2024-08-08
 */
use arboard::Clipboard;
use exif::{In, Reader, Tag};
use fast_image_resize as fir;
use image::{DynamicImage, GenericImageView, ImageFormat, ImageReader, RgbImage};
use little_exif::exif_tag::ExifTag;
use little_exif::filetype::FileExtension;
use little_exif::ifd::ExifTagGroup;
use little_exif::metadata::Metadata as LittleExifMetadata;
use once_cell::sync::Lazy;

use rusqlite::Result;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::fs::File;
use std::io::{BufReader, Cursor, Read};
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::process::Command;
#[cfg(feature = "perfetto")]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Instant, UNIX_EPOCH};
use uuid::Uuid;
use walkdir::WalkDir;

use crate::{t_jxl, t_libraw, t_utils};

#[derive(Default)]
pub struct CaptureSettings {
    pub exposure_time: Option<String>,
    pub f_number: Option<String>,
    pub focal_length: Option<String>,
    pub iso_speed: Option<String>,
}

/// Reads the core capture settings with the same EXIF reader used when image
/// edits preserve metadata. This covers JPEGs that little_exif accepts but
/// kamadak-exif cannot decode.
pub fn read_capture_settings_with_little_exif(file_path: &str) -> CaptureSettings {
    if !is_jpeg_path(file_path) {
        return CaptureSettings::default();
    }

    panic::catch_unwind(AssertUnwindSafe(|| {
        let metadata = match LittleExifMetadata::new_from_path(Path::new(file_path)) {
            Ok(metadata) => metadata,
            Err(_) => return CaptureSettings::default(),
        };

        CaptureSettings {
            exposure_time: metadata
                .get_tag_by_hex(0x829a, Some(ExifTagGroup::EXIF))
                .next()
                .and_then(little_exif_rational_value)
                .and_then(format_little_exif_shutter_speed),
            f_number: metadata
                .get_tag_by_hex(0x829d, Some(ExifTagGroup::EXIF))
                .next()
                .and_then(little_exif_rational_value)
                .map(|value| format!("f/{value}")),
            focal_length: metadata
                .get_tag_by_hex(0x920a, Some(ExifTagGroup::EXIF))
                .next()
                .and_then(little_exif_rational_value)
                .map(|value| format!("{value} mm")),
            iso_speed: metadata
                .get_tag_by_hex(0x8827, Some(ExifTagGroup::EXIF))
                .next()
                .and_then(little_exif_iso_value)
                .filter(|value| value != "0")
                .or_else(|| {
                    metadata
                        .get_tag_by_hex(0x8833, Some(ExifTagGroup::EXIF))
                        .next()
                        .and_then(little_exif_iso_value)
                        .filter(|value| value != "0")
                }),
        }
    }))
    .unwrap_or_default()
}

fn little_exif_rational_value(tag: &ExifTag) -> Option<f64> {
    let values = match tag {
        ExifTag::ExposureTime(values) | ExifTag::FNumber(values) | ExifTag::FocalLength(values) => {
            values
        }
        _ => return None,
    };
    let value = values.first()?;
    (value.denominator != 0).then(|| value.nominator as f64 / value.denominator as f64)
}

fn little_exif_iso_value(tag: &ExifTag) -> Option<String> {
    match tag {
        ExifTag::ISO(values) => values.first().map(ToString::to_string),
        ExifTag::ISOSpeed(values) => values.first().map(ToString::to_string),
        _ => None,
    }
}

fn format_little_exif_shutter_speed(value: f64) -> Option<String> {
    if !value.is_finite() || value <= 0.0 {
        return None;
    }
    if value >= 1.0 {
        Some(format!("{value} s"))
    } else {
        Some(format!("1/{} s", 1.0 / value))
    }
}

/// Quick probing of image dimensions without loading the entire file
pub fn get_image_dimensions(file_path: &str) -> Result<(u32, u32), String> {
    if t_jxl::is_jxl_path(file_path) {
        return t_jxl::get_jxl_dimensions(file_path);
    }

    if is_ffmpeg_backed_image_path(file_path) {
        let metadata = crate::t_video::get_video_metadata(file_path)?;
        return Ok((metadata.width, metadata.height));
    }

    if is_heic_path(file_path) {
        if let Ok(dimensions) = crate::t_heif::get_heif_dimensions(file_path) {
            return Ok(dimensions);
        }
    }

    // Catch potential panics in the third-party imagesize crate
    let result = panic::catch_unwind(|| imagesize::size(file_path));

    match result {
        Ok(Ok(dimensions)) => {
            let width = dimensions.width as u32;
            let height = dimensions.height as u32;

            if crate::t_libraw::is_tiff_path(file_path) {
                if let Ok((raw_width, raw_height)) = crate::t_libraw::get_raw_dimensions(file_path)
                {
                    if raw_width > width || raw_height > height {
                        return Ok((raw_width, raw_height));
                    }
                }
            }

            Ok((width, height))
        }
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => {
            eprintln!("Panic caught while getting dimensions for: {}", file_path);
            Err(
                "Failed to parse image dimensions due to panic (corrupt or invalid file)"
                    .to_string(),
            )
        }
    }
}

fn get_raw_dimensions_from_exif(file_path: &str) -> Result<Option<(u32, u32)>, String> {
    let exif = match read_exif_permissive(file_path) {
        Some(exif) => exif,
        None => return Ok(None),
    };

    let dimension_tag_pairs = [
        (Tag::PixelXDimension, Tag::PixelYDimension),
        (Tag::ImageWidth, Tag::ImageLength),
    ];

    for (width_tag, height_tag) in dimension_tag_pairs {
        let width = exif
            .get_field(width_tag, In::PRIMARY)
            .and_then(|field| field.value.get_uint(0));
        let height = exif
            .get_field(height_tag, In::PRIMARY)
            .and_then(|field| field.value.get_uint(0));

        if let (Some(width), Some(height)) = (width, height) {
            if width > 0 && height > 0 {
                return Ok(Some((width, height)));
            }
        }
    }

    Ok(None)
}

pub fn read_exif_from_bytes_permissive(data: &[u8]) -> Option<exif::Exif> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut cursor = Cursor::new(data);
        if let Some(exif) = read_exif_container_with_recovery(&mut cursor) {
            return Some(exif);
        }
        if let Some(pos) = data.windows(6).position(|w| w == b"Exif\0\0") {
            let exif_start = pos + 6;
            if exif_start < data.len() {
                if let Some(exif) = read_exif_raw_with_recovery(data[exif_start..].to_vec()) {
                    return Some(exif);
                }
            }
        }
        for sig in [b"II\x2a\x00", b"MM\x00\x2a"] {
            if let Some(pos) = data.windows(4).position(|w| w == sig) {
                if let Some(exif) = read_exif_raw_with_recovery(data[pos..].to_vec()) {
                    return Some(exif);
                }
            }
        }
        None
    }))
    .unwrap_or_else(|_| None)
}

fn read_exif_container_with_recovery(cursor: &mut Cursor<&[u8]>) -> Option<exif::Exif> {
    let mut reader = Reader::new();
    reader.continue_on_error(true);
    read_exif_result_with_recovery(reader.read_from_container(cursor))
}

fn read_exif_raw_with_recovery(data: Vec<u8>) -> Option<exif::Exif> {
    let mut reader = Reader::new();
    reader.continue_on_error(true);
    read_exif_result_with_recovery(reader.read_raw(data))
}

fn read_exif_result_with_recovery(result: Result<exif::Exif, exif::Error>) -> Option<exif::Exif> {
    result
        .or_else(|error| error.distill_partial_result(|_| {}))
        .ok()
}

/// A very aggressive binary scanner that looks for the EXIF Orientation tag (0x0112)
/// directly in the byte stream. This is used as a final fallback for non-standard devices.
pub fn scan_orientation_binary(data: &[u8]) -> Option<i32> {
    // Orientation tag is 0x0112. In TIFF, it's a Short (3) with Count 1.
    // Little Endian: 12 01 03 00 01 00 00 00 [Value] 00 00 00
    // Big Endian:    01 12 00 03 00 00 00 01 00 [Value] 00 00

    // Little Endian search
    if let Some(pos) = data
        .windows(12)
        .position(|w| w[0..8] == [0x12, 0x01, 0x03, 0x00, 0x01, 0x00, 0x00, 0x00])
    {
        let val = data[pos + 8] as i32;
        if (1..=8).contains(&val) {
            return Some(val);
        }
    }

    // Big Endian search
    if let Some(pos) = data
        .windows(12)
        .position(|w| w[0..8] == [0x01, 0x12, 0x00, 0x03, 0x00, 0x00, 0x00, 0x01])
    {
        let val = data[pos + 9] as i32;
        if (1..=8).contains(&val) {
            return Some(val);
        }
    }

    None
}

pub fn read_exif_permissive(file_path: &str) -> Option<exif::Exif> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        use std::io::{Read, Seek};
        let mut file = File::open(file_path).ok()?;
        let mut header = [0u8; 2];
        file.read_exact(&mut header).ok()?;

        if header != [0xFF, 0xD8] {
            return None;
        }

        loop {
            let mut marker = [0u8; 2];
            if file.read_exact(&mut marker).is_err() {
                break;
            }
            if marker[0] != 0xFF {
                break;
            }
            if marker[1] == 0xD9 || marker[1] == 0xDA {
                break;
            }

            let mut len_bytes = [0u8; 2];
            if file.read_exact(&mut len_bytes).is_err() {
                break;
            }
            let len = u16::from_be_bytes(len_bytes) as usize;
            if len < 2 {
                break;
            }
            let segment_len = len - 2;

            if marker[1] == 0xE1 {
                // APP1
                let mut segment_data = vec![0u8; segment_len];
                if file.read_exact(&mut segment_data).is_err() {
                    break;
                }
                if segment_data.starts_with(b"Exif\0\0") {
                    if let Some(exif) = read_exif_raw_with_recovery(segment_data[6..].to_vec()) {
                        return Some(exif);
                    }
                }
            } else {
                if file
                    .seek(std::io::SeekFrom::Current(segment_len as i64))
                    .is_err()
                {
                    break;
                }
            }
        }
        None
    }))
    .unwrap_or_else(|_| None)
    .or_else(|| {
        let mut file = File::open(file_path).ok()?;
        let mut buffer = vec![0u8; 128 * 1024];
        let n = file.read(&mut buffer).unwrap_or(0);
        read_exif_from_bytes_permissive(&buffer[..n])
    })
}

pub fn get_image_orientation(file_path: &str) -> i32 {
    let data = match File::open(file_path) {
        Ok(mut f) => {
            let mut buf = vec![0u8; 128 * 1024];
            let n = f.read(&mut buf).unwrap_or(0);
            buf.truncate(n);
            buf
        }
        Err(_) => return 1,
    };

    // 1. Try modern logic
    if let Some(exif) = read_exif_from_bytes_permissive(&data) {
        let orient = exif
            .get_field(Tag::Orientation, In::PRIMARY)
            .or_else(|| exif.fields().find(|f| f.tag == Tag::Orientation))
            .and_then(|field| field.value.get_uint(0))
            .map(|value| value as i32);

        if let Some(o) = orient {
            return o;
        }
    }

    // 2. Industry Fallback: Binary Scan
    // This handles K800i and other phones with broken IFD chains
    scan_orientation_binary(&data).unwrap_or(1)
}

fn apply_orientation(img: DynamicImage, orientation: i32) -> DynamicImage {
    match orientation {
        2 => img.fliph(),
        3 => img.rotate180(),
        4 => img.flipv(),
        5 => img.rotate90().fliph(),
        6 => img.rotate90(),
        7 => img.rotate270().fliph(),
        8 => img.rotate270(),
        _ => img,
    }
}

fn compute_thumbnail_dimensions(width: u32, height: u32, thumbnail_size: u32) -> (u32, u32) {
    if width == 0 || height == 0 || thumbnail_size == 0 {
        return (1, 1);
    }

    if width <= thumbnail_size && height <= thumbnail_size {
        return (width.max(1), height.max(1));
    }

    let max_edge = width.max(height) as f32;
    let scale = thumbnail_size as f32 / max_edge;
    let dst_w = ((width as f32) * scale).round().max(1.0) as u32;
    let dst_h = ((height as f32) * scale).round().max(1.0) as u32;
    (dst_w, dst_h)
}

fn encode_jpeg_rgb8(rgb: &image::RgbImage) -> Result<Vec<u8>, String> {
    crate::t_jpeg::encode_rgb8(rgb, 85)
        .map_err(|e| format!("Failed to encode JPEG thumbnail: {}", e))
}

fn resize_rgb_image_to_jpeg(rgb: image::RgbImage, thumbnail_size: u32) -> Result<Vec<u8>, String> {
    let (src_w, src_h) = rgb.dimensions();
    let (dst_w, dst_h) = compute_thumbnail_dimensions(src_w, src_h, thumbnail_size);

    if src_w == dst_w && src_h == dst_h {
        return encode_jpeg_rgb8(&rgb);
    }

    let src_image =
        fir::images::Image::from_vec_u8(src_w, src_h, rgb.into_raw(), fir::PixelType::U8x3)
            .map_err(|e| format!("Failed to prepare RGB source image for resize: {}", e))?;
    let mut dst_image = fir::images::Image::new(dst_w, dst_h, fir::PixelType::U8x3);
    let mut resizer = fir::Resizer::new();
    let options = fir::ResizeOptions::new()
        .resize_alg(fir::ResizeAlg::Convolution(fir::FilterType::Bilinear));

    resizer
        .resize(&src_image, &mut dst_image, &options)
        .map_err(|e| format!("Failed to resize RGB thumbnail: {}", e))?;

    let resized = image::RgbImage::from_raw(dst_w, dst_h, dst_image.into_vec())
        .ok_or_else(|| "Failed to build resized RGB image".to_string())?;
    encode_jpeg_rgb8(&resized)
}

fn resize_rgba_image_to_png(
    rgba: image::RgbaImage,
    thumbnail_size: u32,
) -> Result<Vec<u8>, String> {
    let (src_w, src_h) = rgba.dimensions();
    let (dst_w, dst_h) = compute_thumbnail_dimensions(src_w, src_h, thumbnail_size);

    let resized = if src_w == dst_w && src_h == dst_h {
        rgba
    } else {
        let src_image =
            fir::images::Image::from_vec_u8(src_w, src_h, rgba.into_raw(), fir::PixelType::U8x4)
                .map_err(|e| format!("Failed to prepare PNG source image for resize: {}", e))?;
        let mut dst_image = fir::images::Image::new(dst_w, dst_h, fir::PixelType::U8x4);
        let mut resizer = fir::Resizer::new();
        let options = fir::ResizeOptions::new()
            .resize_alg(fir::ResizeAlg::Convolution(fir::FilterType::Bilinear));

        resizer
            .resize(&src_image, &mut dst_image, &options)
            .map_err(|e| format!("Failed to resize PNG thumbnail: {}", e))?;

        image::RgbaImage::from_raw(dst_w, dst_h, dst_image.into_vec())
            .ok_or_else(|| "Failed to build resized PNG thumbnail".to_string())?
    };

    let mut output = Cursor::new(Vec::new());
    DynamicImage::ImageRgba8(resized)
        .write_to(&mut output, ImageFormat::Png)
        .map_err(|e| format!("Failed to encode PNG thumbnail: {}", e))?;
    Ok(output.into_inner())
}

pub(crate) fn should_use_png_thumbnail(file_path: &str) -> bool {
    Path::new(file_path)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| matches!(ext.to_ascii_lowercase().as_str(), "png" | "gif"))
}

pub fn is_jpeg_path(file_path: &str) -> bool {
    Path::new(file_path)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "jpg" | "jpeg" | "jpe" | "jfif"
            )
        })
        .unwrap_or(false)
}

fn decode_scaled_jpeg_image(
    file_path: &str,
    _orientation: i32,
    thumbnail_size: u32,
) -> Result<Option<DynamicImage>, String> {
    if !is_jpeg_path(file_path) || thumbnail_size == 0 {
        return Ok(None);
    }

    // Logic: We pass the thumbnail size to libjpeg-turbo, which picks the best 1/8, 1/4, 1/2 scale.
    match crate::t_jpeg::decode_rgb8_scaled(file_path, thumbnail_size, thumbnail_size) {
        Ok((pixels, w, h)) => {
            let img = RgbImage::from_raw(w, h, pixels)
                .ok_or_else(|| "Failed to build RGB image from turbo pixels".to_string())?;
            Ok(Some(DynamicImage::ImageRgb8(img)))
        }
        Err(e) => {
            eprintln!(
                "libjpeg-turbo scaled decode failed for {}: {}",
                file_path, e
            );
            Ok(None) // Fallback to standard decode
        }
    }
}

pub(crate) fn resize_dynamic_image_to_jpeg(
    img: DynamicImage,
    orientation: i32,
    thumbnail_size: u32,
) -> Result<Vec<u8>, String> {
    let adjusted = apply_orientation(img, orientation);

    if !adjusted.color().has_alpha() {
        return resize_rgb_image_to_jpeg(adjusted.to_rgb8(), thumbnail_size);
    }

    let rgba = adjusted.to_rgba8();
    let (src_w, src_h) = rgba.dimensions();
    let (dst_w, dst_h) = compute_thumbnail_dimensions(src_w, src_h, thumbnail_size);

    if src_w == dst_w && src_h == dst_h {
        return encode_jpeg_rgb8(&DynamicImage::ImageRgba8(rgba).to_rgb8());
    }

    let src_image =
        fir::images::Image::from_vec_u8(src_w, src_h, rgba.into_raw(), fir::PixelType::U8x4)
            .map_err(|e| format!("Failed to prepare source image for resize: {}", e))?;
    let mut dst_image = fir::images::Image::new(dst_w, dst_h, fir::PixelType::U8x4);
    let mut resizer = fir::Resizer::new();
    let options = fir::ResizeOptions::new()
        .resize_alg(fir::ResizeAlg::Convolution(fir::FilterType::Bilinear));

    resizer
        .resize(&src_image, &mut dst_image, &options)
        .map_err(|e| format!("Failed to resize thumbnail: {}", e))?;

    let resized = image::RgbaImage::from_raw(dst_w, dst_h, dst_image.into_vec())
        .ok_or_else(|| "Failed to build resized RGBA image".to_string())?;
    encode_jpeg_rgb8(&DynamicImage::ImageRgba8(resized).to_rgb8())
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchThumbnailStats {
    pub processed: usize,
    pub succeeded: usize,
    pub failed: usize,
}

pub fn generate_directory_thumbnails(
    dir_path: &str,
    output_dir: &str,
    thumbnail_size: u32,
) -> Result<BatchThumbnailStats, String> {
    let dir_root = Path::new(dir_path);
    let files: Vec<PathBuf> = WalkDir::new(dir_path)
        .into_iter()
        .filter_entry(|e| !crate::t_utils::is_hidden(e))
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().is_file())
        .map(|entry| entry.into_path())
        .collect();

    fs::create_dir_all(output_dir)
        .map_err(|e| format!("Failed to create thumbnail output directory: {}", e))?;

    let processed = files.len();
    let results: Vec<bool> = files
        .iter()
        .map(|path| {
            let path_str = path.to_string_lossy().to_string();
            let Some(file_type) = t_utils::get_file_type(&path_str) else {
                return false;
            };
            if file_type != 1 && file_type != 3 {
                return false;
            }

            let orientation = get_image_orientation(&path_str);
            let thumb = if file_type == 3 {
                get_raw_thumbnail(&path_str, orientation, thumbnail_size)
            } else {
                get_image_thumbnail(&path_str, orientation, thumbnail_size)
            };

            let Ok(Some(data)) = thumb else {
                return false;
            };

            let relative_path = path.strip_prefix(dir_root).ok().unwrap_or(path.as_path());
            let output_path = Path::new(output_dir)
                .join(relative_path)
                .with_extension("jpg");
            if let Some(parent) = output_path.parent() {
                if fs::create_dir_all(parent).is_err() {
                    return false;
                }
            }
            fs::write(output_path, data).is_ok()
        })
        .collect();

    let succeeded = results.iter().filter(|ok| **ok).count();
    Ok(BatchThumbnailStats {
        processed,
        succeeded,
        failed: processed.saturating_sub(succeeded),
    })
}

/// Get a thumbnail from an image file path
pub fn get_image_thumbnail(
    file_path: &str,
    orientation: i32,
    thumbnail_size: u32,
) -> Result<Option<Vec<u8>>, String> {
    if t_jxl::is_jxl_path(file_path) {
        return t_jxl::get_jxl_thumbnail(file_path, thumbnail_size);
    }

    if is_ffmpeg_backed_image_path(file_path) {
        return crate::t_video::get_video_thumbnail_sync(file_path, thumbnail_size, None, None);
    }

    if crate::t_libraw::is_tiff_path(file_path) {
        if let Ok(Some(data)) = crate::t_libraw::get_raw_thumbnail(file_path, thumbnail_size) {
            return Ok(Some(data));
        }
    }

    let result = panic::catch_unwind(|| {
        let img =
            if let Some(img) = decode_scaled_jpeg_image(file_path, orientation, thumbnail_size)? {
                img
            } else {
                let img_reader = ImageReader::open(file_path)
                    .map_err(|e| format!("Failed to open image: {}", e))?;

                match img_reader.decode() {
                    Ok(img) => img,
                    Err(e) => {
                        // Some formats/variants (notably AVIF) may fail to decode via `image` depending on
                        // the underlying codec support. On macOS, fall back to `sips` which supports
                        // more system formats and returns a JPEG directly.
                        #[cfg(target_os = "macos")]
                        if let Ok(Some(data)) = get_thumbnail_with_sips(file_path, thumbnail_size) {
                            return Ok(Some(data));
                        }
                        // On other platforms, fall back to the bundled FFmpeg sidecar when available.
                        // This is already used for HEIC/HEIF on non-macOS and tends to support more
                        // real-world AVIF variants than the pure-Rust decode path.
                        #[cfg(not(target_os = "macos"))]
                        {
                            if let Ok(Some(data)) = crate::t_video::get_video_thumbnail_sync(
                                file_path,
                                thumbnail_size,
                                None,
                                None,
                            ) {
                                return Ok(Some(data));
                            }
                        }
                        return Err(format!("Failed to decode image: {}", e));
                    }
                }
            };
        if should_use_png_thumbnail(file_path) {
            resize_rgba_image_to_png(
                apply_orientation(img, orientation).to_rgba8(),
                thumbnail_size,
            )
            .map(Some)
        } else {
            resize_dynamic_image_to_jpeg(img, orientation, thumbnail_size).map(Some)
        }
    });

    match result {
        Ok(v) => v,
        Err(_) => {
            eprintln!(
                "Panic caught while creating image thumbnail for: {}",
                file_path
            );
            Ok(None)
        }
    }
}

#[derive(Debug)]
struct EmbeddedJpegCandidate {
    data: Vec<u8>,
    width: u32,
    height: u32,
    max_edge: u32,
}

fn collect_embedded_jpeg_candidates(file_path: &str) -> Result<Vec<EmbeddedJpegCandidate>, String> {
    let exif = match read_exif_permissive(file_path) {
        Some(exif) => exif,
        None => return Ok(Vec::new()),
    };

    let buf = exif.buf();
    let mut candidates: Vec<EmbeddedJpegCandidate> = Vec::new();

    // The parser caps IFD count at 8. Scan all possible IFDs for embedded JPEGs.
    for ifd_index in 0u16..8u16 {
        let ifd = In(ifd_index);
        let offset = exif
            .get_field(Tag::JPEGInterchangeFormat, ifd)
            .and_then(|field| field.value.get_uint(0))
            .map(|value| value as usize);
        let len = exif
            .get_field(Tag::JPEGInterchangeFormatLength, ifd)
            .and_then(|field| field.value.get_uint(0))
            .map(|value| value as usize);

        let (offset, len) = match (offset, len) {
            (Some(offset), Some(len)) if len > 4 => (offset, len),
            _ => continue,
        };

        let end = offset.saturating_add(len);
        if end > buf.len() {
            continue;
        }

        let candidate = &buf[offset..end];
        // Basic JPEG signature check to avoid selecting non-JPEG payloads.
        if !(candidate.starts_with(&[0xFF, 0xD8])) {
            continue;
        }

        let data = candidate.to_vec();
        let (width, height, max_edge) = match image::load_from_memory(&data) {
            Ok(image) => {
                let (width, height) = image.dimensions();
                (width, height, width.max(height))
            }
            Err(_) => continue,
        };

        if max_edge == 0 {
            continue;
        }

        candidates.push(EmbeddedJpegCandidate {
            data,
            width,
            height,
            max_edge,
        });
    }

    Ok(candidates)
}

fn select_embedded_jpeg_for_preview(file_path: &str) -> Result<Option<Vec<u8>>, String> {
    let candidates = collect_embedded_jpeg_candidates(file_path)?;
    let (raw_width, raw_height) = t_libraw::get_raw_dimensions(file_path)?;
    let mut selected: Option<EmbeddedJpegCandidate> = None;

    for candidate in candidates {
        let width_delta = candidate.width.abs_diff(raw_width);
        let height_delta = candidate.height.abs_diff(raw_height);
        let is_fullsize = width_delta.saturating_mul(100) <= raw_width.max(1)
            && height_delta.saturating_mul(100) <= raw_height.max(1);

        if !is_fullsize {
            continue;
        }

        match &selected {
            Some(best) if candidate.max_edge <= best.max_edge => {}
            _ => selected = Some(candidate),
        }
    }

    Ok(selected.map(|item| item.data))
}

fn select_embedded_jpeg_for_thumbnail(
    file_path: &str,
    thumbnail_size: u32,
) -> Result<Option<Vec<u8>>, String> {
    let candidates = collect_embedded_jpeg_candidates(file_path)?;
    if candidates.is_empty() {
        return Ok(None);
    }

    let mut best_not_smaller: Option<EmbeddedJpegCandidate> = None;
    let mut best_smaller: Option<EmbeddedJpegCandidate> = None;

    for candidate in candidates {
        if candidate.max_edge >= thumbnail_size {
            match &best_not_smaller {
                Some(best) if candidate.max_edge >= best.max_edge => {}
                _ => best_not_smaller = Some(candidate),
            }
        } else {
            match &best_smaller {
                Some(best) if candidate.max_edge <= best.max_edge => {}
                _ => best_smaller = Some(candidate),
            }
        }
    }

    Ok(best_not_smaller.or(best_smaller).map(|item| item.data))
}

fn get_jpeg_orientation_from_bytes(data: &[u8]) -> i32 {
    let exif = match read_exif_from_bytes_permissive(data) {
        Some(exif) => exif,
        None => return 1,
    };

    exif.get_field(Tag::Orientation, In::PRIMARY)
        .and_then(|field| field.value.get_uint(0))
        .map(|value| value as i32)
        .unwrap_or(1)
}

fn raw_preview_fallback(file_path: &str) -> Result<Option<Vec<u8>>, String> {
    // Fallback: EXIF-based embedded JPEG extraction
    let preview = {
        let _zone = crate::t_trace::zone!(
            "embedded_thumbnail_extraction",
            "file={file_path}, source=exif"
        );
        select_embedded_jpeg_for_preview(file_path)
    };
    if let Ok(Some(preview)) = preview {
        let image = {
            let _zone = crate::t_trace::zone!("bitmap_decode", "file={file_path}, source=fallback");
            image::load_from_memory(&preview)
                .map_err(|e| format!("Failed to decode embedded RAW preview: {}", e))?
        };
        let image = apply_orientation(image, get_jpeg_orientation_from_bytes(&preview));
        let buf = {
            let _zone = crate::t_trace::zone!(
                "jpeg_encode",
                "file={file_path}, width={}, height={}, source=fallback",
                image.width(),
                image.height()
            );
            crate::t_jpeg::encode_rgb8(&image.to_rgb8(), 85)
                .map_err(|e| format!("Failed to encode embedded RAW preview: {}", e))?
        };
        return Ok(Some(buf));
    }

    #[cfg(target_os = "macos")]
    if let Ok(Some(data)) = get_thumbnail_with_sips(file_path, 4096) {
        return Ok(Some(data));
    }

    let orientation = get_image_orientation(file_path);

    // Final fallback for formats that can be decoded directly by `image`.
    if let Ok(Some(data)) = get_image_thumbnail(file_path, orientation, 4096) {
        return Ok(Some(data));
    }

    Ok(None)
}

pub fn get_raw_dimensions(file_path: &str) -> Result<(u32, u32), String> {
    if let Ok((width, height, _raw_flip)) = t_libraw::get_raw_dimensions_with_flip(file_path) {
        if width > 0 && height > 0 {
            return Ok((width, height));
        }
    }

    if let Ok((width, height)) = get_image_dimensions(file_path) {
        if width > 0 && height > 0 {
            return Ok((width, height));
        }
    }

    if let Ok(Some((width, height))) = get_raw_dimensions_from_exif(file_path) {
        return Ok((width, height));
    }

    #[cfg(target_os = "macos")]
    if let Ok(Some((width, height))) = get_dimensions_with_sips(file_path) {
        return Ok((width, height));
    }

    if let Ok(Some(preview)) = select_embedded_jpeg_for_preview(file_path) {
        if let Ok(image) = image::load_from_memory(&preview) {
            return Ok(image.dimensions());
        }
    }

    Err("Failed to resolve RAW dimensions".to_string())
}

pub fn get_raw_thumbnail(
    file_path: &str,
    orientation: i32,
    thumbnail_size: u32,
) -> Result<Option<Vec<u8>>, String> {
    // Primary: LibRaw handles extraction and rotation
    if let Ok(Some(data)) = t_libraw::get_raw_thumbnail(file_path, thumbnail_size) {
        return Ok(Some(data));
    }

    // Fallback: EXIF-based embedded JPEG extraction
    if let Ok(Some(preview)) = select_embedded_jpeg_for_thumbnail(file_path, thumbnail_size) {
        let img = image::load_from_memory(&preview)
            .map_err(|e| format!("Failed to decode RAW preview image: {}", e))?;
        return resize_dynamic_image_to_jpeg(
            img,
            get_jpeg_orientation_from_bytes(&preview),
            thumbnail_size,
        )
        .map(Some);
    }

    #[cfg(target_os = "macos")]
    if let Ok(Some(data)) = get_thumbnail_with_sips(file_path, thumbnail_size) {
        return Ok(Some(data));
    }

    // Fallback for formats that can be decoded directly by `image`.
    get_image_thumbnail(file_path, orientation, thumbnail_size)
}

/// edit image impl

/// crop data
#[derive(Debug, Deserialize, Serialize)]
pub struct CropData {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

/// resize data
#[derive(Debug, Deserialize, Serialize)]
pub struct ResizeData {
    width: Option<u32>,
    height: Option<u32>,
}

/// edit params
#[derive(Debug, Deserialize, Serialize)]
pub struct EditParams {
    #[serde(rename = "sourceFilePath")]
    source_file_path: String,
    #[serde(rename = "destFilePath")]
    dest_file_path: String,
    #[serde(rename = "outputFormat")]
    output_format: String,
    orientation: i32, // exif orientation value
    #[serde(rename = "flipHorizontal")]
    flip_horizontal: bool,
    #[serde(rename = "flipVertical")]
    flip_vertical: bool,
    rotate: i32,
    crop: CropData,
    resize: ResizeData,
    quality: Option<u8>,
    // New adjustments
    filter: Option<String>,  // "grayscale", "sepia", "invert"
    brightness: Option<i32>, // -100 to 100
    contrast: Option<f32>,   // -100.0 to 100.0
    blur: Option<f32>,       // sigma > 0
    hue_rotate: Option<i32>, // degrees
    saturation: Option<f32>, // multiplier, 1.0 is normal
}

/// edit an image and save to dest file
pub async fn edit_image(params: EditParams) -> bool {
    let _pause = crate::t_cpu::pause_background_work();

    if let Ok(img) = get_edited_image(&params).await {
        let path = Path::new(&params.dest_file_path);
        let format = match params.output_format.as_str() {
            "png" => image::ImageFormat::Png,
            "webp" => image::ImageFormat::WebP,
            _ => image::ImageFormat::Jpeg,
        };

        // Snapshot original metadata before overwriting the file.
        // For overwrite (source == dest) we must copy the original to a
        // temp location first — once we File::create the destination the
        // original EXIF is gone. For save-as-new the source is untouched.
        let metadata_backup_path = if format == image::ImageFormat::Jpeg
            || format == image::ImageFormat::WebP
        {
            match prepare_metadata_backup_path(&params.source_file_path, &params.dest_file_path) {
                Ok(path) => path,
                Err(_) => return false,
            }
        } else {
            None
        };

        let metadata_source = metadata_backup_path
            .as_ref()
            .map(|p| p.as_path())
            .unwrap_or_else(|| Path::new(&params.source_file_path));

        let quality = params.quality.unwrap_or(80);
        let save_ok = if format == image::ImageFormat::Jpeg {
            if let Ok(file) = std::fs::File::create(path) {
                let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(file, quality);
                encoder.encode_image(&img).is_ok()
            } else {
                false
            }
        } else {
            img.save_with_format(path, format).is_ok()
        };

        if !save_ok {
            cleanup_metadata_backup(&metadata_backup_path);
            return false;
        }

        if format == image::ImageFormat::Jpeg || format == image::ImageFormat::WebP {
            if let Err(_) = copy_metadata_to_output(metadata_source, path) {
                if metadata_backup_path.is_some() {
                    let _ = fs::copy(metadata_source, path);
                } else {
                    let _ = fs::remove_file(path);
                }
                cleanup_metadata_backup(&metadata_backup_path);
                return false;
            }

            cleanup_metadata_backup(&metadata_backup_path);
        }

        return true;
    }
    false
}

fn prepare_metadata_backup_path(
    source_file_path: &str,
    dest_file_path: &str,
) -> Result<Option<PathBuf>, String> {
    if source_file_path != dest_file_path {
        return Ok(None);
    }

    let source_path = Path::new(source_file_path);
    let extension = source_path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("tmp");
    let backup_path = std::env::temp_dir().join(format!(
        "lap-edit-metadata-{}.{}",
        Uuid::new_v4(),
        extension
    ));

    fs::copy(source_path, &backup_path)
        .map_err(|e| format!("Failed to create metadata backup: {}", e))?;

    Ok(Some(backup_path))
}

fn cleanup_metadata_backup(path: &Option<PathBuf>) {
    if let Some(path) = path {
        let _ = fs::remove_file(path);
    }
}

/// Copies metadata from source to destination.
/// Prefers little_exif for JPEGs and falls back to kamadak-exif for RAW formats.
fn copy_metadata_to_output(source_path: &Path, dest_path: &Path) -> Result<(), String> {
    let source_path_buf = source_path.to_path_buf();

    // Check file type to detect RAW formats
    let file_type =
        crate::t_utils::get_file_type(source_path.to_str().unwrap_or_default()).unwrap_or(0);
    let is_raw = file_type == 3;

    let mut little_exif_worked = false;
    let mut little_exif_error = String::new();

    if !is_raw {
        // Use little_exif for standard formats (JPEG/WebP).
        // Wrapped in catch_unwind as little_exif can panic on malformed data.
        let result = panic::catch_unwind(AssertUnwindSafe(|| {
            LittleExifMetadata::new_from_path(&source_path_buf)
        }));

        match result {
            Ok(Ok(mut metadata)) => {
                sanitize_edit_output_metadata(&mut metadata);
                if let Err(e) = metadata.write_to_file(dest_path) {
                    little_exif_error = format!("little_exif write failed: {}", e);
                } else {
                    little_exif_worked = true;
                }
            }
            Ok(Err(e)) => {
                little_exif_error = format!("little_exif read failed: {}", e);
            }
            Err(_) => {
                little_exif_error = "little_exif panicked".to_string();
            }
        }
    }

    if little_exif_worked {
        return Ok(());
    }

    // Fallback: use kamadak-exif which has broader RAW support
    match copy_metadata_from_raw_to_jpeg(source_path, dest_path) {
        Ok(()) => Ok(()),
        Err(raw_error) => {
            if is_raw {
                Err(format!("RAW metadata extraction failed: {}", raw_error))
            } else {
                Err(format!(
                    "Metadata copy failed. little_exif: {}; kamadak: {}",
                    little_exif_error, raw_error
                ))
            }
        }
    }
}

/// Removes tags that shouldn't be copied to the edited output (like original orientation and dimensions).
fn sanitize_edit_output_metadata(metadata: &mut LittleExifMetadata) {
    metadata.remove_tag_by_hex_group(0x0112, ExifTagGroup::GENERIC); // Orientation
    metadata.remove_tag_by_hex_group(0x0100, ExifTagGroup::GENERIC); // ImageWidth
    metadata.remove_tag_by_hex_group(0x0101, ExifTagGroup::GENERIC); // ImageLength
    metadata.remove_tag_by_hex_group(0xA002, ExifTagGroup::EXIF); // PixelXDimension
    metadata.remove_tag_by_hex_group(0xA003, ExifTagGroup::EXIF); // PixelYDimension
    metadata.remove_tag_by_hex_group(0x0201, ExifTagGroup::GENERIC); // JPEGInterchangeFormat
    metadata.remove_tag_by_hex_group(0x0202, ExifTagGroup::GENERIC); // JPEGInterchangeFormatLength
}

/// Filter for EXIF fields to copy.
/// We mainly copy PRIMARY IFD and exclude pointers or hardware-specific tags that
/// might be invalidated by the image edit (like StripOffsets or Orientation).
fn should_copy_exif_field(field: &exif::Field) -> bool {
    if field.ifd_num != In::PRIMARY {
        return false;
    }

    !matches!(
        field.tag,
        Tag::ExifIFDPointer
            | Tag::GPSInfoIFDPointer
            | Tag::InteropIFDPointer
            | Tag::StripOffsets
            | Tag::StripByteCounts
            | Tag::TileOffsets
            | Tag::TileByteCounts
            | Tag::JPEGInterchangeFormat
            | Tag::JPEGInterchangeFormatLength
            | Tag::Orientation
            | Tag::ImageWidth
            | Tag::ImageLength
            | Tag::PixelXDimension
            | Tag::PixelYDimension
    )
}

/// Extracts EXIF from a (potentially RAW) source and injects it into a JPEG destination.
/// Includes a three-pass reduction logic to ensure metadata fits within the 64KB JPEG segment limit.
fn copy_metadata_from_raw_to_jpeg(source_path: &Path, dest_path: &Path) -> Result<(), String> {
    let file = File::open(source_path)
        .map_err(|e| format!("Failed to open source metadata file: {}", e))?;
    let mut reader = BufReader::new(file);

    // Try read_from_container first (handles JPEG/TIFF/RAW-TIFF)
    let exif = match Reader::new().read_from_container(&mut reader) {
        Ok(exif) => exif,
        Err(_) => {
            // Fallback: try raw TIFF read (some RAWs are just TIFF structures)
            let data = fs::read(source_path).map_err(|e| e.to_string())?;
            match Reader::new().read_raw(data) {
                Ok(exif) => exif,
                Err(_) => return Ok(()), // Truly no metadata found or unreadable, skip
            }
        }
    };

    // Helper to attempt encoding a set of fields and check if it fits in 64KB
    let encode_and_check = |fields: Vec<&exif::Field>| -> Option<Vec<u8>> {
        let mut writer = exif::experimental::Writer::new();
        for field in fields {
            writer.push_field(field);
        }
        let mut tiff_cursor = Cursor::new(Vec::new());
        if writer.write(&mut tiff_cursor, exif.little_endian()).is_ok() {
            let data = tiff_cursor.into_inner();
            if data.len() <= 65527 {
                // JPEG APP1 max is 65535, minus 8 bytes header
                return Some(data);
            }
        }
        None
    };

    // Pass 1: Attempt to copy all standard fields
    let initial_fields: Vec<&exif::Field> = exif
        .fields()
        .filter(|f| should_copy_exif_field(f))
        .collect();
    let mut exif_data = encode_and_check(initial_fields);

    // Pass 2: If too large, strip typically large vendor blocks (MakerNote, UserComment)
    if exif_data.is_none() {
        let reduced_fields: Vec<&exif::Field> = exif
            .fields()
            .filter(|f| should_copy_exif_field(f))
            .filter(|f| !matches!(f.tag, Tag::MakerNote | Tag::UserComment))
            .collect();
        exif_data = encode_and_check(reduced_fields);
    }

    // Pass 3: If still too large, keep only the most essential photography and GPS tags
    if exif_data.is_none() {
        let essential_fields: Vec<&exif::Field> = exif
            .fields()
            .filter(|f| should_copy_exif_field(f))
            .filter(|f| {
                matches!(
                    f.tag,
                    Tag::Make
                        | Tag::Model
                        | Tag::DateTimeOriginal
                        | Tag::DateTimeDigitized
                        | Tag::ExposureTime
                        | Tag::FNumber
                        | Tag::PhotographicSensitivity
                        | Tag::FocalLength
                        | Tag::LensMake
                        | Tag::LensModel
                        | Tag::ExposureBiasValue
                        | Tag::GPSLatitudeRef
                        | Tag::GPSLatitude
                        | Tag::GPSLongitudeRef
                        | Tag::GPSLongitude
                        | Tag::GPSAltitudeRef
                        | Tag::GPSAltitude
                )
            })
            .collect();
        exif_data = encode_and_check(essential_fields);
    }

    if let Some(data) = exif_data {
        write_jpeg_exif_block(dest_path, &data)
    } else {
        eprintln!("EXIF metadata still too large even after stripping, skipping");
        Ok(())
    }
}

/// Manually injects a TIFF-formatted EXIF block into a JPEG file's APP1 segment.
/// This is used when high-level libraries (like little_exif) fail or are not applicable.
fn write_jpeg_exif_block(dest_path: &Path, exif_tiff_data: &[u8]) -> Result<(), String> {
    let mut file_buffer =
        fs::read(dest_path).map_err(|e| format!("Failed to read destination JPEG: {}", e))?;

    // Clear existing metadata using little_exif if possible
    let _ = LittleExifMetadata::clear_metadata(&mut file_buffer, FileExtension::JPEG);

    if file_buffer.len() < 2 || file_buffer[0] != 0xFF || file_buffer[1] != 0xD8 {
        return Err("Destination file is not a valid JPEG".to_string());
    }

    // Prepare APP1 segment: FF E1 + Length + "Exif\0\0" + TIFF data
    let app1_length = (2 + 6 + exif_tiff_data.len()) as u16;
    let mut app1_segment = Vec::with_capacity(2 + 2 + 6 + exif_tiff_data.len());
    app1_segment.extend_from_slice(&[0xFF, 0xE1]);
    app1_segment.extend_from_slice(&app1_length.to_be_bytes());
    app1_segment.extend_from_slice(b"Exif\0\0");
    app1_segment.extend_from_slice(exif_tiff_data);

    // Reconstruct file: FF D8 + New APP1 + Remainder of file
    let mut output = Vec::with_capacity(file_buffer.len() + app1_segment.len());
    output.extend_from_slice(&file_buffer[..2]);
    output.extend_from_slice(&app1_segment);
    output.extend_from_slice(&file_buffer[2..]);

    fs::write(dest_path, output).map_err(|e| format!("Failed to write destination JPEG: {}", e))
}

/// copy an image to clipboard
pub fn copy_image_to_clipboard(img: DynamicImage) -> bool {
    let (width, height) = img.dimensions();
    let rgba = img.to_rgba8();
    let bytes = rgba.into_raw();

    if let Ok(mut clipboard) = Clipboard::new() {
        let image_data = arboard::ImageData {
            width: width as usize,
            height: height as usize,
            bytes: std::borrow::Cow::Owned(bytes),
        };
        return clipboard.set_image(image_data).is_ok();
    }
    false
}

pub(crate) fn is_heic_path(file_path: &str) -> bool {
    matches!(
        t_utils::get_file_extension(file_path)
            .unwrap_or_default()
            .to_lowercase()
            .as_str(),
        "heic" | "heif" | "hif"
    )
}

fn is_avif_path(file_path: &str) -> bool {
    matches!(
        t_utils::get_file_extension(file_path)
            .unwrap_or_default()
            .to_lowercase()
            .as_str(),
        "avif"
    )
}

pub(crate) fn is_ffmpeg_backed_image_path(file_path: &str) -> bool {
    t_utils::get_file_extension(file_path).is_some_and(|extension| {
        crate::t_common::FFMPEG_BACKED_IMGS
            .iter()
            .any(|item| item.eq_ignore_ascii_case(&extension))
    })
}

fn should_generate_preview_for_file(file_path: &str, file_type: i64) -> bool {
    file_type == 3
        || crate::t_libraw::is_tiff_path(file_path)
        || t_jxl::is_jxl_path(file_path)
        || is_heic_path(file_path)
        || is_ffmpeg_backed_image_path(file_path)
        || is_avif_path(file_path)
}

async fn get_generated_preview_bytes(file_path: &str) -> Result<Option<Vec<u8>>, String> {
    let file_type = t_utils::get_file_type(file_path).unwrap_or(0);

    if file_type == 3 {
        return resolve_raw_preview(file_path, None)
            .await
            .map_err(RawPreviewError::into_message);
    }

    if t_jxl::is_jxl_path(file_path) {
        return t_jxl::get_jxl_preview_image(file_path, 4096);
    }

    if crate::t_libraw::is_tiff_path(file_path) {
        return match resolve_raw_preview(file_path, None).await {
            Ok(data) => Ok(data),
            Err(RawPreviewError::Superseded(message)) => Err(message),
            Err(RawPreviewError::Failed(_)) => {
                #[cfg(target_os = "macos")]
                {
                    get_thumbnail_with_sips(file_path, 4096)
                }
                #[cfg(not(target_os = "macos"))]
                {
                    Ok(None)
                }
            }
        };
    }

    if is_heic_path(file_path) {
        return crate::t_heif::get_heif_preview(file_path, get_image_orientation(file_path), 4096);
    }

    if is_ffmpeg_backed_image_path(file_path) {
        return crate::t_video::get_video_thumbnail(file_path, 4096, None, None).await;
    }

    if is_avif_path(file_path) {
        return get_image_thumbnail(file_path, get_image_orientation(file_path), 4096);
    }

    Ok(None)
}

async fn clipboard_preview_png(file_paths: &[String]) -> Option<Vec<u8>> {
    let _pause = crate::t_cpu::pause_background_work();

    for file_path in file_paths {
        let file_type = t_utils::get_file_type(file_path).unwrap_or(0);
        if file_type != 1 && file_type != 3 {
            continue;
        }
        let img = if should_generate_preview_for_file(file_path, file_type) {
            let Some(preview) = get_generated_preview_bytes(file_path).await.ok().flatten() else {
                continue;
            };
            let Ok(img) = image::load_from_memory(&preview) else {
                continue;
            };
            img
        } else {
            let Ok(img) = image::open(Path::new(file_path)) else {
                continue;
            };
            img
        };
        let mut png = std::io::Cursor::new(Vec::new());
        if img.write_to(&mut png, image::ImageFormat::Png).is_ok() {
            return Some(png.into_inner());
        }
    }
    None
}

pub async fn copy_files_to_clipboard(
    app_handle: &tauri::AppHandle,
    file_paths: Vec<String>,
) -> Result<usize, String> {
    let file_paths = file_paths
        .into_iter()
        .filter(|path| Path::new(path).is_file())
        // The UI limits copying to 10 content items. RAW+JPEG pairs expand
        // one item into two physical files, so retain both components.
        .take(20)
        .collect::<Vec<_>>();
    if file_paths.is_empty() {
        return Err("No valid files to copy".to_string());
    }
    let preview = clipboard_preview_png(&file_paths).await;
    crate::t_pasteboard::copy_files_and_image(app_handle, &file_paths, preview.as_deref()).await?;
    Ok(file_paths.len())
}

/// copy an edited image to clipboard
pub async fn copy_edited_image_to_clipboard(params: EditParams) -> bool {
    let _pause = crate::t_cpu::pause_background_work();

    if let Ok(img) = get_edited_image(&params).await {
        return copy_image_to_clipboard(img);
    }
    false
}

/// get an edited image
async fn get_edited_image(params: &EditParams) -> Result<DynamicImage, String> {
    let file_type = t_utils::get_file_type(&params.source_file_path).unwrap_or(0);
    let mut img = if should_generate_preview_for_file(&params.source_file_path, file_type) {
        let preview = get_generated_preview_bytes(&params.source_file_path)
            .await?
            .ok_or_else(|| "Failed to resolve editable preview image".to_string())?;
        let img = image::load_from_memory(&preview)
            .map_err(|e| format!("Failed to decode editable preview image: {}", e))?;

        img
    } else {
        let path = Path::new(&params.source_file_path);
        let mut img = image::open(path).map_err(|e| e.to_string())?;
        // orientation adjustment based on exif orientation value
        img = apply_orientation(img, params.orientation);
        img
    };

    // 1. Flip
    if params.flip_horizontal {
        img = img.fliph();
    }
    if params.flip_vertical {
        img = img.flipv();
    }

    // 2. Rotate
    match params.rotate {
        90 => img = img.rotate90(),
        180 => img = img.rotate180(),
        270 => img = img.rotate270(),
        -90 => img = img.rotate270(),
        -180 => img = img.rotate180(),
        -270 => img = img.rotate90(),
        _ => {}
    }

    // 3. Crop
    if params.crop.width > 0 && params.crop.height > 0 {
        img = img.crop_imm(
            params.crop.x,
            params.crop.y,
            params.crop.width,
            params.crop.height,
        );
    }

    // 4. Resize
    if let (Some(w), Some(h)) = (params.resize.width, params.resize.height) {
        if w > 0 && h > 0 {
            img = img.resize_exact(w, h, image::imageops::FilterType::Lanczos3);
        }
    }

    // 5. Adjustments & Filters
    // NOTE: These implementations match CSS filter spec so preview == saved result.

    // Brightness: CSS brightness(X%) multiplies each channel by X/100.
    // Frontend sends -100..100, meaning factor = (100 + b) / 100.
    if let Some(b) = params.brightness {
        if b != 0 {
            let factor = (100 + b) as f32 / 100.0;
            let mut rgba = img.to_rgba8();
            for pixel in rgba.pixels_mut() {
                pixel[0] = (pixel[0] as f32 * factor).clamp(0.0, 255.0) as u8;
                pixel[1] = (pixel[1] as f32 * factor).clamp(0.0, 255.0) as u8;
                pixel[2] = (pixel[2] as f32 * factor).clamp(0.0, 255.0) as u8;
            }
            img = DynamicImage::ImageRgba8(rgba);
        }
    }

    // Contrast: CSS contrast(X%) scales deviation from 128 gray by X/100.
    // Frontend sends -100..100, meaning factor = (100 + c) / 100.
    if let Some(c) = params.contrast {
        if c != 0.0 {
            let factor = (100.0 + c) / 100.0;
            let mut rgba = img.to_rgba8();
            for pixel in rgba.pixels_mut() {
                pixel[0] = ((pixel[0] as f32 - 128.0) * factor + 128.0).clamp(0.0, 255.0) as u8;
                pixel[1] = ((pixel[1] as f32 - 128.0) * factor + 128.0).clamp(0.0, 255.0) as u8;
                pixel[2] = ((pixel[2] as f32 - 128.0) * factor + 128.0).clamp(0.0, 255.0) as u8;
            }
            img = DynamicImage::ImageRgba8(rgba);
        }
    }

    // Blur
    if let Some(sigma) = params.blur {
        if sigma > 0.0 {
            img = img.blur(sigma);
        }
    }

    // Hue Rotate
    if let Some(hue) = params.hue_rotate {
        if hue != 0 {
            img = img.huerotate(hue);
        }
    }

    // Saturation
    if let Some(saturation) = params.saturation {
        if (saturation - 1.0).abs() > f32::EPSILON {
            let mut rgba = img.to_rgba8();
            for pixel in rgba.pixels_mut() {
                let r = pixel[0] as f32;
                let g = pixel[1] as f32;
                let b = pixel[2] as f32;

                // Simple saturation: blend pixel with its grayscale value
                // Luma = 0.299 * R + 0.587 * G + 0.114 * B
                let luma = 0.299 * r + 0.587 * g + 0.114 * b;

                let new_r = (luma + saturation * (r - luma)).clamp(0.0, 255.0) as u8;
                let new_g = (luma + saturation * (g - luma)).clamp(0.0, 255.0) as u8;
                let new_b = (luma + saturation * (b - luma)).clamp(0.0, 255.0) as u8;

                pixel[0] = new_r;
                pixel[1] = new_g;
                pixel[2] = new_b;
            }
            img = DynamicImage::ImageRgba8(rgba);
        }
    }

    // Filter
    if let Some(filter) = &params.filter {
        match filter.as_str() {
            "grayscale" => {
                img = DynamicImage::ImageLuma8(img.to_luma8());
            }
            "invert" => {
                img.invert();
            }
            "sepia" => {
                // Manual Sepia implementation since standard image crate might not have it exposed simply
                // Formula:
                // R = (r * 0.393) + (g * 0.769) + (b * 0.189)
                // G = (r * 0.349) + (g * 0.686) + (b * 0.168)
                // B = (r * 0.272) + (g * 0.534) + (b * 0.131)
                let mut rgba = img.to_rgba8();
                for pixel in rgba.pixels_mut() {
                    let r = pixel[0] as f32;
                    let g = pixel[1] as f32;
                    let b = pixel[2] as f32;

                    let new_r = (r * 0.393 + g * 0.769 + b * 0.189).min(255.0) as u8;
                    let new_g = (r * 0.349 + g * 0.686 + b * 0.168).min(255.0) as u8;
                    let new_b = (r * 0.272 + g * 0.534 + b * 0.131).min(255.0) as u8;

                    pixel[0] = new_r;
                    pixel[1] = new_g;
                    pixel[2] = new_b;
                    // alpha unchanged
                }
                img = DynamicImage::ImageRgba8(rgba);
            }
            _ => {}
        }
    }

    Ok(img)
}

#[cfg(target_os = "macos")]
pub fn get_thumbnail_with_sips(
    file_path: &str,
    thumbnail_size: u32,
) -> Result<Option<Vec<u8>>, String> {
    use std::fs;
    use std::process::Command;
    use std::time::{SystemTime, UNIX_EPOCH};

    let temp_dir = std::env::temp_dir();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| format!("System clock error: {}", e))?
        .subsec_nanos();
    let temp_file = temp_dir.join(format!("thumb_{}.jpg", nanos));
    let temp_output = temp_file.to_str().ok_or("Invalid temp path")?;

    let output = Command::new("sips")
        .arg("--resampleHeight")
        .arg(thumbnail_size.to_string())
        .arg("-s")
        .arg("format")
        .arg("jpeg")
        .arg(file_path)
        .arg("--out")
        .arg(temp_output)
        .output()
        .map_err(|e| format!("Failed to run sips: {}", e))?;

    if !output.status.success() {
        return Err(format!(
            "sips failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }

    let data = fs::read(&temp_file).map_err(|e| format!("Failed to read temp file: {}", e))?;
    let _ = fs::remove_file(temp_file);

    Ok(Some(data))
}

#[cfg(target_os = "macos")]
pub fn get_dimensions_with_sips(file_path: &str) -> Result<Option<(u32, u32)>, String> {
    let output = Command::new("sips")
        .arg("-g")
        .arg("pixelWidth")
        .arg("-g")
        .arg("pixelHeight")
        .arg(file_path)
        .output()
        .map_err(|e| format!("Failed to run sips for dimensions: {}", e))?;

    if !output.status.success() {
        return Err(format!(
            "sips dimension probe failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut width: Option<u32> = None;
    let mut height: Option<u32> = None;

    for line in stdout.lines() {
        let line = line.trim();
        if let Some(value) = line.strip_prefix("pixelWidth:") {
            width = value.trim().parse::<u32>().ok();
        } else if let Some(value) = line.strip_prefix("pixelHeight:") {
            height = value.trim().parse::<u32>().ok();
        }
    }

    match (width, height) {
        (Some(width), Some(height)) if width > 0 && height > 0 => Ok(Some((width, height))),
        _ => Ok(None),
    }
}

const FILE_IMAGE_RESULT_CACHE_MAX: usize = 8;

#[derive(Clone)]
struct FileImageCacheEntry {
    signature: (u64, u128),
    data: Vec<u8>,
}

struct FileImageResultCache {
    entries: HashMap<String, FileImageCacheEntry>,
    order: VecDeque<String>,
}

impl FileImageResultCache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn get(&mut self, file_path: &str, signature: (u64, u128)) -> Option<Vec<u8>> {
        let entry = self.entries.get(file_path)?;
        if entry.signature != signature {
            self.entries.remove(file_path);
            self.order.retain(|item| item != file_path);
            return None;
        }

        self.order.retain(|item| item != file_path);
        self.order.push_back(file_path.to_string());
        Some(entry.data.clone())
    }

    fn contains(&self, file_path: &str, signature: (u64, u128)) -> bool {
        self.entries
            .get(file_path)
            .is_some_and(|entry| entry.signature == signature)
    }

    fn insert(&mut self, file_path: String, signature: (u64, u128), data: Vec<u8>) {
        self.entries
            .insert(file_path.clone(), FileImageCacheEntry { signature, data });
        self.order.retain(|item| item != &file_path);
        self.order.push_back(file_path);

        while self.order.len() > FILE_IMAGE_RESULT_CACHE_MAX {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            }
        }
    }
}

static FILE_IMAGE_RESULT_CACHE: Lazy<Mutex<FileImageResultCache>> =
    Lazy::new(|| Mutex::new(FileImageResultCache::new()));

const MAX_RAW_PREVIEW_REQUESTS: usize = 4;

#[cfg(feature = "perfetto")]
static NEXT_RAW_PREVIEW_REQUEST_ID: AtomicU64 = AtomicU64::new(1);

#[inline(always)]
fn next_raw_preview_request_id() -> u64 {
    #[cfg(feature = "perfetto")]
    return NEXT_RAW_PREVIEW_REQUEST_ID.fetch_add(1, Ordering::Relaxed);
    #[cfg(not(feature = "perfetto"))]
    return 0;
}

#[derive(Clone)]
enum RawPreviewOutcome {
    Resolved(Result<Option<Vec<u8>>, String>),
    Superseded,
}

enum RawPreviewError {
    Superseded(String),
    Failed(String),
}

impl RawPreviewError {
    fn into_message(self) -> String {
        match self {
            Self::Superseded(message) | Self::Failed(message) => message,
        }
    }
}

struct RawPreviewWaiter {
    result_tx: tokio::sync::oneshot::Sender<RawPreviewOutcome>,
}

impl RawPreviewWaiter {
    fn finish(self, outcome: &RawPreviewOutcome) {
        let _ = self.result_tx.send(outcome.clone());
    }
}

struct RawPreviewRequest {
    request_id: u64,
    file_path: String,
    cache_signature: Option<(u64, u128)>,
    waiters: Vec<RawPreviewWaiter>,
    queued_at: Instant,
    pending_at_enqueue: usize,
    disposition: &'static str,
}

impl RawPreviewRequest {
    fn can_join(&self, file_path: &str, cache_signature: Option<(u64, u128)>) -> bool {
        self.file_path == file_path
            && (self.cache_signature.is_none()
                || cache_signature.is_none()
                || self.cache_signature == cache_signature)
    }

    fn finish(self, outcome: RawPreviewOutcome) {
        for waiter in self.waiters {
            waiter.finish(&outcome);
        }
    }

    fn start_queue(&mut self, pending: usize, disposition: &'static str) {
        self.pending_at_enqueue = pending;
        self.disposition = disposition;
    }
}

#[derive(Default)]
struct RawPreviewQueueState {
    active: Option<RawPreviewRequest>,
    /// Oldest at the front, next request at the back.
    pending: Vec<RawPreviewRequest>,
}

impl RawPreviewQueueState {
    /// Joins active duplicates, promotes pending duplicates, and returns any
    /// evicted oldest request.
    fn enqueue(&mut self, mut request: RawPreviewRequest) -> Option<RawPreviewRequest> {
        if let Some(active) = self
            .active
            .as_mut()
            .filter(|active| active.can_join(&request.file_path, request.cache_signature))
        {
            // This caller has no scheduler wait and joins the decode already
            // represented by the active worker-thread zone.
            active.waiters.append(&mut request.waiters);
            return None;
        }

        if let Some(index) = self
            .pending
            .iter()
            .position(|pending| pending.file_path == request.file_path)
        {
            let mut pending = self.pending.remove(index);
            if request.cache_signature.is_some() {
                pending.cache_signature = request.cache_signature;
            }
            pending.disposition = "joined_pending";
            pending.waiters.append(&mut request.waiters);
            self.pending.push(pending);
            return None;
        }

        let pending_capacity = MAX_RAW_PREVIEW_REQUESTS - usize::from(self.active.is_some());
        let evicted = (self.pending.len() >= pending_capacity).then(|| self.pending.remove(0));
        // `pending` is the queue depth this request lands at, itself included.
        request.start_queue(self.pending.len() + 1, "queued");
        self.pending.push(request);
        let queued = self.pending.last().expect("queued RAW preview disappeared");
        crate::t_trace::raw_preview_queue_begin(
            queued.request_id,
            &queued.file_path,
            self.pending.len(),
        );
        crate::t_trace::raw_preview_queue_depth(self.pending.len());
        evicted
    }

    fn prioritize(&mut self, file_path: &str) -> bool {
        if let Some(index) = self
            .pending
            .iter()
            .position(|pending| pending.file_path == file_path)
        {
            let request = self.pending.remove(index);
            self.pending.push(request);
            return true;
        }

        self.active
            .as_ref()
            .is_some_and(|active| active.file_path == file_path)
    }

    fn start_next(
        &mut self,
    ) -> Option<(
        u64,
        String,
        Option<(u64, u128)>,
        bool,
        u64,
        usize,
        &'static str,
    )> {
        debug_assert!(self.active.is_none());
        let request = self.pending.pop()?;
        let shared = request.waiters.len() > 1;
        let work = (
            request.request_id,
            request.file_path.clone(),
            request.cache_signature,
            shared,
            request.queued_at.elapsed().as_micros() as u64,
            request.pending_at_enqueue,
            request.disposition,
        );
        crate::t_trace::raw_preview_queue_handoff(request.request_id);
        self.active = Some(request);
        crate::t_trace::raw_preview_queue_depth(self.pending.len());
        Some(work)
    }
}

struct RawPreviewQueue {
    state: Mutex<RawPreviewQueueState>,
    request_available: Condvar,
}

impl RawPreviewQueue {
    fn submit(&self, request: RawPreviewRequest) {
        let evicted = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.enqueue(request)
        };

        if let Some(evicted) = evicted {
            // Do not retry an evicted request through another expensive path.
            crate::t_trace::raw_preview_queue_cancel(evicted.request_id);
            evicted.finish(RawPreviewOutcome::Superseded);
        }
        self.request_available.notify_one();
    }

    fn prioritize(&self, file_path: &str) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .prioritize(file_path)
    }

    fn run(self: Arc<Self>) {
        loop {
            let (
                request_id,
                file_path,
                cache_signature,
                shared,
                queued_us,
                queue_depth,
                disposition,
            ) = {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                while state.pending.is_empty() {
                    state = self
                        .request_available
                        .wait(state)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                }
                state.start_next().expect("pending RAW preview disappeared")
            };

            // Keep the worker alive if Rust-side decoding panics.
            let zone = crate::t_trace::raw_preview_decode_begin(
                request_id,
                &file_path,
                shared,
                queued_us,
                queue_depth,
                disposition,
            );
            let result = panic::catch_unwind(AssertUnwindSafe(|| {
                decode_and_cache_raw_preview(&file_path, cache_signature)
            }))
            .unwrap_or_else(|_| {
                eprintln!("Panic caught while decoding RAW preview: {}", file_path);
                Err(format!("RAW preview decoder panicked: {}", file_path))
            });
            let outcome = match &result {
                Ok(Some(_)) => "resolved",
                Ok(None) => "empty",
                Err(_) => "failed",
            };
            crate::t_trace::raw_preview_outcome(request_id, outcome);
            crate::t_trace::raw_preview_processing_end(request_id, outcome);
            drop(zone);

            let completed = {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                state.active.take()
            };
            if let Some(completed) = completed {
                completed.finish(RawPreviewOutcome::Resolved(result));
            }
        }
    }
}

fn decode_and_cache_raw_preview(
    file_path: &str,
    cache_signature: Option<(u64, u128)>,
) -> Result<Option<Vec<u8>>, String> {
    // It may have been cached while this request waited.
    if let Some(signature) = cache_signature {
        if let Ok(mut cache) = FILE_IMAGE_RESULT_CACHE.lock() {
            if let Some(cached) = cache.get(file_path, signature) {
                return Ok(Some(cached));
            }
        }
    }

    let decoded = match t_libraw::get_raw_preview_image(file_path) {
        Ok(Some(decoded)) => Some(decoded),
        Ok(None) => {
            let _zone =
                crate::t_trace::zone!("raw_preview_fallback", "file={file_path}, reason=empty");
            raw_preview_fallback(file_path)?
        }
        Err(_) => {
            let _zone =
                crate::t_trace::zone!("raw_preview_fallback", "file={file_path}, reason=failed");
            raw_preview_fallback(file_path)?
        }
    };

    if let (Some(signature), Some(decoded)) = (cache_signature, decoded.as_ref()) {
        if let Ok(mut cache) = FILE_IMAGE_RESULT_CACHE.lock() {
            cache.insert(file_path.to_string(), signature, decoded.clone());
        }
    }

    Ok(decoded)
}

/// Four-request LIFO scheduler: the active decode completes while up to three
/// wait, newest first. Duplicate pending requests are promoted.
static RAW_PREVIEW_QUEUE: Lazy<Arc<RawPreviewQueue>> = Lazy::new(|| {
    let queue = Arc::new(RawPreviewQueue {
        state: Mutex::new(RawPreviewQueueState::default()),
        request_available: Condvar::new(),
    });
    let worker = Arc::clone(&queue);

    std::thread::Builder::new()
        .name("raw-decoder".to_string())
        // Extra stack headroom for stack-heavy LibRaw decoders.
        .stack_size(8 * 1024 * 1024)
        .spawn(move || worker.run())
        .expect("Failed to spawn the RAW decoder thread");

    queue
});

/// Promotes a pending preview when the UI reuses its unresolved promise.
pub fn prioritize_raw_preview(file_path: &str) -> bool {
    Lazy::get(&RAW_PREVIEW_QUEUE).is_some_and(|queue| queue.prioritize(file_path))
}

/// Runs the RAW/TIFF preview pipeline through the LIFO worker so each active
/// request completes before the next begins.
async fn resolve_raw_preview(
    file_path: &str,
    cache_signature: Option<(u64, u128)>,
) -> Result<Option<Vec<u8>>, RawPreviewError> {
    let (result_tx, result_rx) = tokio::sync::oneshot::channel();
    RAW_PREVIEW_QUEUE.submit(RawPreviewRequest {
        request_id: next_raw_preview_request_id(),
        file_path: file_path.to_string(),
        cache_signature,
        waiters: vec![RawPreviewWaiter { result_tx }],
        queued_at: Instant::now(),
        pending_at_enqueue: 0,
        disposition: "submitted",
    });

    match result_rx.await {
        Ok(RawPreviewOutcome::Resolved(result)) => result.map_err(RawPreviewError::Failed),
        Ok(RawPreviewOutcome::Superseded) => Err(RawPreviewError::Superseded(format!(
            "RAW preview request superseded: {}",
            file_path
        ))),
        Err(error) => Err(RawPreviewError::Failed(format!(
            "RAW preview worker stopped before resolving {}: {}",
            file_path, error
        ))),
    }
}

fn get_file_signature(file_path: &str) -> Result<(u64, u128), String> {
    let metadata = fs::metadata(file_path)
        .map_err(|e| format!("Failed to read file metadata for cache: {}", e))?;
    let modified = metadata
        .modified()
        .map_err(|e| format!("Failed to read file modified time for cache: {}", e))?
        .duration_since(UNIX_EPOCH)
        .map_err(|e| format!("Invalid file modified time for cache: {}", e))?
        .as_millis();
    Ok((metadata.len(), modified))
}

pub async fn get_file_image_bytes_cached(file_path: &str) -> Result<Vec<u8>, String> {
    // Pause at request entry so queued previews and every decoder branch are covered.
    let _pause = crate::t_cpu::pause_background_work();

    let file_type = t_utils::get_file_type(file_path).unwrap_or(0);
    let cache_signature = if should_generate_preview_for_file(file_path, file_type) {
        Some(get_file_signature(file_path)?)
    } else {
        None
    };

    if let Some(signature) = cache_signature {
        if let Ok(mut cache) = FILE_IMAGE_RESULT_CACHE.lock() {
            if let Some(cached) = cache.get(file_path, signature) {
                return Ok(cached);
            }
        }
    }

    let image_data = if file_type == 3 {
        resolve_raw_preview(file_path, cache_signature)
            .await
            .map_err(RawPreviewError::into_message)?
            .ok_or_else(|| format!("Failed to resolve RAW preview image: {}", file_path))?
    } else if t_jxl::is_jxl_path(file_path) {
        t_jxl::get_jxl_preview_image(file_path, 4096)?
            .ok_or_else(|| format!("Failed to resolve JXL preview image: {}", file_path))?
    } else if is_heic_path(file_path) {
        crate::t_heif::get_heif_preview(file_path, get_image_orientation(file_path), 4096)?
            .ok_or_else(|| format!("Failed to resolve HEIC preview image: {}", file_path))?
    } else if is_ffmpeg_backed_image_path(file_path) {
        crate::t_video::get_video_thumbnail(file_path, 4096, None, None)
            .await?
            .ok_or_else(|| {
                format!(
                    "Failed to resolve FFmpeg-backed preview image: {}",
                    file_path
                )
            })?
    } else if cfg!(target_os = "linux") && is_avif_path(file_path) {
        get_image_thumbnail(file_path, get_image_orientation(file_path), 4096)?
            .ok_or_else(|| format!("Failed to resolve AVIF preview image: {}", file_path))?
    } else if crate::t_libraw::is_tiff_path(file_path) {
        match resolve_raw_preview(file_path, cache_signature).await {
            Ok(Some(data)) => data,
            Err(RawPreviewError::Superseded(message)) => return Err(message),
            _ => tokio::fs::read(file_path)
                .await
                .map_err(|e| format!("Failed to read the image: {}", e))?,
        }
    } else {
        tokio::fs::read(file_path)
            .await
            .map_err(|e| format!("Failed to read the image: {}", e))?
    };

    if let Some(signature) = cache_signature {
        if let Ok(mut cache) = FILE_IMAGE_RESULT_CACHE.lock() {
            // RAW/TIFF decoding may already have populated the cache.
            if !cache.contains(file_path, signature) {
                cache.insert(file_path.to_string(), signature, image_data.clone());
            }
        }
    }

    Ok(image_data)
}

#[cfg(test)]
mod raw_preview_queue_tests {
    use super::*;

    fn request(
        file_path: &str,
    ) -> (
        RawPreviewRequest,
        tokio::sync::oneshot::Receiver<RawPreviewOutcome>,
    ) {
        let (result_tx, result_rx) = tokio::sync::oneshot::channel();
        (
            RawPreviewRequest {
                request_id: next_raw_preview_request_id(),
                file_path: file_path.to_string(),
                cache_signature: None,
                waiters: vec![RawPreviewWaiter { result_tx }],
                queued_at: Instant::now(),
                pending_at_enqueue: 0,
                disposition: "test",
            },
            result_rx,
        )
    }

    #[test]
    fn pending_previews_run_newest_first_after_active_completes() {
        let mut state = RawPreviewQueueState::default();
        state.active = Some(request("1").0);
        for file_path in ["2", "3", "4"] {
            assert!(state.enqueue(request(file_path).0).is_none());
        }

        state.active.take();
        let mut order = Vec::new();
        while let Some((_, file_path, ..)) = state.start_next() {
            order.push(file_path);
            state.active.take();
        }

        assert_eq!(order, ["4", "3", "2"]);
    }

    #[test]
    fn repeated_pending_preview_is_promoted_and_coalesced() {
        let mut state = RawPreviewQueueState::default();
        state.active = Some(request("1").0);
        for file_path in ["2", "3", "4"] {
            state.enqueue(request(file_path).0);
        }

        state.enqueue(request("3").0);

        assert_eq!(
            state
                .pending
                .iter()
                .map(|request| request.file_path.as_str())
                .collect::<Vec<_>>(),
            ["2", "4", "3"]
        );
        assert_eq!(state.pending.last().unwrap().waiters.len(), 2);
    }

    #[test]
    fn pending_preview_can_be_prioritized_without_another_request() {
        let mut state = RawPreviewQueueState::default();
        state.active = Some(request("1").0);
        for file_path in ["2", "3", "4"] {
            state.enqueue(request(file_path).0);
        }

        assert!(state.prioritize("3"));

        assert_eq!(
            state
                .pending
                .iter()
                .map(|request| request.file_path.as_str())
                .collect::<Vec<_>>(),
            ["2", "4", "3"]
        );
        assert_eq!(state.pending.last().unwrap().waiters.len(), 1);
    }

    #[test]
    fn pending_preview_uses_the_newest_file_signature_without_duplication() {
        let mut state = RawPreviewQueueState::default();
        state.active = Some(request("1").0);

        let mut old = request("2").0;
        old.cache_signature = Some((10, 100));
        state.enqueue(old);

        let mut new = request("2").0;
        new.cache_signature = Some((20, 200));
        state.enqueue(new);

        assert_eq!(state.pending.len(), 1);
        assert_eq!(state.pending[0].cache_signature, Some((20, 200)));
        assert_eq!(state.pending[0].waiters.len(), 2);
    }

    #[test]
    fn repeated_active_preview_joins_the_in_flight_decode() {
        let mut state = RawPreviewQueueState::default();
        state.active = Some(request("1").0);

        assert!(state.enqueue(request("1").0).is_none());

        assert!(state.pending.is_empty());
        assert_eq!(state.active.as_ref().unwrap().waiters.len(), 2);
    }

    #[test]
    fn full_queue_supersedes_the_oldest_pending_preview() {
        let mut state = RawPreviewQueueState::default();
        state.active = Some(request("1").0);
        let mut oldest_result_rx = None;
        for file_path in ["2", "3", "4"] {
            let (request, result_rx) = request(file_path);
            if file_path == "2" {
                oldest_result_rx = Some(result_rx);
            }
            assert!(state.enqueue(request).is_none());
        }

        let evicted = state.enqueue(request("5").0).unwrap();
        assert_eq!(evicted.file_path, "2");
        evicted.finish(RawPreviewOutcome::Superseded);

        assert!(matches!(
            oldest_result_rx.unwrap().try_recv(),
            Ok(RawPreviewOutcome::Superseded)
        ));
        assert_eq!(
            state.pending.len() + usize::from(state.active.is_some()),
            MAX_RAW_PREVIEW_REQUESTS
        );
    }
}
