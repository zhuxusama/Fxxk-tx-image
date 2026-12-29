use anyhow::Result;
use image::imageops::FilterType;
use image::{DynamicImage, GenericImageView, ImageFormat, Rgb, RgbImage};
use rayon::prelude::*;
use rusqlite::params;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use walkdir::WalkDir;

use crate::ai::VisionEngine;
use crate::config::{is_supported_ext, AppPaths, IMG_SIZE};
use crate::db::{open_db, quantize_vec_i8, set_meta};
use crate::dedup::run_deduplication_with_progress;

#[derive(Debug, Clone, Serialize)]
pub struct PipelineProgress {
    pub running: bool,
    pub stage: String,
    pub stage_label: String,
    pub percent: f64,
    pub target_dir: String,
    pub enum_method: String,
    pub total_found: usize,
    pub skipped: usize,
    pub total_todo: usize,
    pub processed: usize,
    pub corrupt: usize,
    pub img_per_sec: f64,
    pub mb_per_sec: f64,
    pub scanned_gb: f64,
    pub total_gb: f64,
    pub eta_sec: f64,
    pub elapsed_sec: f64,
    pub error: String,
    pub dedup_summary: serde_json::Value,
    pub logs: Vec<String>,
}

impl Default for PipelineProgress {
    fn default() -> Self {
        Self {
            running: false,
            stage: "idle".into(),
            stage_label: "空闲".into(),
            percent: 0.0,
            target_dir: String::new(),
            enum_method: String::new(),
            total_found: 0,
            skipped: 0,
            total_todo: 0,
            processed: 0,
            corrupt: 0,
            img_per_sec: 0.0,
            mb_per_sec: 0.0,
            scanned_gb: 0.0,
            total_gb: 0.0,
            eta_sec: 0.0,
            elapsed_sec: 0.0,
            error: String::new(),
            dedup_summary: serde_json::json!({}),
            logs: Vec::new(),
        }
    }
}

impl PipelineProgress {
    pub fn push_log(&mut self, msg: impl AsRef<str>) {
        let ts = chrono::Local::now().format("%H:%M:%S");
        let line = format!("[{ts}] {}", msg.as_ref());
        println!("{line}");
        self.logs.push(line);
        if self.logs.len() > 200 {
            let drain_n = self.logs.len() - 200;
            self.logs.drain(0..drain_n);
        }
    }
}

pub fn now_unix() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn mtime_secs(meta: &std::fs::Metadata) -> f64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Decode an image by sniffing its actual Magic Bytes first (handles QQ's frequent quirk of saving
/// PNG/WebP/GIF images under a fake `.jpg` extension!), falling back to extension-based `image::open`.
pub fn open_image_by_content(path: &str) -> Option<DynamicImage> {
    if let Ok(reader) = image::ImageReader::open(path) {
        if let Ok(guessed) = reader.with_guessed_format() {
            if let Ok(im) = guessed.decode() {
                return Some(im);
            }
        }
    }
    image::open(path).ok()
}

/// Fast single-pass downscale + white-background alpha composite for scanning/thumbnails.
/// For large images (> 2x target), uses a fast Nearest pre-shrink first (10-30x faster than full Triangle!)
pub fn to_white_rgb(img: &DynamicImage, max_side: Option<u32>) -> RgbImage {
    let pre_cow;
    let resized_cow;
    let work: &DynamicImage = if let Some(ms) = max_side {
        let (w, h) = img.dimensions();
        if w > ms || h > ms {
            let base: &DynamicImage = if w > ms * 2 || h > ms * 2 {
                pre_cow = img.resize(ms * 2, ms * 2, FilterType::Nearest);
                &pre_cow
            } else {
                img
            };
            resized_cow = base.resize(ms, ms, FilterType::Triangle);
            &resized_cow
        } else {
            img
        }
    } else {
        img
    };

    if work.color().has_alpha() {
        let rgba = work.to_rgba8();
        let (w, h) = rgba.dimensions();
        let mut out = RgbImage::new(w, h);
        for (x, y, px) in rgba.enumerate_pixels() {
            let a = px[3] as u32;
            let inv = 255 - a;
            let r = ((px[0] as u32 * a + 255 * inv) / 255) as u8;
            let g = ((px[1] as u32 * a + 255 * inv) / 255) as u8;
            let b = ((px[2] as u32 * a + 255 * inv) / 255) as u8;
            out.put_pixel(x, y, Rgb([r, g, b]));
        }
        out
    } else {
        work.to_rgb8()
    }
}

/// Zero-copy-friendly direct bilinear sampler straight to `target x target` RGB8.
/// Avoids `DynamicImage::resize_exact`'s expensive full-image `Rgba8` conversion/allocation
/// (a 6000x4000 JPEG would otherwise allocate 96 MB just to shrink to 224x224!).
fn to_white_rgb_exact(img: &DynamicImage, target: u32) -> RgbImage {
    let t = target as usize;
    let mut out = vec![0u8; t * t * 3];

    match img {
        DynamicImage::ImageRgb8(rgb) => {
            let (w, h) = (rgb.width() as usize, rgb.height() as usize);
            let src = rgb.as_raw();
            if w == 0 || h == 0 {
                return RgbImage::new(target, target);
            }
            let x_scale = w as f32 / t as f32;
            let y_scale = h as f32 / t as f32;
            let x_idx: Vec<usize> = (0..t)
                .map(|dx| (((dx as f32 + 0.5) * x_scale) as usize).min(w - 1))
                .collect();
            let x_idx2: Vec<usize> = (0..t)
                .map(|dx| (x_idx[dx] + 1).min(w - 1))
                .collect();

            for dy in 0..t {
                let sy0 = (((dy as f32 + 0.5) * y_scale) as usize).min(h - 1);
                let sy1 = (sy0 + 1).min(h - 1);
                let row0 = sy0 * w * 3;
                let row1 = sy1 * w * 3;
                let out_row = dy * t * 3;
                for dx in 0..t {
                    let c0 = x_idx[dx] * 3;
                    let c1 = x_idx2[dx] * 3;
                    let p00 = row0 + c0;
                    let p01 = row0 + c1;
                    let p10 = row1 + c0;
                    let p11 = row1 + c1;
                    let o = out_row + dx * 3;
                    out[o] = ((src[p00] as u16 + src[p01] as u16 + src[p10] as u16 + src[p11] as u16) >> 2) as u8;
                    out[o + 1] = ((src[p00 + 1] as u16 + src[p01 + 1] as u16 + src[p10 + 1] as u16 + src[p11 + 1] as u16) >> 2) as u8;
                    out[o + 2] = ((src[p00 + 2] as u16 + src[p01 + 2] as u16 + src[p10 + 2] as u16 + src[p11 + 2] as u16) >> 2) as u8;
                }
            }
            return RgbImage::from_raw(target, target, out).unwrap();
        }
        DynamicImage::ImageRgba8(rgba) => {
            let (w, h) = (rgba.width() as usize, rgba.height() as usize);
            let src = rgba.as_raw();
            if w == 0 || h == 0 {
                return RgbImage::new(target, target);
            }
            let x_scale = w as f32 / t as f32;
            let y_scale = h as f32 / t as f32;
            let x_idx: Vec<usize> = (0..t)
                .map(|dx| (((dx as f32 + 0.5) * x_scale) as usize).min(w - 1))
                .collect();

            for dy in 0..t {
                let sy = (((dy as f32 + 0.5) * y_scale) as usize).min(h - 1);
                let row = sy * w * 4;
                let out_row = dy * t * 3;
                for dx in 0..t {
                    let p = row + x_idx[dx] * 4;
                    let a = src[p + 3] as u32;
                    let o = out_row + dx * 3;
                    if a == 255 {
                        out[o] = src[p];
                        out[o + 1] = src[p + 1];
                        out[o + 2] = src[p + 2];
                    } else {
                        let inv = 255 - a;
                        out[o] = ((src[p] as u32 * a + 255 * inv) / 255) as u8;
                        out[o + 1] = ((src[p + 1] as u32 * a + 255 * inv) / 255) as u8;
                        out[o + 2] = ((src[p + 2] as u32 * a + 255 * inv) / 255) as u8;
                    }
                }
            }
            return RgbImage::from_raw(target, target, out).unwrap();
        }
        DynamicImage::ImageLuma8(gray) => {
            let (w, h) = (gray.width() as usize, gray.height() as usize);
            let src = gray.as_raw();
            if w == 0 || h == 0 {
                return RgbImage::new(target, target);
            }
            let x_scale = w as f32 / t as f32;
            let y_scale = h as f32 / t as f32;
            let x_idx: Vec<usize> = (0..t)
                .map(|dx| (((dx as f32 + 0.5) * x_scale) as usize).min(w - 1))
                .collect();
            for dy in 0..t {
                let sy = (((dy as f32 + 0.5) * y_scale) as usize).min(h - 1);
                let row = sy * w;
                let out_row = dy * t * 3;
                for dx in 0..t {
                    let v = src[row + x_idx[dx]];
                    let o = out_row + dx * 3;
                    out[o] = v;
                    out[o + 1] = v;
                    out[o + 2] = v;
                }
            }
            return RgbImage::from_raw(target, target, out).unwrap();
        }
        _ => {}
    }

    // Fallback for uncommon pixel formats (16-bit PNG, LA8, etc.)
    let work = img.resize_exact(target, target, FilterType::Triangle);
    if work.color().has_alpha() {
        let rgba = work.to_rgba8();
        let mut fallback = RgbImage::new(target, target);
        for (x, y, px) in rgba.enumerate_pixels() {
            let a = px[3] as u32;
            let inv = 255 - a;
            let r = ((px[0] as u32 * a + 255 * inv) / 255) as u8;
            let g = ((px[1] as u32 * a + 255 * inv) / 255) as u8;
            let b = ((px[2] as u32 * a + 255 * inv) / 255) as u8;
            fallback.put_pixel(x, y, Rgb([r, g, b]));
        }
        fallback
    } else {
        work.to_rgb8()
    }
}

pub fn compute_dhash_hex(rgb: &RgbImage) -> String {
    let small = image::imageops::resize(rgb, 9, 8, FilterType::Triangle);
    let mut bits: u64 = 0;
    for y in 0..8u32 {
        for x in 0..8u32 {
            let p0 = small.get_pixel(x, y);
            let p1 = small.get_pixel(x + 1, y);
            let g0 = (p0[0] as u32 * 299 + p0[1] as u32 * 587 + p0[2] as u32 * 114) / 1000;
            let g1 = (p1[0] as u32 * 299 + p1[1] as u32 * 587 + p1[2] as u32 * 114) / 1000;
            bits = (bits << 1) | u64::from(g1 > g0);
        }
    }
    format!("{bits:016x}")
}

pub fn encode_jpeg_thumb(rgb: &RgbImage, max_side: u32, quality: u8) -> Option<Vec<u8>> {
    let (w, h) = rgb.dimensions();
    let thumb = if w > max_side || h > max_side {
        let scale = (max_side as f32 / w.max(h) as f32).min(1.0);
        let nw = ((w as f32 * scale).round() as u32).max(1);
        let nh = ((h as f32 * scale).round() as u32).max(1);
        image::imageops::resize(rgb, nw, nh, FilterType::Triangle)
    } else {
        rgb.clone()
    };
    let mut buf = Cursor::new(Vec::with_capacity(12 * 1024));
    let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality);
    enc.encode_image(&thumb).ok()?;
    Some(buf.into_inner())
}

pub fn thumb_cache_path(thumb_dir: &Path, image_id: i64) -> PathBuf {
    thumb_dir
        .join(format!("{:04}", image_id / 1000))
        .join(format!("{image_id}.jpg"))
}

struct EnumItem {
    path: PathBuf,
    path_str: String,
    rel_path: String,
    ext: String,
    size_bytes: u64,
    mtime: f64,
}

fn parallel_enumerate(
    target_dir: &Path,
    limit: Option<usize>,
    stop: &AtomicBool,
) -> (Vec<EnumItem>, String) {
    let mut top_dirs = Vec::new();
    let mut top_files = Vec::new();

    if let Ok(rd) = std::fs::read_dir(target_dir) {
        for entry in rd.flatten() {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let p = entry.path();
            if let Ok(ft) = entry.file_type() {
                if ft.is_dir() {
                    top_dirs.push(p);
                } else if ft.is_file() {
                    if let Some(ext) = p.extension().and_then(|s| s.to_str()) {
                        let ext_dot = format!(".{}", ext.to_ascii_lowercase());
                        if is_supported_ext(&ext_dot) {
                            if let Ok(meta) = entry.metadata() {
                                let rel = p
                                    .strip_prefix(target_dir)
                                    .unwrap_or(&p)
                                    .to_string_lossy()
                                    .to_string();
                                top_files.push(EnumItem {
                                    path_str: p.to_string_lossy().to_string(),
                                    path: p,
                                    rel_path: rel,
                                    ext: ext_dot,
                                    size_bytes: meta.len(),
                                    mtime: mtime_secs(&meta),
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    if let Some(lim) = limit {
        if top_files.len() >= lim {
            top_files.truncate(lim);
            return (top_files, "Rayon 并行扫描(限量)".into());
        }
        top_dirs.sort();
        for dir in top_dirs {
            if stop.load(Ordering::Relaxed) || top_files.len() >= lim {
                break;
            }
            for e in WalkDir::new(&dir).follow_links(false).into_iter().flatten() {
                if stop.load(Ordering::Relaxed) || top_files.len() >= lim {
                    break;
                }
                if !e.file_type().is_file() {
                    continue;
                }
                let p = e.path();
                if let Some(ext) = p.extension().and_then(|s| s.to_str()) {
                    let ext_dot = format!(".{}", ext.to_ascii_lowercase());
                    if is_supported_ext(&ext_dot) {
                        if let Ok(meta) = e.metadata() {
                            let rel = p
                                .strip_prefix(target_dir)
                                .unwrap_or(p)
                                .to_string_lossy()
                                .to_string();
                            top_files.push(EnumItem {
                                path_str: p.to_string_lossy().to_string(),
                                path: p.to_path_buf(),
                                rel_path: rel,
                                ext: ext_dot,
                                size_bytes: meta.len(),
                                mtime: mtime_secs(&meta),
                            });
                        }
                    }
                }
            }
        }
        return (top_files, "Rayon 限量扫描".into());
    }

    // Full scan: fan out all top-level subdirectories across Rayon thread pool!
    let sub_results: Vec<Vec<EnumItem>> = top_dirs
        .par_iter()
        .map(|dir| {
            let mut local = Vec::new();
            for e in WalkDir::new(dir).follow_links(false).into_iter().flatten() {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                if !e.file_type().is_file() {
                    continue;
                }
                let p = e.path();
                if let Some(ext) = p.extension().and_then(|s| s.to_str()) {
                    let ext_dot = format!(".{}", ext.to_ascii_lowercase());
                    if is_supported_ext(&ext_dot) {
                        if let Ok(meta) = e.metadata() {
                            let rel = p
                                .strip_prefix(target_dir)
                                .unwrap_or(p)
                                .to_string_lossy()
                                .to_string();
                            local.push(EnumItem {
                                path_str: p.to_string_lossy().to_string(),
                                path: p.to_path_buf(),
                                rel_path: rel,
                                ext: ext_dot,
                                size_bytes: meta.len(),
                                mtime: mtime_secs(&meta),
                            });
                        }
                    }
                }
            }
            local
        })
        .collect();

    for mut v in sub_results {
        top_files.append(&mut v);
    }
    (top_files, "Rust Rayon 多线程并行枚举".into())
}

struct DecodedItem {
    path_str: String,
    rel_path: String,
    ext: String,
    size_bytes: u64,
    mtime: f64,
    width: u32,
    height: u32,
    is_animated: i32,
    n_frames: i32,
    sha256: Option<String>,
    dhash: Option<String>,
    nchw: Option<Vec<f32>>,
    corrupt: bool,
}

fn decode_one(item: &EnumItem, need_sha: bool, need_tensor: bool) -> DecodedItem {
    // Fast streaming path for giant GIFs when SHA-256 isn't needed:
    // Reads ONLY the first 2 frames (~200 KB) instead of slurping an entire 22 MB animated GIF!
    if item.ext == ".gif" && !need_sha {
        if let Ok(file) = std::fs::File::open(&item.path) {
            let reader = std::io::BufReader::new(file);
            if let Ok(dec) = image::codecs::gif::GifDecoder::new(reader) {
                use image::AnimationDecoder;
                let mut frames = dec.into_frames();
                if let Some(Ok(first)) = frames.next() {
                    let has_second = frames.next().is_some();
                    let im = DynamicImage::ImageRgba8(first.into_buffer());
                    let (w, h) = im.dimensions();
                    let r224 = to_white_rgb_exact(&im, IMG_SIZE);
                    let dhash = compute_dhash_hex(&r224);
                    let nchw = if need_tensor {
                        let plane = (IMG_SIZE * IMG_SIZE) as usize;
                        let mut buf = vec![0.0f32; 3 * plane];
                        let raw_rgb = r224.as_raw();
                        for idx in 0..plane {
                            let base = idx * 3;
                            buf[idx] = raw_rgb[base] as f32 * (1.0 / 127.5) - 1.0;
                            buf[plane + idx] = raw_rgb[base + 1] as f32 * (1.0 / 127.5) - 1.0;
                            buf[2 * plane + idx] = raw_rgb[base + 2] as f32 * (1.0 / 127.5) - 1.0;
                        }
                        Some(buf)
                    } else {
                        None
                    };
                    return DecodedItem {
                        path_str: item.path_str.clone(),
                        rel_path: item.rel_path.clone(),
                        ext: item.ext.clone(),
                        size_bytes: item.size_bytes,
                        mtime: item.mtime,
                        width: w,
                        height: h,
                        is_animated: if has_second { 1 } else { 0 },
                        n_frames: if has_second { 2 } else { 1 },
                        sha256: None,
                        dhash: Some(dhash),
                        nchw,
                        corrupt: false,
                    };
                }
            }
        }
    }

    let raw = match std::fs::read(&item.path) {
        Ok(b) => b,
        Err(_) => {
            return DecodedItem {
                path_str: item.path_str.clone(),
                rel_path: item.rel_path.clone(),
                ext: item.ext.clone(),
                size_bytes: item.size_bytes,
                mtime: item.mtime,
                width: 0,
                height: 0,
                is_animated: 0,
                n_frames: 1,
                sha256: None,
                dhash: None,
                nchw: None,
                corrupt: true,
            };
        }
    };

    let sha256 = if need_sha {
        let mut h = Sha256::new();
        h.update(&raw);
        Some(hex::encode(h.finalize()))
    } else {
        None
    };

    // Single-pass GIF decode (extracts frame 1 + checks if animated without decoding twice!)
    let (decoded, is_animated) = if item.ext == ".gif" {
        if let Ok(dec) = image::codecs::gif::GifDecoder::new(Cursor::new(&raw)) {
            use image::AnimationDecoder;
            let mut frames = dec.into_frames();
            match frames.next() {
                Some(Ok(first)) => {
                    let has_second = frames.next().is_some();
                    let im = DynamicImage::ImageRgba8(first.into_buffer());
                    (Ok(im), if has_second { 1 } else { 0 })
                }
                _ => (image::load_from_memory(&raw), 0),
            }
        } else {
            (image::load_from_memory(&raw), 0)
        }
    } else {
        let res = image::load_from_memory(&raw).or_else(|_| {
            let fmt = ImageFormat::from_path(&item.path)?;
            image::load_from_memory_with_format(&raw, fmt)
        });
        (res, 0)
    };

    match decoded {
        Ok(im) => {
            let (w, h) = im.dimensions();
            // Single fast 224x224 pass — zero redundant thumbnail JPEG encoding or disk writes!
            let r224 = to_white_rgb_exact(&im, IMG_SIZE);
            let dhash = compute_dhash_hex(&r224);

            let nchw = if need_tensor {
                let plane = (IMG_SIZE * IMG_SIZE) as usize;
                let mut buf = vec![0.0f32; 3 * plane];
                let raw_rgb = r224.as_raw();
                for idx in 0..plane {
                    let base = idx * 3;
                    buf[idx] = raw_rgb[base] as f32 * (1.0 / 127.5) - 1.0;
                    buf[plane + idx] = raw_rgb[base + 1] as f32 * (1.0 / 127.5) - 1.0;
                    buf[2 * plane + idx] = raw_rgb[base + 2] as f32 * (1.0 / 127.5) - 1.0;
                }
                Some(buf)
            } else {
                None
            };

            DecodedItem {
                path_str: item.path_str.clone(),
                rel_path: item.rel_path.clone(),
                ext: item.ext.clone(),
                size_bytes: item.size_bytes,
                mtime: item.mtime,
                width: w,
                height: h,
                is_animated,
                n_frames: if is_animated == 1 { 2 } else { 1 },
                sha256,
                dhash: Some(dhash),
                nchw,
                corrupt: false,
            }
        }
        Err(_) => DecodedItem {
            path_str: item.path_str.clone(),
            rel_path: item.rel_path.clone(),
            ext: item.ext.clone(),
            size_bytes: item.size_bytes,
            mtime: item.mtime,
            width: 0,
            height: 0,
            is_animated: 0,
            n_frames: 1,
            sha256,
            dhash: None,
            nchw: None,
            corrupt: true,
        },
    }
}

struct PreppedBatch {
    decoded: Vec<DecodedItem>,
    valid_indices: Vec<usize>,
    batch_tensor: Vec<f32>,
    corrupt_inc: usize,
    raw_count: usize,
}

pub fn run_scan_pipeline(
    paths: &AppPaths,
    target_dir: &Path,
    limit: Option<usize>,
    batch_size: usize,
    min_size_kb: u64,
    run_dedup_after: bool,
    only_dedup: bool,
    progress: Arc<RwLock<PipelineProgress>>,
    stop: Arc<AtomicBool>,
) -> Result<()> {
    let t_start = Instant::now();
    {
        let mut p = progress.write().unwrap();
        *p = PipelineProgress {
            running: true,
            stage: "enumerating".into(),
            stage_label: "Rust Rayon 并行枚举目录...".into(),
            percent: 2.0,
            target_dir: target_dir.to_string_lossy().to_string(),
            ..Default::default()
        };
        p.push_log(format!("开始分析目录：{}", target_dir.display()));
    }

    let result: Result<()> = (|| {
        let mut conn = open_db(&paths.db_path)?;
        set_meta(&conn, "target_dir", &target_dir.to_string_lossy())?;

        if !only_dedup {
            let t_enum = Instant::now();
            let (files, method) = parallel_enumerate(target_dir, limit, &stop);
            let total_gb: f64 = files.iter().map(|f| f.size_bytes as f64).sum::<f64>()
                / (1024.0 * 1024.0 * 1024.0);
            {
                let mut p = progress.write().unwrap();
                p.enum_method = method.clone();
                p.total_found = files.len();
                p.elapsed_sec = t_start.elapsed().as_secs_f64();
                p.push_log(format!(
                    "枚举完成（{method}）：发现 {} 张图片（{total_gb:.2} GB），耗时 {:.2}s",
                    files.len(),
                    t_enum.elapsed().as_secs_f64()
                ));
            }
            if stop.load(Ordering::Relaxed) {
                return Ok(());
            }

            // Load vision AI engine (gracefully runs in 0-MB mode if no model present!)
            let vision = match VisionEngine::try_load(paths) {
                Ok(v) => {
                    let mut p = progress.write().unwrap();
                    p.push_log(format!(
                        "AI 视觉引擎已就绪：{}（{}）",
                        v.model_name, v.backend_name
                    ));
                    set_meta(&conn, "vision_model", &v.model_name)?;
                    Some(v)
                }
                Err(e) => {
                    let mut p = progress.write().unwrap();
                    p.push_log(format!("未检测到 ONNX 视觉模型，启用零模型极速去重与大图清理模式（{e}）"));
                    None
                }
            };

            // Incremental diff against DB
            let mut existing: HashMap<String, (u64, f64, String, bool)> = HashMap::new();
            {
                let mut stmt = conn.prepare(
                    "SELECT i.path, i.size_bytes, i.mtime, i.status, \
                     CASE WHEN e.image_id IS NOT NULL THEN 1 ELSE 0 END \
                     FROM images i LEFT JOIN embeddings e ON e.image_id = i.id",
                )?;
                let rows = stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)? as u64,
                        r.get::<_, f64>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, i32>(4)? == 1,
                    ))
                })?;
                for row in rows.flatten() {
                    existing.insert(row.0, (row.1, row.2, row.3, row.4));
                }
            }

            let mut size_counts: HashMap<u64, usize> = HashMap::new();
            for f in &files {
                *size_counts.entry(f.size_bytes).or_insert(0) += 1;
            }
            for (sz, _, st, _) in existing.values() {
                if st == "active" {
                    *size_counts.entry(*sz).or_insert(0) += 1;
                }
            }

            let min_bytes = min_size_kb * 1024;
            let mut todo: Vec<(EnumItem, bool)> = Vec::new();
            let mut skipped = 0usize;
            let mut filtered_small = 0usize;
            for f in files {
                if min_bytes > 0 && f.size_bytes < min_bytes {
                    filtered_small += 1;
                    continue;
                }
                if let Some((old_sz, old_mt, old_st, has_emb)) = existing.get(&f.path_str) {
                    let same_file = *old_sz == f.size_bytes && (old_mt - f.mtime).abs() < 1e-3;
                    let already_done = old_st == "corrupt"
                        || old_st == "hardlinked"
                        || old_st == "quarantined"
                        || (old_st == "active" && (vision.is_none() || *has_emb));
                    if same_file && already_done {
                        skipped += 1;
                        continue;
                    }
                }
                let need_sha = size_counts.get(&f.size_bytes).copied().unwrap_or(0) >= 2;
                todo.push((f, need_sha));
            }

            // Sort BIGGEST images first so top space hogs are ready to clean within minutes!
            todo.sort_unstable_by(|a, b| b.0.size_bytes.cmp(&a.0.size_bytes));
            let todo_total_bytes: u64 = todo.iter().map(|(f, _)| f.size_bytes).sum();
            let todo_total_gb: f64 = todo_total_bytes as f64 / (1024.0 * 1024.0 * 1024.0);

            let sha_skipped_pct = if todo.is_empty() {
                100.0
            } else {
                let need_cnt = todo.iter().filter(|(_, s)| *s).count();
                (1.0 - need_cnt as f64 / todo.len() as f64) * 100.0
            };

            {
                let mut p = progress.write().unwrap();
                p.stage = "fused_scan_embed".into();
                p.stage_label = if vision.is_some() {
                    "CPU/GPU 异步双缓冲流水线扫描 + AI 打标中（大图优先，按需生成缩略图）...".into()
                } else {
                    "多核并行解码中（零模型模式，大图优先）...".into()
                };
                p.skipped = skipped + filtered_small;
                p.total_todo = todo.len();
                let filter_note = if filtered_small > 0 {
                    format!("，按最小体积 ≥{min_size_kb} KB 跳过小图 {filtered_small} 张")
                } else {
                    String::new()
                };
                p.push_log(format!(
                    "增量比对完成：已缓存跳过 {skipped} 张{filter_note}；待处理 {} 张（{todo_total_gb:.2} GB，已按体积从大到小排序，智能跳过 {sha_skipped_pct:.1}% 无碰撞 SHA-256）",
                    todo.len()
                ));
            }

            let t_proc = Instant::now();
            let need_tensor = vision.is_some();
            let bs = batch_size.clamp(32, 256);
            let total_todo = todo.len();

            // Continuous Streaming Multi-Thread Decoder Pool (ZERO per-chunk straggler barriers!):
            // All CPU decoder workers pull items lock-free via AtomicUsize and push immediately into
            // a batcher thread that feeds fixed-size GPU batches continuously!
            let (tx_batch, rx_batch) = std::sync::mpsc::sync_channel::<PreppedBatch>(4);
            let stop_prod = Arc::clone(&stop);
            let producer = std::thread::spawn(move || {
                let total_items = todo.len();
                if total_items == 0 {
                    return;
                }
                let todo_arc = Arc::new(todo);
                let next_idx = Arc::new(AtomicUsize::new(0));
                let n_workers = std::thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(4)
                    .clamp(2, 16);
                let (tx_item, rx_item) = std::sync::mpsc::sync_channel::<DecodedItem>(bs * 4);

                let mut workers = Vec::with_capacity(n_workers);
                for _ in 0..n_workers {
                    let todo_c = Arc::clone(&todo_arc);
                    let idx_c = Arc::clone(&next_idx);
                    let stop_c = Arc::clone(&stop_prod);
                    let tx_c = tx_item.clone();
                    workers.push(std::thread::spawn(move || loop {
                        if stop_c.load(Ordering::Relaxed) {
                            break;
                        }
                        let i = idx_c.fetch_add(1, Ordering::Relaxed);
                        if i >= todo_c.len() {
                            break;
                        }
                        let (ref it, need_sha) = todo_c[i];
                        let dec = decode_one(it, need_sha, need_tensor);
                        if tx_c.send(dec).is_err() {
                            break;
                        }
                    }));
                }
                drop(tx_item);

                let one_len = 3usize * (IMG_SIZE as usize) * (IMG_SIZE as usize);
                let mut decoded: Vec<DecodedItem> = Vec::with_capacity(bs);
                let mut valid_indices: Vec<usize> = Vec::with_capacity(bs);
                let mut batch_tensor: Vec<f32> = if need_tensor {
                    Vec::with_capacity(bs * one_len)
                } else {
                    Vec::new()
                };
                let mut corrupt_inc = 0usize;

                while let Ok(d) = rx_item.recv() {
                    if stop_prod.load(Ordering::Relaxed) {
                        break;
                    }
                    let idx = decoded.len();
                    if d.corrupt {
                        corrupt_inc += 1;
                    } else {
                        valid_indices.push(idx);
                        if let Some(ref t) = d.nchw {
                            batch_tensor.extend_from_slice(t);
                        }
                    }
                    decoded.push(d);

                    if valid_indices.len() >= bs || decoded.len() >= bs * 2 {
                        let pkt = PreppedBatch {
                            raw_count: decoded.len(),
                            decoded,
                            valid_indices,
                            batch_tensor,
                            corrupt_inc,
                        };
                        decoded = Vec::with_capacity(bs);
                        valid_indices = Vec::with_capacity(bs);
                        batch_tensor = if need_tensor {
                            Vec::with_capacity(bs * one_len)
                        } else {
                            Vec::new()
                        };
                        corrupt_inc = 0;
                        if tx_batch.send(pkt).is_err() {
                            break;
                        }
                    }
                }

                if !decoded.is_empty() && !stop_prod.load(Ordering::Relaxed) {
                    let _ = tx_batch.send(PreppedBatch {
                        raw_count: decoded.len(),
                        decoded,
                        valid_indices,
                        batch_tensor,
                        corrupt_inc,
                    });
                }

                drop(rx_item);
                for w in workers {
                    let _ = w.join();
                }
            });

            // Turbo SQLite bulk write mode during scan (restored to NORMAL right after!)
            let _ = conn.execute_batch("PRAGMA synchronous=OFF;");
            let mut processed_now = 0usize;
            let mut corrupt_total = 0usize;
            let mut scanned_bytes: u64 = 0;
            let mut batch_idx = 0usize;
            let mut pending_rows: Vec<(DecodedItem, Option<(String, f32, String, Vec<f32>)>)> =
                Vec::with_capacity(1024);

            let flush_db = |conn: &mut rusqlite::Connection,
                            rows: &mut Vec<(DecodedItem, Option<(String, f32, String, Vec<f32>)>)>|
             -> Result<()> {
                if rows.is_empty() {
                    return Ok(());
                }
                let scanned_at = now_unix();
                let tx = conn.transaction()?;
                {
                    let mut ins_img = tx.prepare_cached(
                        "INSERT INTO images (
                            path, rel_path, ext, size_bytes, mtime, width, height,
                            is_animated, n_frames, sha256, dhash,
                            top_category, top_score, scores_json, status, scanned_at
                         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,'active',?15)
                         ON CONFLICT(path) DO UPDATE SET
                            rel_path=excluded.rel_path,
                            ext=excluded.ext,
                            size_bytes=excluded.size_bytes,
                            mtime=excluded.mtime,
                            width=excluded.width,
                            height=excluded.height,
                            is_animated=excluded.is_animated,
                            n_frames=excluded.n_frames,
                            sha256=COALESCE(excluded.sha256, images.sha256),
                            dhash=excluded.dhash,
                            top_category=COALESCE(excluded.top_category, images.top_category),
                            top_score=CASE WHEN excluded.top_category IS NOT NULL THEN excluded.top_score ELSE images.top_score END,
                            scores_json=COALESCE(excluded.scores_json, images.scores_json),
                            status='active',
                            scanned_at=excluded.scanned_at
                         RETURNING id",
                    )?;
                    let mut ins_emb = tx.prepare_cached(
                        "INSERT OR REPLACE INTO embeddings(image_id, dim, vec) VALUES (?1, ?2, ?3)",
                    )?;
                    let mut ins_corrupt = tx.prepare_cached(
                        "INSERT INTO images (
                            path, rel_path, ext, size_bytes, mtime, width, height,
                            is_animated, n_frames, sha256, status, scanned_at
                         ) VALUES (?1,?2,?3,?4,?5,0,0,0,1,?6,'corrupt',?7)
                         ON CONFLICT(path) DO UPDATE SET status='corrupt', scanned_at=excluded.scanned_at",
                    )?;

                    for (d, ai_opt) in rows.drain(..) {
                        if d.corrupt {
                            ins_corrupt.execute(params![
                                d.path_str,
                                d.rel_path,
                                d.ext,
                                d.size_bytes as i64,
                                d.mtime,
                                d.sha256,
                                scanned_at
                            ])?;
                            continue;
                        }
                        let (top_cat, top_score, scores_json, emb_vec) = match &ai_opt {
                            Some((c, s, sj, ev)) => (Some(c.as_str()), *s as f64, Some(sj.as_str()), Some(ev)),
                            None => (None, 0.0, None, None),
                        };
                        let img_id: i64 = ins_img.query_row(
                            params![
                                d.path_str,
                                d.rel_path,
                                d.ext,
                                d.size_bytes as i64,
                                d.mtime,
                                d.width as i64,
                                d.height as i64,
                                d.is_animated,
                                d.n_frames,
                                d.sha256,
                                d.dhash,
                                top_cat,
                                top_score,
                                scores_json,
                                scanned_at,
                            ],
                            |r| r.get(0),
                        )?;
                        if let Some(ev) = emb_vec {
                            let q_bytes = quantize_vec_i8(ev);
                            ins_emb.execute(params![img_id, ev.len() as i64, q_bytes])?;
                        }
                    }
                }
                tx.commit()?;
                Ok(())
            };

            while let Ok(pkt) = rx_batch.recv() {
                if stop.load(Ordering::Relaxed) {
                    break;
                }

                // Fixed-shape padded batch inference -> DirectML compiles shaders ONCE and flies!
                let mut ai_map: Vec<Option<(String, f32, String, Vec<f32>)>> =
                    (0..pkt.decoded.len()).map(|_| None).collect();
                if let (Some(ref eng), false) = (&vision, pkt.valid_indices.is_empty()) {
                    let ai_list = eng.infer_batch_padded(pkt.valid_indices.len(), bs, pkt.batch_tensor)?;
                    for (pos, ai_item) in ai_list.into_iter().enumerate() {
                        ai_map[pkt.valid_indices[pos]] = Some(ai_item);
                    }
                }

                for (d, ai_opt) in pkt.decoded.into_iter().zip(ai_map.into_iter()) {
                    scanned_bytes += d.size_bytes;
                    pending_rows.push((d, ai_opt));
                }

                processed_now += pkt.raw_count;
                corrupt_total += pkt.corrupt_inc;

                // Commit in large 512-row batches for minimal SQLite lock overhead
                if pending_rows.len() >= 512 || processed_now >= total_todo {
                    flush_db(&mut conn, &mut pending_rows)?;
                }

                let el = t_proc.elapsed().as_secs_f64().max(0.001);
                let ips = processed_now as f64 / el;
                let mbps = (scanned_bytes as f64 / (1024.0 * 1024.0)) / el;
                let done_gb = scanned_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
                let rem_bytes = todo_total_bytes.saturating_sub(scanned_bytes) as f64;
                // Because files are sorted BIGGEST FIRST, count-only ETA overestimates 20-30x early on!
                // Estimate remaining time accurately via byte throughput + minimum small-file overhead (~450 img/s).
                let bytes_per_sec = (scanned_bytes as f64 / el).max(1.0);
                let eta_by_bytes = rem_bytes / bytes_per_sec;
                let rem_cnt = total_todo.saturating_sub(processed_now) as f64;
                let eta_floor_cnt = rem_cnt / ips.max(380.0);
                let eta = eta_by_bytes.max(eta_floor_cnt);
                let vol_pct = if todo_total_bytes > 0 {
                    (scanned_bytes as f64 / todo_total_bytes as f64) * 100.0
                } else {
                    100.0
                };
                let cnt_pct = if total_todo > 0 {
                    (processed_now as f64 / total_todo as f64) * 100.0
                } else {
                    100.0
                };

                let mut p = progress.write().unwrap();
                p.processed = processed_now;
                p.corrupt = corrupt_total;
                p.img_per_sec = (ips * 10.0).round() / 10.0;
                p.mb_per_sec = (mbps * 10.0).round() / 10.0;
                p.scanned_gb = (done_gb * 100.0).round() / 100.0;
                p.total_gb = (todo_total_gb * 100.0).round() / 100.0;
                p.eta_sec = eta.round();
                p.elapsed_sec = t_start.elapsed().as_secs_f64();
                p.percent = if total_todo == 0 {
                    95.0
                } else {
                    // Blend volume progress & count progress so progress bar reflects real work smoothly
                    ((vol_pct * 0.65 + cnt_pct * 0.35) * 0.95).min(95.0)
                };
                if batch_idx % 4 == 0 || processed_now >= total_todo {
                    p.push_log(format!(
                        "进度：{processed_now}/{total_todo}（已扫 {done_gb:.2}/{todo_total_gb:.2} GB [{vol_pct:.1}%] · {mbps:.1} MB/秒 · {ips:.1} 张/秒 · 预计剩余 {:.0}s）",
                        eta
                    ));
                }
                batch_idx += 1;
            }

            // Flush any remaining rows & join producer cleanly
            flush_db(&mut conn, &mut pending_rows)?;
            drop(rx_batch);
            let _ = producer.join();
            let _ = conn.execute_batch("PRAGMA synchronous=NORMAL;");

            if stop.load(Ordering::Relaxed) {
                let mut p = progress.write().unwrap();
                p.stage = "cancelled".into();
                p.stage_label = "已优雅停止（进度已保存，下次可续扫）".into();
                p.running = false;
                p.push_log("收到停止指令，已完成批次已落盘。");
                return Ok(());
            }
        }

        if (run_dedup_after || only_dedup) && !stop.load(Ordering::Relaxed) {
            let (pct_base, pct_span) = if only_dedup { (0.0, 100.0) } else { (95.0, 5.0) };
            {
                let mut p = progress.write().unwrap();
                p.stage = "dedup".into();
                p.stage_label = "三级视觉去重 + 4×4 格子防换字校验中...".into();
                p.percent = pct_base;
                p.push_log("开始 Stage 3 三级去重分析（流式低内存加速引擎）...");
            }
            let summary = run_deduplication_with_progress(
                &mut conn,
                Some(&progress),
                Some(stop.as_ref()),
                pct_base,
                pct_span,
            )?;
            if stop.load(Ordering::Relaxed) {
                let mut p = progress.write().unwrap();
                p.stage = "cancelled".into();
                p.stage_label = "已优雅停止去重（原数据库安全未损坏）".into();
                p.running = false;
                p.push_log("收到停止指令，已安全中断 Stage 3 去重。");
                return Ok(());
            }
            {
                let mut p = progress.write().unwrap();
                p.dedup_summary = serde_json::to_value(&summary).unwrap_or_default();
                p.push_log(format!(
                    "去重完成：L1 精确 {} 组（可省 {:.2} MB）| L2 严格同图 {} 组（同后缀可省 {:.2} MB）| L3 相似复核 {} 组（耗时 {:.2}s）",
                    summary.exact_groups,
                    summary.exact_savable_mb,
                    summary.strict_groups,
                    summary.strict_same_ext_savable_mb,
                    summary.similar_groups,
                    summary.elapsed_sec
                ));
            }
        }

        let mut p = progress.write().unwrap();
        p.stage = "done".into();
        p.stage_label = "全部扫描分析完成！".into();
        p.percent = 100.0;
        p.eta_sec = 0.0;
        p.elapsed_sec = t_start.elapsed().as_secs_f64();
        p.running = false;
        p.push_log("✅ 全部流程完成！大盘数据已自动更新。");
        Ok(())
    })();

    if let Err(ref e) = result {
        let mut p = progress.write().unwrap();
        p.stage = "error".into();
        p.stage_label = format!("出错：{e}");
        p.error = e.to_string();
        p.running = false;
        p.elapsed_sec = t_start.elapsed().as_secs_f64();
        p.push_log(format!("❌ 执行异常：{e}"));
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_png_disguised_with_fake_jpg_extension() {
        let tmp = std::env::temp_dir().join(format!(
            "picdiet_fake_jpg_{}.jpg",
            chrono::Local::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let img = RgbImage::from_pixel(16, 12, Rgb([42, 128, 220]));
        let mut buf = Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(img)
            .write_to(&mut buf, ImageFormat::Png)
            .unwrap();
        std::fs::write(&tmp, buf.into_inner()).unwrap();

        let decoded = open_image_by_content(&tmp.to_string_lossy())
            .expect("must decode PNG bytes even when extension is .jpg");
        assert_eq!(decoded.dimensions(), (16, 12));
        let _ = std::fs::remove_file(&tmp);
    }
}
