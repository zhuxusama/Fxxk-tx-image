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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use walkdir::WalkDir;

use crate::ai::VisionEngine;
use crate::config::{is_supported_ext, AppPaths, IMG_SIZE};
use crate::db::{open_db, quantize_vec_i8, set_meta};
use crate::dedup::run_deduplication;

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

/// Composite transparent RGBA onto white background AFTER optional downscaling (huge speedup on giant PNGs!)
pub fn to_white_rgb(img: &DynamicImage, max_side: Option<u32>) -> RgbImage {
    let resized_cow;
    let work: &DynamicImage = if let Some(ms) = max_side {
        let (w, h) = img.dimensions();
        if w > ms || h > ms {
            resized_cow = img.resize(ms, ms, FilterType::Triangle);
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
    thumb_bytes: Option<Vec<u8>>,
    corrupt: bool,
}

fn decode_one(item: &EnumItem, need_sha: bool, need_tensor: bool) -> DecodedItem {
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
                thumb_bytes: None,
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

    // Quick animated GIF check without decoding every frame
    let is_animated = if item.ext == ".gif" {
        if let Ok(dec) = image::codecs::gif::GifDecoder::new(Cursor::new(&raw)) {
            use image::AnimationDecoder;
            let mut frames = dec.into_frames();
            let f1 = frames.next();
            let f2 = frames.next();
            if f1.is_some() && f2.is_some() { 1 } else { 0 }
        } else {
            0
        }
    } else {
        0
    };

    let decoded = image::load_from_memory(&raw).or_else(|_| {
        // Retry using extension hint if magic sniff failed
        let fmt = ImageFormat::from_path(&item.path)?;
        image::load_from_memory_with_format(&raw, fmt)
    });

    match decoded {
        Ok(im) => {
            let (w, h) = im.dimensions();
            let rgb_work = to_white_rgb(&im, Some(320));
            let dhash = compute_dhash_hex(&rgb_work);
            let thumb_bytes = encode_jpeg_thumb(&rgb_work, 260, 76);

            let nchw = if need_tensor {
                let r224 = image::imageops::resize(&rgb_work, IMG_SIZE, IMG_SIZE, FilterType::Triangle);
                let plane = (IMG_SIZE * IMG_SIZE) as usize;
                let mut buf = vec![0.0f32; 3 * plane];
                for y in 0..IMG_SIZE {
                    for x in 0..IMG_SIZE {
                        let px = r224.get_pixel(x, y);
                        let idx = (y * IMG_SIZE + x) as usize;
                        buf[idx] = px[0] as f32 / 127.5 - 1.0;
                        buf[plane + idx] = px[1] as f32 / 127.5 - 1.0;
                        buf[2 * plane + idx] = px[2] as f32 / 127.5 - 1.0;
                    }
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
                thumb_bytes,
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
            thumb_bytes: None,
            corrupt: true,
        },
    }
}

pub fn run_scan_pipeline(
    paths: &AppPaths,
    target_dir: &Path,
    limit: Option<usize>,
    batch_size: usize,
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

            let mut todo: Vec<(&EnumItem, bool)> = Vec::new();
            let mut skipped = 0usize;
            for f in &files {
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
                    "单遍并行解码 + ONNX AI 打标 + 预生成缩略图中...".into()
                } else {
                    "单遍并行解码 + 预生成缩略图中（零模型模式）...".into()
                };
                p.skipped = skipped;
                p.total_todo = todo.len();
                p.push_log(format!(
                    "增量比对完成：已缓存跳过 {skipped} 张，本次需处理 {} 张（智能跳过 {sha_skipped_pct:.1}% 无碰撞 SHA-256）",
                    todo.len()
                ));
            }

            let t_proc = Instant::now();
            let need_tensor = vision.is_some();
            let bs = batch_size.clamp(16, 256);

            for (batch_idx, chunk) in todo.chunks(bs).enumerate() {
                if stop.load(Ordering::Relaxed) {
                    break;
                }

                // Parallel decode across all CPU cores via Rayon!
                let decoded: Vec<DecodedItem> = chunk
                    .par_iter()
                    .map(|(it, need_sha)| decode_one(it, *need_sha, need_tensor))
                    .collect();

                // Collect valid items for ONNX batch inference
                let mut valid_indices: Vec<usize> = Vec::with_capacity(decoded.len());
                let mut batch_tensor: Vec<f32> = Vec::new();
                if need_tensor {
                    batch_tensor.reserve(decoded.len() * 3 * (IMG_SIZE * IMG_SIZE) as usize);
                }
                let mut corrupt_inc = 0usize;

                for (idx, d) in decoded.iter().enumerate() {
                    if d.corrupt {
                        corrupt_inc += 1;
                    } else {
                        valid_indices.push(idx);
                        if let Some(ref t) = d.nchw {
                            batch_tensor.extend_from_slice(t);
                        }
                    }
                }

                let ai_out = if let (Some(ref eng), false) = (&vision, valid_indices.is_empty()) {
                    Some(eng.infer_batch(valid_indices.len(), batch_tensor)?)
                } else {
                    None
                };

                // Atomic SQLite batch commit + save pre-warmed JPEG thumbnails
                let scanned_at = now_unix();
                let tx = conn.transaction()?;
                for (v_pos, &d_idx) in valid_indices.iter().enumerate() {
                    let d = &decoded[d_idx];
                    let (top_cat, top_score, scores_json, emb_vec) = match &ai_out {
                        Some(list) => {
                            let (c, s, sj, ev) = &list[v_pos];
                            (Some(c.as_str()), *s as f64, Some(sj.as_str()), Some(ev))
                        }
                        None => (None, 0.0, None, None),
                    };

                    let img_id: i64 = tx.query_row(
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
                        tx.execute(
                            "INSERT OR REPLACE INTO embeddings(image_id, dim, vec) VALUES (?1, ?2, ?3)",
                            params![img_id, ev.len() as i64, q_bytes],
                        )?;
                    }

                    if let Some(ref tb) = d.thumb_bytes {
                        let tpath = thumb_cache_path(&paths.thumb_dir, img_id);
                        if !tpath.exists() {
                            if let Some(parent) = tpath.parent() {
                                let _ = std::fs::create_dir_all(parent);
                            }
                            let _ = std::fs::write(&tpath, tb);
                        }
                    }
                }

                for d in decoded.iter().filter(|d| d.corrupt) {
                    tx.execute(
                        "INSERT INTO images (
                            path, rel_path, ext, size_bytes, mtime, width, height,
                            is_animated, n_frames, sha256, status, scanned_at
                         ) VALUES (?1,?2,?3,?4,?5,0,0,0,1,?6,'corrupt',?7)
                         ON CONFLICT(path) DO UPDATE SET status='corrupt', scanned_at=excluded.scanned_at",
                        params![
                            d.path_str,
                            d.rel_path,
                            d.ext,
                            d.size_bytes as i64,
                            d.mtime,
                            d.sha256,
                            scanned_at
                        ],
                    )?;
                }
                tx.commit()?;

                let processed_now = ((batch_idx + 1) * bs).min(todo.len());
                let el = t_proc.elapsed().as_secs_f64().max(0.001);
                let ips = processed_now as f64 / el;
                let eta = (todo.len().saturating_sub(processed_now)) as f64 / ips.max(0.1);

                let mut p = progress.write().unwrap();
                p.processed = processed_now;
                p.corrupt += corrupt_inc;
                p.img_per_sec = (ips * 10.0).round() / 10.0;
                p.eta_sec = eta.round();
                p.elapsed_sec = t_start.elapsed().as_secs_f64();
                p.percent = if todo.is_empty() {
                    95.0
                } else {
                    ((processed_now as f64 / todo.len() as f64) * 95.0).min(95.0)
                };
                if batch_idx % 5 == 0 || processed_now >= todo.len() {
                    p.push_log(format!(
                        "进度：{processed_now}/{}（{:.1} 张/秒，预计剩余 {:.0}s）",
                        todo.len(),
                        ips,
                        eta
                    ));
                }
            }

            if stop.load(Ordering::Relaxed) {
                let mut p = progress.write().unwrap();
                p.stage = "cancelled".into();
                p.stage_label = "已优雅停止（进度已保存，下次可续扫）".into();
                p.running = false;
                p.push_log("收到停止指令，已完成批次已落盘。");
                return Ok(());
            }
        }

        if run_dedup_after && !stop.load(Ordering::Relaxed) {
            {
                let mut p = progress.write().unwrap();
                p.stage = "dedup".into();
                p.stage_label = "三级视觉去重 + 4×4 格子防换字校验中...".into();
                p.percent = 96.0;
                p.push_log("开始 Stage 3 三级去重分析...");
            }
            let summary = run_deduplication(&mut conn)?;
            {
                let mut p = progress.write().unwrap();
                p.dedup_summary = serde_json::to_value(&summary).unwrap_or_default();
                p.push_log(format!(
                    "去重完成：L1 精确 {} 组 | L2 严格同图 {} 组（同后缀可省 {:.2} MB）| L3 相似复核 {} 组（耗时 {:.2}s）",
                    summary.exact_groups,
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
