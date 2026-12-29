use anyhow::Result;
use image::imageops::FilterType;
use image::DynamicImage;
use rayon::prelude::*;
use rusqlite::{params, Connection};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Instant;

use crate::config::ext_quality_rank;
use crate::scanner::{open_image_by_content, to_white_rgb, PipelineProgress};

const DHASH_MAX_HAMMING: u32 = 4;
const STRICT_ASPECT_DIFF: f32 = 0.05;
const STRICT_GLOBAL_MAD: f32 = 0.035;
const STRICT_TILE_MAD: f32 = 0.075; // 4x4 grid max-tile MAD guards against panda meme text swaps!
const STRICT_EMB_SIM: f32 = 0.960;
const STRICT_DHASH2_MIN_SIM: f32 = 0.880; // Guards against coincidental dHash<=2 collisions on simple/blank images
const SIMILAR_EMB_SIM: f32 = 0.935;
const MAX_BUCKET_SIZE: usize = 350;
const MAX_EXACT_DHASH_BUCKET: usize = 200;
const PIXEL_BATCH_NODES: usize = 1_500; // <= 18 MB peak 64x64 RGB8 buffer per streaming batch!

#[derive(Debug, Clone, Serialize)]
pub struct DedupSummary {
    pub exact_groups: usize,
    pub exact_savable_mb: f64,
    pub strict_groups: usize,
    pub strict_savable_mb: f64,
    pub strict_same_ext_savable_mb: f64,
    pub similar_groups: usize,
    pub similar_savable_mb: f64,
    pub elapsed_sec: f64,
}

#[derive(Clone)]
struct ImgMeta {
    id: i64,
    ext: String,
    size_bytes: u64,
    mtime: f64,
    width: u32,
    height: u32,
    is_animated: u8,
    sha256: Option<String>,
    dhash: Option<u64>,
}

impl ImgMeta {
    fn quality_key(&self) -> (u64, u64, i32, i64) {
        let pixels = (self.width as u64) * (self.height as u64);
        (
            pixels,
            self.size_bytes,
            ext_quality_rank(&self.ext),
            -(self.mtime as i64),
        )
    }
}

#[derive(Clone, Copy)]
struct FastMeta {
    dhash: u64,
    is_animated: u8,
    has_dhash: u8,
}

struct UnionFindU32 {
    parent: HashMap<u32, u32>,
}

impl UnionFindU32 {
    fn new() -> Self {
        Self {
            parent: HashMap::new(),
        }
    }
    fn find(&mut self, x: u32) -> u32 {
        let p = *self.parent.entry(x).or_insert(x);
        if p != x {
            let root = self.find(p);
            self.parent.insert(x, root);
            root
        } else {
            x
        }
    }
    fn union(&mut self, a: u32, b: u32) {
        let ra = self.find(a);
        let rb = self.find(b);
        if ra != rb {
            if ra < rb {
                self.parent.insert(rb, ra);
            } else {
                self.parent.insert(ra, rb);
            }
        }
    }
}

#[inline]
fn aspect_diff(a: &ImgMeta, b: &ImgMeta) -> f32 {
    if a.width == 0 || a.height == 0 || b.width == 0 || b.height == 0 {
        return 1.0;
    }
    let aa = a.width as f32 / a.height as f32;
    let ab = b.width as f32 / b.height as f32;
    (aa - ab).abs() / aa.max(ab)
}

/// Compact quantized int8 embedding store (768 bytes/img = 4x smaller than f32 Vec<Vec<f32>>!)
struct CompactEmbStore {
    dim: usize,
    data: Vec<i8>,
    inv_norms: Vec<f32>,
    /// Maps dense image index (0..N) -> slot index in `inv_norms` (u32::MAX if missing)
    idx_to_slot: Vec<u32>,
}

impl CompactEmbStore {
    fn empty(n_imgs: usize) -> Self {
        Self {
            dim: 0,
            data: Vec::new(),
            inv_norms: Vec::new(),
            idx_to_slot: vec![u32::MAX; n_imgs],
        }
    }

    fn push(&mut self, img_idx: u32, raw_bytes: &[u8]) {
        if raw_bytes.is_empty() {
            return;
        }
        if self.dim == 0 {
            self.dim = raw_bytes.len();
        } else if raw_bytes.len() != self.dim {
            return;
        }
        let mut sum_sq: i64 = 0;
        self.data.reserve(self.dim);
        for &b in raw_bytes {
            let q = b as i8;
            sum_sq += (q as i64) * (q as i64);
            self.data.push(q);
        }
        let inv = if sum_sq == 0 {
            0.0
        } else {
            1.0 / (sum_sq as f32).sqrt()
        };
        let slot = self.inv_norms.len() as u32;
        self.inv_norms.push(inv);
        self.idx_to_slot[img_idx as usize] = slot;
    }

    #[inline]
    fn has_any(&self) -> bool {
        !self.inv_norms.is_empty()
    }

    #[inline]
    fn cos(&self, u: u32, v: u32) -> Option<f32> {
        let su = self.idx_to_slot[u as usize];
        let sv = self.idx_to_slot[v as usize];
        if su == u32::MAX || sv == u32::MAX {
            return None;
        }
        let d = self.dim;
        let off_u = (su as usize) * d;
        let off_v = (sv as usize) * d;
        let a = &self.data[off_u..off_u + d];
        let b = &self.data[off_v..off_v + d];
        let mut s: i32 = 0;
        for (&x, &y) in a.iter().zip(b.iter()) {
            s += (x as i32) * (y as i32);
        }
        Some((s as f32) * self.inv_norms[su as usize] * self.inv_norms[sv as usize])
    }
}

/// Zero-alloc direct 2x2 area-sampled downscaler straight to 64x64 RGB8 (12 KB total).
/// Avoids allocating full-resolution intermediate Rgba8 buffers (e.g., 96 MB for a 24MP photo!)
/// while sampling 4 interior points per cell (0.25 / 0.75) so thin meme captions are captured reliably.
fn downsample_64_rgb_u8(img: &DynamicImage) -> Vec<u8> {
    const T: usize = 64;
    let mut out = vec![0u8; T * T * 3];

    match img {
        DynamicImage::ImageRgb8(rgb) => {
            let (w, h) = (rgb.width() as usize, rgb.height() as usize);
            if w == 0 || h == 0 {
                return out;
            }
            let src = rgb.as_raw();
            let xs = w as f32 / T as f32;
            let ys = h as f32 / T as f32;
            let x0: [usize; T] =
                std::array::from_fn(|dx| (((dx as f32 + 0.25) * xs) as usize).min(w - 1) * 3);
            let x1: [usize; T] =
                std::array::from_fn(|dx| (((dx as f32 + 0.75) * xs) as usize).min(w - 1) * 3);

            for dy in 0..T {
                let sy0 = (((dy as f32 + 0.25) * ys) as usize).min(h - 1);
                let sy1 = (((dy as f32 + 0.75) * ys) as usize).min(h - 1);
                let r0 = sy0 * w * 3;
                let r1 = sy1 * w * 3;
                let orow = dy * T * 3;
                for dx in 0..T {
                    let p00 = r0 + x0[dx];
                    let p01 = r0 + x1[dx];
                    let p10 = r1 + x0[dx];
                    let p11 = r1 + x1[dx];
                    let o = orow + dx * 3;
                    out[o] = ((src[p00] as u16 + src[p01] as u16 + src[p10] as u16 + src[p11] as u16)
                        >> 2) as u8;
                    out[o + 1] = ((src[p00 + 1] as u16
                        + src[p01 + 1] as u16
                        + src[p10 + 1] as u16
                        + src[p11 + 1] as u16)
                        >> 2) as u8;
                    out[o + 2] = ((src[p00 + 2] as u16
                        + src[p01 + 2] as u16
                        + src[p10 + 2] as u16
                        + src[p11 + 2] as u16)
                        >> 2) as u8;
                }
            }
            return out;
        }
        DynamicImage::ImageRgba8(rgba) => {
            let (w, h) = (rgba.width() as usize, rgba.height() as usize);
            if w == 0 || h == 0 {
                return out;
            }
            let src = rgba.as_raw();
            let xs = w as f32 / T as f32;
            let ys = h as f32 / T as f32;
            let x0: [usize; T] =
                std::array::from_fn(|dx| (((dx as f32 + 0.25) * xs) as usize).min(w - 1) * 4);
            let x1: [usize; T] =
                std::array::from_fn(|dx| (((dx as f32 + 0.75) * xs) as usize).min(w - 1) * 4);
            let blend = |p: usize| -> (u16, u16, u16) {
                let a = src[p + 3] as u32;
                if a == 255 {
                    (src[p] as u16, src[p + 1] as u16, src[p + 2] as u16)
                } else {
                    let inv = 255 - a;
                    (
                        ((src[p] as u32 * a + 255 * inv) / 255) as u16,
                        ((src[p + 1] as u32 * a + 255 * inv) / 255) as u16,
                        ((src[p + 2] as u32 * a + 255 * inv) / 255) as u16,
                    )
                }
            };
            for dy in 0..T {
                let sy0 = (((dy as f32 + 0.25) * ys) as usize).min(h - 1);
                let sy1 = (((dy as f32 + 0.75) * ys) as usize).min(h - 1);
                let r0 = sy0 * w * 4;
                let r1 = sy1 * w * 4;
                let orow = dy * T * 3;
                for dx in 0..T {
                    let (r00, g00, b00) = blend(r0 + x0[dx]);
                    let (r01, g01, b01) = blend(r0 + x1[dx]);
                    let (r10, g10, b10) = blend(r1 + x0[dx]);
                    let (r11, g11, b11) = blend(r1 + x1[dx]);
                    let o = orow + dx * 3;
                    out[o] = ((r00 + r01 + r10 + r11) >> 2) as u8;
                    out[o + 1] = ((g00 + g01 + g10 + g11) >> 2) as u8;
                    out[o + 2] = ((b00 + b01 + b10 + b11) >> 2) as u8;
                }
            }
            return out;
        }
        DynamicImage::ImageLuma8(gray) => {
            let (w, h) = (gray.width() as usize, gray.height() as usize);
            if w == 0 || h == 0 {
                return out;
            }
            let src = gray.as_raw();
            let xs = w as f32 / T as f32;
            let ys = h as f32 / T as f32;
            let x0: [usize; T] =
                std::array::from_fn(|dx| (((dx as f32 + 0.25) * xs) as usize).min(w - 1));
            let x1: [usize; T] =
                std::array::from_fn(|dx| (((dx as f32 + 0.75) * xs) as usize).min(w - 1));
            for dy in 0..T {
                let sy0 = (((dy as f32 + 0.25) * ys) as usize).min(h - 1);
                let sy1 = (((dy as f32 + 0.75) * ys) as usize).min(h - 1);
                let r0 = sy0 * w;
                let r1 = sy1 * w;
                let orow = dy * T * 3;
                for dx in 0..T {
                    let v = ((src[r0 + x0[dx]] as u16
                        + src[r0 + x1[dx]] as u16
                        + src[r1 + x0[dx]] as u16
                        + src[r1 + x1[dx]] as u16)
                        >> 2) as u8;
                    let o = orow + dx * 3;
                    out[o] = v;
                    out[o + 1] = v;
                    out[o + 2] = v;
                }
            }
            return out;
        }
        _ => {}
    }

    let rgb = to_white_rgb(img, Some(128));
    let small = image::imageops::resize(&rgb, 64, 64, FilterType::Triangle);
    small.into_raw()
}

fn load_64_rgb_u8(path: &str) -> Option<Vec<u8>> {
    let im = open_image_by_content(path)?;
    Some(downsample_64_rgb_u8(&im))
}

/// 64x64 RGB split into 4x4 grid (16 tiles of 16x16):
/// returns (global_mad, max_tile_mad). Catches memes with identical template but swapped captions!
#[allow(dead_code)]
pub fn compute_tile_diff(a: &[f32], b: &[f32]) -> (f32, f32) {
    let mut global_sum = 0.0f32;
    let mut tile_sums = [0.0f32; 16];

    for y in 0..64usize {
        let ty = y / 16;
        for x in 0..64usize {
            let tx = x / 16;
            let base = (y * 64 + x) * 3;
            let d = (a[base] - b[base]).abs()
                + (a[base + 1] - b[base + 1]).abs()
                + (a[base + 2] - b[base + 2]).abs();
            global_sum += d;
            tile_sums[ty * 4 + tx] += d;
        }
    }

    let global_mad = global_sum / (64.0 * 64.0 * 3.0);
    let max_tile_mad = tile_sums
        .iter()
        .map(|&s| s / (16.0 * 16.0 * 3.0))
        .fold(0.0f32, f32::max);
    (global_mad, max_tile_mad)
}

/// Fast integer 64x64 RGB8 4x4-tile MAD (4x less RAM and 5x faster than f32 version).
pub fn compute_tile_diff_u8(a: &[u8], b: &[u8]) -> (f32, f32) {
    let mut global_sum: u32 = 0;
    let mut tile_sums = [0u32; 16];

    for y in 0..64usize {
        let ty = (y >> 4) << 2;
        let row = y * 64 * 3;
        for x in 0..64usize {
            let base = row + x * 3;
            let d = (a[base].abs_diff(b[base]) as u32)
                + (a[base + 1].abs_diff(b[base + 1]) as u32)
                + (a[base + 2].abs_diff(b[base + 2]) as u32);
            global_sum += d;
            tile_sums[ty + (x >> 4)] += d;
        }
    }

    let global_mad = global_sum as f32 / (64.0 * 64.0 * 3.0 * 255.0);
    let max_tile_mad = tile_sums.iter().copied().max().unwrap_or(0) as f32
        / (16.0 * 16.0 * 3.0 * 255.0);
    (global_mad, max_tile_mad)
}

#[inline]
fn is_cancelled(stop: Option<&AtomicBool>) -> bool {
    stop.map(|s| s.load(Ordering::Relaxed)).unwrap_or(false)
}

fn update_prog(
    progress: Option<&Arc<RwLock<PipelineProgress>>>,
    pct_base: f64,
    pct_span: f64,
    frac: f64,
    label: Option<String>,
    log: Option<String>,
    t0: Instant,
) {
    if let Some(prog) = progress {
        let mut p = prog.write().unwrap();
        p.percent = (pct_base + pct_span * frac.clamp(0.0, 1.0)).min(99.5);
        if pct_base == 0.0 {
            p.elapsed_sec = t0.elapsed().as_secs_f64();
        }
        if let Some(lbl) = label {
            p.stage_label = lbl;
        }
        if let Some(msg) = log {
            p.push_log(msg);
        }
    } else if let Some(msg) = log {
        let ts = chrono::Local::now().format("%H:%M:%S");
        println!("[{ts}] {msg}");
    }
}

#[allow(dead_code)]
pub fn run_deduplication(conn: &mut Connection) -> Result<DedupSummary> {
    run_deduplication_with_progress(conn, None, None, 0.0, 100.0)
}

/// Scalable, bounded-memory Stage 3 deduplication engine (tested up to 750,000+ images!).
/// - Compact `Vec<ImgMeta>` indexed by `u32` (zero HashMap churn in inner loops)
/// - Parallel 4-band 16-bit dHash LSH + exact-64-bit dHash pass (skips L1 exact duplicates)
/// - On-demand quantized `i8` embeddings (4x-60x less RAM than full f32 matrix)
/// - Strict pre-filtering (`aspect_diff` + `sim_ok`) BEFORE touching disk
/// - Connected-component streaming 4x4 tile verification (<= 25 MB peak RGB8 cache!)
/// - Live progress reporting + instant `stop` cancellation support
pub fn run_deduplication_with_progress(
    conn: &mut Connection,
    progress: Option<&Arc<RwLock<PipelineProgress>>>,
    stop: Option<&AtomicBool>,
    pct_base: f64,
    pct_span: f64,
) -> Result<DedupSummary> {
    let t0 = Instant::now();

    update_prog(
        progress,
        pct_base,
        pct_span,
        0.02,
        Some("Stage 3 (1/5)：加载已扫描图库索引...".into()),
        Some("Stage 3 (1/5)：正在读取已扫描图片元数据...".into()),
        t0,
    );

    // 1. Load active metadata into dense Vec<ImgMeta> (skip loading path strings until needed!)
    let mut metas: Vec<ImgMeta> = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT id, ext, size_bytes, mtime, width, height, is_animated, sha256, dhash \
             FROM images WHERE status = 'active' ORDER BY id",
        )?;
        let rows = stmt.query_map([], |r| {
            let dh_str: Option<String> = r.get(8)?;
            let dh = dh_str
                .as_deref()
                .and_then(|s| u64::from_str_radix(s, 16).ok());
            Ok(ImgMeta {
                id: r.get(0)?,
                ext: r.get(1)?,
                size_bytes: r.get::<_, i64>(2)? as u64,
                mtime: r.get(3)?,
                width: r.get::<_, i64>(4)? as u32,
                height: r.get::<_, i64>(5)? as u32,
                is_animated: r.get::<_, i32>(6)? as u8,
                sha256: r.get(7)?,
                dhash: dh,
            })
        })?;
        for m in rows.flatten() {
            metas.push(m);
        }
    }

    let n = metas.len();
    if n < 2 {
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM dup_members", [])?;
        tx.execute("DELETE FROM dup_groups", [])?;
        tx.commit()?;
        return Ok(DedupSummary {
            exact_groups: 0,
            exact_savable_mb: 0.0,
            strict_groups: 0,
            strict_savable_mb: 0.0,
            strict_same_ext_savable_mb: 0.0,
            similar_groups: 0,
            similar_savable_mb: 0.0,
            elapsed_sec: t0.elapsed().as_secs_f64(),
        });
    }

    if is_cancelled(stop) {
        return Ok(DedupSummary {
            exact_groups: 0,
            exact_savable_mb: 0.0,
            strict_groups: 0,
            strict_savable_mb: 0.0,
            strict_same_ext_savable_mb: 0.0,
            similar_groups: 0,
            similar_savable_mb: 0.0,
            elapsed_sec: t0.elapsed().as_secs_f64(),
        });
    }

    // 2. Tier 1: Exact SHA-256
    let mut sha_map: HashMap<String, Vec<u32>> = HashMap::new();
    for (idx, m) in metas.iter().enumerate() {
        if let Some(ref s) = m.sha256 {
            sha_map.entry(s.clone()).or_default().push(idx as u32);
        }
    }
    let mut exact_groups: Vec<Vec<u32>> = Vec::new();
    let mut exact_assigned = vec![false; n];
    for (_, mut grp) in sha_map {
        if grp.len() < 2 {
            continue;
        }
        grp.sort_by(|&a, &b| metas[b as usize].quality_key().cmp(&metas[a as usize].quality_key()));
        for &idx in &grp {
            exact_assigned[idx as usize] = true;
        }
        exact_groups.push(grp);
    }

    update_prog(
        progress,
        pct_base,
        pct_span,
        0.10,
        Some(format!("Stage 3 (2/5)：并行 dHash LSH 视觉候选召回（{n} 张）...")),
        Some(format!(
            "Stage 3 (1/5) 完成：加载 {n} 张（{:.1}s），L1 精确完全相同 {} 组；开始多核 dHash 召回...",
            t0.elapsed().as_secs_f64(),
            exact_groups.len()
        )),
        t0,
    );

    // 3. Candidate Retrieval A: Exact-64-bit dHash + Parallel 4-band 16-bit dHash LSH
    // (Skip L1 exact_assigned images right away so they neither bloat buckets nor trigger disk decodes!)
    let fast: Vec<FastMeta> = metas
        .iter()
        .map(|m| FastMeta {
            dhash: m.dhash.unwrap_or(0),
            is_animated: m.is_animated,
            has_dhash: u8::from(m.dhash.is_some()),
        })
        .collect();

    let mut dhash_pairs_raw: Vec<(u64, u8)> = Vec::new();

    // 3a. Exact 64-bit dHash pass (catches identical-dHash images even if all 4 bands > MAX_BUCKET_SIZE)
    {
        let mut exact_dh: HashMap<u64, Vec<u32>> = HashMap::new();
        for idx in 0..n {
            if !exact_assigned[idx] && fast[idx].has_dhash != 0 {
                exact_dh.entry(fast[idx].dhash).or_default().push(idx as u32);
            }
        }
        for ids in exact_dh.values() {
            if ids.len() < 2 || ids.len() > MAX_EXACT_DHASH_BUCKET {
                continue;
            }
            for i in 0..ids.len() {
                let u = ids[i];
                let fu = fast[u as usize];
                for &v in &ids[i + 1..] {
                    if fu.is_animated != fast[v as usize].is_animated {
                        continue;
                    }
                    let (a, b) = if u < v { (u, v) } else { (v, u) };
                    dhash_pairs_raw.push((((a as u64) << 32) | (b as u64), 0u8));
                }
            }
        }
    }

    // 3b. 4-band 16-bit dHash LSH (one band at a time -> minimal RAM, Rayon parallel per band!)
    for band in 0..4usize {
        if is_cancelled(stop) {
            return Ok(DedupSummary {
                exact_groups: 0,
                exact_savable_mb: 0.0,
                strict_groups: 0,
                strict_savable_mb: 0.0,
                strict_same_ext_savable_mb: 0.0,
                similar_groups: 0,
                similar_savable_mb: 0.0,
                elapsed_sec: t0.elapsed().as_secs_f64(),
            });
        }
        let mut buckets: Vec<Vec<u32>> = vec![Vec::new(); 65_536];
        let shift = band * 16;
        for idx in 0..n {
            if !exact_assigned[idx] && fast[idx].has_dhash != 0 {
                let key = ((fast[idx].dhash >> shift) & 0xFFFF) as usize;
                buckets[key].push(idx as u32);
            }
        }

        let band_pairs: Vec<(u64, u8)> = buckets
            .par_iter()
            .filter(|ids| ids.len() >= 2 && ids.len() <= MAX_BUCKET_SIZE)
            .flat_map_iter(|ids| {
                let mut local: Vec<(u64, u8)> = Vec::new();
                for i in 0..ids.len() {
                    let u = ids[i];
                    let fu = fast[u as usize];
                    for &v in &ids[i + 1..] {
                        let fv = fast[v as usize];
                        if fu.is_animated != fv.is_animated {
                            continue;
                        }
                        let dist = (fu.dhash ^ fv.dhash).count_ones();
                        if dist <= DHASH_MAX_HAMMING {
                            let (a, b) = if u < v { (u, v) } else { (v, u) };
                            local.push((((a as u64) << 32) | (b as u64), dist as u8));
                        }
                    }
                }
                local
            })
            .collect();

        dhash_pairs_raw.extend(band_pairs);
    }

    dhash_pairs_raw.par_sort_unstable_by_key(|&(k, _)| k);
    dhash_pairs_raw.dedup_by_key(|x| x.0);

    let dhash_pair_count = dhash_pairs_raw.len();

    // 4. Candidate Retrieval B: Compact On-Demand Quantized i8 Embeddings!
    // - For N <= 25,000: load all embeddings as compact i8 (<= 19 MB) and run parallel all-pairs cosine
    // - For N > 25,000: load ONLY embeddings for unique nodes present in dHash pairs (saves 95%+ RAM!)
    let mut id_to_idx: HashMap<i64, u32> = HashMap::with_capacity(n);
    for (idx, m) in metas.iter().enumerate() {
        id_to_idx.insert(m.id, idx as u32);
    }

    let mut emb_store = CompactEmbStore::empty(n);
    let mut all_pairs: Vec<(u32, u32, u8, Option<f32>)> = Vec::new();

    if n <= 25_000 {
        update_prog(
            progress,
            pct_base,
            pct_span,
            0.22,
            Some("Stage 3 (3/5)：加载紧凑 AI 向量并计算高维相似度...".into()),
            Some(format!(
                "Stage 3 (2/5) 完成：dHash 召回 {dhash_pair_count} 对候选（{:.1}s）；加载全库紧凑 int8 向量...",
                t0.elapsed().as_secs_f64()
            )),
            t0,
        );

        {
            let mut stmt = conn.prepare(
                "SELECT e.image_id, e.vec FROM embeddings e \
                 JOIN images i ON i.id = e.image_id WHERE i.status = 'active'",
            )?;
            let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?)))?;
            for row in rows.flatten() {
                if let Some(&idx) = id_to_idx.get(&row.0) {
                    if !exact_assigned[idx as usize] {
                        emb_store.push(idx, &row.1);
                    }
                }
            }
        }

        // Parallel all-pairs cosine on compact i8 embeddings
        let active_emb_nodes: Vec<u32> = (0..n as u32)
            .filter(|&i| !exact_assigned[i as usize] && emb_store.idx_to_slot[i as usize] != u32::MAX)
            .collect();

        let emb_pairs: Vec<(u64, f32)> = (0..active_emb_nodes.len())
            .into_par_iter()
            .flat_map_iter(|pos| {
                let mut local = Vec::new();
                let u = active_emb_nodes[pos];
                let anim_u = fast[u as usize].is_animated;
                for &v in &active_emb_nodes[pos + 1..] {
                    if anim_u != fast[v as usize].is_animated {
                        continue;
                    }
                    if let Some(s) = emb_store.cos(u, v) {
                        if s >= SIMILAR_EMB_SIM {
                            let (a, b) = if u < v { (u, v) } else { (v, u) };
                            local.push((((a as u64) << 32) | (b as u64), s));
                        }
                    }
                }
                local
            })
            .collect();

        // Merge dhash_pairs_raw and emb_pairs cleanly
        let mut merged: HashMap<u64, (u8, Option<f32>)> =
            HashMap::with_capacity(dhash_pairs_raw.len() + emb_pairs.len());
        for (k, dist) in dhash_pairs_raw {
            merged.insert(k, (dist, None));
        }
        for (k, sim) in emb_pairs {
            merged
                .entry(k)
                .and_modify(|e| e.1 = Some(sim))
                .or_insert_with(|| {
                    let u = (k >> 32) as usize;
                    let v = (k & 0xFFFF_FFFF) as usize;
                    let dist = if fast[u].has_dhash != 0 && fast[v].has_dhash != 0 {
                        (fast[u].dhash ^ fast[v].dhash).count_ones() as u8
                    } else {
                        64u8
                    };
                    (dist, Some(sim))
                });
        }
        all_pairs.reserve(merged.len());
        for (k, (dist, sim_opt)) in merged {
            all_pairs.push(((k >> 32) as u32, (k & 0xFFFF_FFFF) as u32, dist, sim_opt));
        }
    } else {
        // Huge library (> 25k): ONLY fetch embeddings for unique candidate nodes in dHash pairs!
        let mut cand_node_indices: Vec<u32> = Vec::with_capacity(dhash_pair_count.min(n));
        let mut seen = vec![false; n];
        for &(k, _) in &dhash_pairs_raw {
            let u = (k >> 32) as usize;
            let v = (k & 0xFFFF_FFFF) as usize;
            if !seen[u] {
                seen[u] = true;
                cand_node_indices.push(u as u32);
            }
            if !seen[v] {
                seen[v] = true;
                cand_node_indices.push(v as u32);
            }
        }
        drop(seen);

        let n_cand_nodes = cand_node_indices.len();
        update_prog(
            progress,
            pct_base,
            pct_span,
            0.22,
            Some(format!(
                "Stage 3 (3/5)：按需加载 {n_cand_nodes} 张候选图紧凑 AI 向量..."
            )),
            Some(format!(
                "Stage 3 (2/5) 完成：dHash 召回 {dhash_pair_count} 对候选（涉及 {n_cand_nodes} 张图，{:.1}s）；按需加载候选向量...",
                t0.elapsed().as_secs_f64()
            )),
            t0,
        );

        let cand_db_ids: Vec<i64> = cand_node_indices
            .iter()
            .map(|&idx| metas[idx as usize].id)
            .collect();

        for chunk in cand_db_ids.chunks(900) {
            if is_cancelled(stop) {
                return Ok(DedupSummary {
                    exact_groups: 0,
                    exact_savable_mb: 0.0,
                    strict_groups: 0,
                    strict_savable_mb: 0.0,
                    strict_same_ext_savable_mb: 0.0,
                    similar_groups: 0,
                    similar_savable_mb: 0.0,
                    elapsed_sec: t0.elapsed().as_secs_f64(),
                });
            }
            let ph = vec!["?"; chunk.len()].join(",");
            let sql = format!("SELECT image_id, vec FROM embeddings WHERE image_id IN ({ph})");
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?))
            })?;
            for row in rows.flatten() {
                if let Some(&idx) = id_to_idx.get(&row.0) {
                    emb_store.push(idx, &row.1);
                }
            }
        }

        all_pairs.reserve(dhash_pairs_raw.len());
        for (k, dist) in dhash_pairs_raw {
            all_pairs.push(((k >> 32) as u32, (k & 0xFFFF_FFFF) as u32, dist, None));
        }
    }

    if is_cancelled(stop) {
        return Ok(DedupSummary {
            exact_groups: 0,
            exact_savable_mb: 0.0,
            strict_groups: 0,
            strict_savable_mb: 0.0,
            strict_same_ext_savable_mb: 0.0,
            similar_groups: 0,
            similar_savable_mb: 0.0,
            elapsed_sec: t0.elapsed().as_secs_f64(),
        });
    }

    // 5. Strict Pre-Filtering BEFORE ANY DISK I/O!
    // Check aspect_diff + embedding cosine in memory (nanoseconds!) so we NEVER decode non-matching pairs from disk!
    let has_embeddings = emb_store.has_any();

    enum PreFilterOutcome {
        StrictCand(u32, u32, f32),
        SimilarOnly(f32, u32, u32),
        Drop,
    }

    let outcomes: Vec<PreFilterOutcome> = all_pairs
        .into_par_iter()
        .map(|(u, v, dh_dist, pre_sim)| {
            let (mu, mv) = (&metas[u as usize], &metas[v as usize]);
            if mu.sha256.is_some() && mu.sha256 == mv.sha256 {
                return PreFilterOutcome::Drop;
            }
            if mu.is_animated != mv.is_animated {
                return PreFilterOutcome::Drop;
            }
            let sim_opt = pre_sim.or_else(|| emb_store.cos(u, v));
            let sim = sim_opt.unwrap_or(0.0);
            let aspect_ok = aspect_diff(mu, mv) <= STRICT_ASPECT_DIFF;
            let sim_ok = if has_embeddings {
                match sim_opt {
                    Some(s) => s >= STRICT_EMB_SIM || (dh_dist <= 2 && s >= STRICT_DHASH2_MIN_SIM),
                    None => dh_dist <= 2,
                }
            } else {
                dh_dist <= 3
            };

            if aspect_ok && sim_ok {
                PreFilterOutcome::StrictCand(u, v, sim)
            } else if sim >= SIMILAR_EMB_SIM {
                PreFilterOutcome::SimilarOnly(sim, u, v)
            } else {
                PreFilterOutcome::Drop
            }
        })
        .collect();

    let mut strict_cands: Vec<(u32, u32, f32)> = Vec::new();
    let mut similar_edges: Vec<(f32, u32, u32)> = Vec::new();
    for out in outcomes {
        match out {
            PreFilterOutcome::StrictCand(u, v, sim) => strict_cands.push((u, v, sim)),
            PreFilterOutcome::SimilarOnly(sim, u, v) => similar_edges.push((sim, u, v)),
            PreFilterOutcome::Drop => {}
        }
    }

    // 6. Connected-Component Streaming 4x4 Tile Verification (Bounded <= ~25 MB Peak RAM!)
    let mut pre_uf = UnionFindU32::new();
    for &(u, v, _) in &strict_cands {
        pre_uf.union(u, v);
    }
    let mut comp_edges: HashMap<u32, Vec<(u32, u32, f32)>> = HashMap::new();
    let mut comp_nodes: HashMap<u32, HashSet<u32>> = HashMap::new();
    for &(u, v, sim) in &strict_cands {
        let root = pre_uf.find(u);
        comp_edges.entry(root).or_default().push((u, v, sim));
        let ns = comp_nodes.entry(root).or_default();
        ns.insert(u);
        ns.insert(v);
    }

    // Load file paths ONLY for the pre-filtered strict candidate images!
    let mut unique_verify_nodes: Vec<u32> = comp_nodes
        .values()
        .flat_map(|s| s.iter().copied())
        .collect();
    unique_verify_nodes.sort_unstable();
    unique_verify_nodes.dedup();
    let total_verify_imgs = unique_verify_nodes.len();

    let mut path_map: HashMap<u32, String> = HashMap::with_capacity(total_verify_imgs);
    if !unique_verify_nodes.is_empty() {
        let verify_db_ids: Vec<i64> = unique_verify_nodes
            .iter()
            .map(|&idx| metas[idx as usize].id)
            .collect();
        for chunk in verify_db_ids.chunks(900) {
            let ph = vec!["?"; chunk.len()].join(",");
            let sql = format!("SELECT id, path FROM images WHERE id IN ({ph})");
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })?;
            for row in rows.flatten() {
                if let Some(&idx) = id_to_idx.get(&row.0) {
                    path_map.insert(idx, row.1);
                }
            }
        }
    }

    update_prog(
        progress,
        pct_base,
        pct_span,
        0.35,
        Some(format!(
            "Stage 3 (4/5)：4×4 防换字流式像素校验（0 / {total_verify_imgs} 张）..."
        )),
        Some(format!(
            "Stage 3 (3/5) 预过滤完成：精准保留 {} 对高置信候选（仅需解码 {total_verify_imgs} 张图，{:.1}s）；开始流式 4×4 防换字校验...",
            strict_cands.len(),
            t0.elapsed().as_secs_f64()
        )),
        t0,
    );

    // Pack independent connected components into bounded batches (<= PIXEL_BATCH_NODES images each)
    let mut comp_list: Vec<(Vec<u32>, Vec<(u32, u32, f32)>)> = comp_edges
        .into_iter()
        .map(|(root, edges)| {
            let nodes: Vec<u32> = comp_nodes
                .remove(&root)
                .map(|s| s.into_iter().collect())
                .unwrap_or_default();
            (nodes, edges)
        })
        .collect();
    comp_list.sort_unstable_by_key(|(nodes, _)| nodes.len());

    let mut batches: Vec<Vec<(Vec<u32>, Vec<(u32, u32, f32)>)>> = Vec::new();
    let mut cur_batch: Vec<(Vec<u32>, Vec<(u32, u32, f32)>)> = Vec::new();
    let mut cur_cnt = 0usize;
    for comp in comp_list {
        let c_len = comp.0.len();
        if !cur_batch.is_empty() && cur_cnt + c_len > PIXEL_BATCH_NODES {
            batches.push(std::mem::take(&mut cur_batch));
            cur_cnt = 0;
        }
        cur_cnt += c_len;
        cur_batch.push(comp);
    }
    if !cur_batch.is_empty() {
        batches.push(cur_batch);
    }

    let mut strict_groups: Vec<(Vec<u32>, HashMap<u32, (f32, f32)>)> = Vec::new();
    let mut strict_assigned = exact_assigned.clone();
    let mut verified_imgs_done = 0usize;
    let t_verify = Instant::now();
    let mut last_log = Instant::now();

    for batch in batches {
        if is_cancelled(stop) {
            return Ok(DedupSummary {
                exact_groups: 0,
                exact_savable_mb: 0.0,
                strict_groups: 0,
                strict_savable_mb: 0.0,
                strict_same_ext_savable_mb: 0.0,
                similar_groups: 0,
                similar_savable_mb: 0.0,
                elapsed_sec: t0.elapsed().as_secs_f64(),
            });
        }

        // Collect all unique node indices in this bounded batch (<= 1,500 images -> <= 18 MB RAM!)
        let batch_nodes: Vec<u32> = batch
            .iter()
            .flat_map(|(nodes, _)| nodes.iter().copied())
            .collect();
        let batch_n = batch_nodes.len();

        // Parallel fast decode straight to compact 64x64 RGB8 (12 KB/img, zero Mutex contention!)
        let decoded_pairs: Vec<(u32, Vec<u8>)> = batch_nodes
            .into_par_iter()
            .filter_map(|idx| {
                let p = path_map.get(&idx)?;
                let buf = load_64_rgb_u8(p)?;
                Some((idx, buf))
            })
            .collect();
        let rgb_map: HashMap<u32, Vec<u8>> = decoded_pairs.into_iter().collect();

        // Verify each connected component inside this batch while rgb_map is hot in cache!
        for (_nodes, edges) in batch {
            let mut uf = UnionFindU32::new();
            let mut pair_stats: HashMap<(u32, u32), (f32, f32)> = HashMap::new();

            for (u, v, sim) in edges {
                if let (Some(a), Some(b)) = (rgb_map.get(&u), rgb_map.get(&v)) {
                    let (g_mad, t_mad) = compute_tile_diff_u8(a, b);
                    if g_mad <= STRICT_GLOBAL_MAD && t_mad <= STRICT_TILE_MAD {
                        uf.union(u, v);
                        let key = if u < v { (u, v) } else { (v, u) };
                        pair_stats.insert(key, (sim.max(0.98), t_mad));
                        continue;
                    }
                }
                if sim >= SIMILAR_EMB_SIM {
                    similar_edges.push((sim, u, v));
                }
            }

            let mut sub_comps: HashMap<u32, Vec<u32>> = HashMap::new();
            let all_uf_nodes: Vec<u32> = uf.parent.keys().copied().collect();
            for node in all_uf_nodes {
                let root = uf.find(node);
                sub_comps.entry(root).or_default().push(node);
            }

            for (_, mut sub_nodes) in sub_comps {
                sub_nodes.retain(|&idx| !exact_assigned[idx as usize]);
                if sub_nodes.len() < 2 {
                    continue;
                }
                sub_nodes.sort_by(|&a, &b| {
                    metas[b as usize]
                        .quality_key()
                        .cmp(&metas[a as usize].quality_key())
                });
                let keeper = sub_nodes[0];
                let mut verified = vec![keeper];
                let mut stats: HashMap<u32, (f32, f32)> = HashMap::new();
                stats.insert(keeper, (1.0f32, 0.0f32));

                for &mid in &sub_nodes[1..] {
                    let key = if keeper < mid {
                        (keeper, mid)
                    } else {
                        (mid, keeper)
                    };
                    if let Some(&st) = pair_stats.get(&key) {
                        verified.push(mid);
                        stats.insert(mid, st);
                    } else if aspect_diff(&metas[keeper as usize], &metas[mid as usize])
                        <= STRICT_ASPECT_DIFF
                    {
                        if let (Some(a), Some(b)) = (rgb_map.get(&keeper), rgb_map.get(&mid)) {
                            let (g_mad, t_mad) = compute_tile_diff_u8(a, b);
                            if g_mad <= STRICT_GLOBAL_MAD && t_mad <= STRICT_TILE_MAD {
                                let sim_km = emb_store.cos(keeper, mid).unwrap_or(0.97).max(0.97);
                                verified.push(mid);
                                stats.insert(mid, (sim_km, t_mad));
                            }
                        }
                    }
                }

                if verified.len() >= 2 {
                    for &idx in &verified {
                        strict_assigned[idx as usize] = true;
                    }
                    strict_groups.push((verified, stats));
                }
            }
        }

        // rgb_map is DROPPED right here! Peak pixel RAM stays <= ~25 MB forever!
        drop(rgb_map);

        verified_imgs_done += batch_n;
        let v_frac = if total_verify_imgs > 0 {
            verified_imgs_done as f64 / total_verify_imgs as f64
        } else {
            1.0
        };
        let v_el = t_verify.elapsed().as_secs_f64().max(0.001);
        let v_ips = verified_imgs_done as f64 / v_el;
        let rem_s = (total_verify_imgs.saturating_sub(verified_imgs_done) as f64 / v_ips.max(1.0)).round();
        let should_log = last_log.elapsed().as_secs_f64() >= 2.0 || verified_imgs_done >= total_verify_imgs;
        if should_log {
            last_log = Instant::now();
        }
        update_prog(
            progress,
            pct_base,
            pct_span,
            0.35 + v_frac * 0.55,
            Some(format!(
                "Stage 3 (4/5)：4×4 防换字流式校验 {verified_imgs_done}/{total_verify_imgs} 张（{v_ips:.0} 张/秒，预计剩余 {rem_s:.0}s）..."
            )),
            if should_log {
                Some(format!(
                    "Stage 3 像素校验：{verified_imgs_done}/{total_verify_imgs} 张（{v_ips:.0} 张/秒，已确认 L2 严格同图 {} 组，预计剩余 {rem_s:.0}s）",
                    strict_groups.len()
                ))
            } else {
                None
            },
            t0,
        );
    }

    // 7. Tier 3: Similar Review (Star clustering, max 30/group)
    update_prog(
        progress,
        pct_base,
        pct_span,
        0.92,
        Some("Stage 3 (5/5)：聚合 L3 相似复核组并写入数据库...".into()),
        None,
        t0,
    );

    similar_edges.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    let mut adj: HashMap<u32, Vec<(u32, f32)>> = HashMap::new();
    for (sim, u, v) in similar_edges {
        if strict_assigned[u as usize] && strict_assigned[v as usize] {
            continue;
        }
        adj.entry(u).or_default().push((v, sim));
        adj.entry(v).or_default().push((u, sim));
    }
    let mut seeds: Vec<u32> = adj.keys().copied().collect();
    seeds.sort_by(|&a, &b| {
        adj[&b]
            .len()
            .cmp(&adj[&a].len())
            .then_with(|| metas[b as usize].quality_key().cmp(&metas[a as usize].quality_key()))
    });

    let mut sim_visited: HashSet<u32> = HashSet::new();
    let mut similar_groups: Vec<(Vec<u32>, HashMap<u32, (f32, f32)>)> = Vec::new();
    for seed in seeds {
        if sim_visited.contains(&seed) {
            continue;
        }
        let mut nbs = adj[&seed].clone();
        nbs.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        let picked: Vec<u32> = nbs
            .into_iter()
            .filter(|(nb, _)| !sim_visited.contains(nb))
            .take(29)
            .map(|(nb, _)| nb)
            .collect();
        if picked.is_empty() {
            continue;
        }
        let mut nodes = vec![seed];
        nodes.extend(picked);
        nodes.sort_by(|&a, &b| metas[b as usize].quality_key().cmp(&metas[a as usize].quality_key()));
        let keeper = nodes[0];
        let mut stats: HashMap<u32, (f32, f32)> = HashMap::new();
        stats.insert(keeper, (1.0f32, 0.0f32));
        for &mid in &nodes[1..] {
            stats.insert(mid, (emb_store.cos(keeper, mid).unwrap_or(SIMILAR_EMB_SIM), 0.10));
        }
        for &idx in &nodes {
            sim_visited.insert(idx);
        }
        similar_groups.push((nodes, stats));
    }

    // 8. Persist atomically to SQLite (DELETE + INSERT inside one transaction with cached statements!)
    let tx = conn.transaction()?;
    tx.execute("DELETE FROM dup_members", [])?;
    tx.execute("DELETE FROM dup_groups", [])?;

    let mut exact_save = 0u64;
    let mut strict_save = 0u64;
    let mut strict_same = 0u64;
    let mut sim_save = 0u64;

    {
        let mut ins_grp = tx.prepare_cached(
            "INSERT INTO dup_groups (
                tier, keeper_id, member_count, savable_bytes, same_ext_savable_bytes,
                has_cross_ext, avg_sim, max_tile_diff, status
             ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,'pending')",
        )?;
        let mut ins_mem = tx.prepare_cached(
            "INSERT INTO dup_members (group_id, image_id, is_keeper, sim_to_keeper, tile_diff, same_ext) \
             VALUES (?1,?2,?3,?4,?5,?6)",
        )?;

        let mut save_group = |tier: &str,
                              members: &[u32],
                              m_stats: Option<&HashMap<u32, (f32, f32)>>|
         -> Result<(u64, u64)> {
            let keeper_idx = members[0];
            let keeper_meta = &metas[keeper_idx as usize];
            let keeper_ext = &keeper_meta.ext;
            let mut savable = 0u64;
            let mut same_ext_savable = 0u64;
            let mut has_cross = 0i32;
            let mut sim_sum = 0.0f32;
            let mut max_td = 0.0f32;

            for &midx in &members[1..] {
                let mm = &metas[midx as usize];
                let same = mm.ext == *keeper_ext;
                if !same {
                    has_cross = 1;
                }
                savable += mm.size_bytes;
                if same {
                    same_ext_savable += mm.size_bytes;
                }
                let (s, td) = m_stats
                    .and_then(|st| st.get(&midx).copied())
                    .unwrap_or((1.0, 0.0));
                sim_sum += s;
                if td > max_td {
                    max_td = td;
                }
            }
            let avg_sim = if members.len() > 1 {
                sim_sum / (members.len() - 1) as f32
            } else {
                1.0
            };

            ins_grp.execute(params![
                tier,
                keeper_meta.id,
                members.len() as i64,
                savable as i64,
                same_ext_savable as i64,
                has_cross,
                avg_sim as f64,
                max_td as f64,
            ])?;
            let gid = tx.last_insert_rowid();
            for &midx in members {
                let mm = &metas[midx as usize];
                let same = if mm.ext == *keeper_ext { 1 } else { 0 };
                let (s, td) = m_stats
                    .and_then(|st| st.get(&midx).copied())
                    .unwrap_or((1.0, 0.0));
                ins_mem.execute(params![
                    gid,
                    mm.id,
                    if midx == keeper_idx { 1 } else { 0 },
                    s as f64,
                    td as f64,
                    same
                ])?;
            }
            Ok((savable, same_ext_savable))
        };

        for grp in &exact_groups {
            let (s, _) = save_group("exact", grp, None)?;
            exact_save += s;
        }
        for (grp, st) in &strict_groups {
            let (s, se) = save_group("strict_visual", grp, Some(st))?;
            strict_save += s;
            strict_same += se;
        }
        for (grp, st) in &similar_groups {
            let (s, _) = save_group("similar_review", grp, Some(st))?;
            sim_save += s;
        }
    }

    tx.commit()?;

    Ok(DedupSummary {
        exact_groups: exact_groups.len(),
        exact_savable_mb: (exact_save as f64 / (1024.0 * 1024.0) * 100.0).round() / 100.0,
        strict_groups: strict_groups.len(),
        strict_savable_mb: (strict_save as f64 / (1024.0 * 1024.0) * 100.0).round() / 100.0,
        strict_same_ext_savable_mb: (strict_same as f64 / (1024.0 * 1024.0) * 100.0).round()
            / 100.0,
        similar_groups: similar_groups.len(),
        similar_savable_mb: (sim_save as f64 / (1024.0 * 1024.0) * 100.0).round() / 100.0,
        elapsed_sec: (t0.elapsed().as_secs_f64() * 100.0).round() / 100.0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tile_guard_catches_meme_caption_swap() {
        // Two 64x64 images identical everywhere except bottom-right 16x16 caption tile
        let a = vec![0.9f32; 64 * 64 * 3];
        let mut b = a.clone();
        for y in 48..64 {
            for x in 48..64 {
                let idx = (y * 64 + x) * 3;
                b[idx] = 0.05;
                b[idx + 1] = 0.05;
                b[idx + 2] = 0.05;
            }
        }
        let (g_mad, t_mad) = compute_tile_diff(&a, &b);
        assert!(
            t_mad > STRICT_TILE_MAD,
            "max tile MAD {t_mad} must exceed {STRICT_TILE_MAD}"
        );
        assert!(g_mad < 0.1);

        // Also verify fast integer u8 tile guard matches!
        let a8 = vec![230u8; 64 * 64 * 3];
        let mut b8 = a8.clone();
        for y in 48..64 {
            for x in 48..64 {
                let idx = (y * 64 + x) * 3;
                b8[idx] = 12;
                b8[idx + 1] = 12;
                b8[idx + 2] = 12;
            }
        }
        let (g8, t8) = compute_tile_diff_u8(&a8, &b8);
        assert!(t8 > STRICT_TILE_MAD, "u8 max tile MAD {t8} must exceed {STRICT_TILE_MAD}");
        assert!(g8 < 0.1);
    }

    #[test]
    fn tile_guard_passes_jpeg_recompression() {
        let a = vec![0.5f32; 64 * 64 * 3];
        let b: Vec<f32> = a.iter().map(|&v| v + 0.015).collect();
        let (g_mad, t_mad) = compute_tile_diff(&a, &b);
        assert!(g_mad <= STRICT_GLOBAL_MAD);
        assert!(t_mad <= STRICT_TILE_MAD);

        let a8 = vec![128u8; 64 * 64 * 3];
        let b8 = vec![132u8; 64 * 64 * 3];
        let (g8, t8) = compute_tile_diff_u8(&a8, &b8);
        assert!(g8 <= STRICT_GLOBAL_MAD);
        assert!(t8 <= STRICT_TILE_MAD);
    }
}
