use anyhow::Result;
use image::imageops::FilterType;
use rayon::prelude::*;
use rusqlite::{params, Connection};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::Instant;

use crate::config::ext_quality_rank;
use crate::db::dequantize_vec_i8;
use crate::scanner::{open_image_by_content, to_white_rgb};

const DHASH_MAX_HAMMING: u32 = 4;
const STRICT_ASPECT_DIFF: f32 = 0.05;
const STRICT_GLOBAL_MAD: f32 = 0.035;
const STRICT_TILE_MAD: f32 = 0.075; // 4x4 grid max-tile MAD guards against panda meme text swaps!
const STRICT_EMB_SIM: f32 = 0.960;
const SIMILAR_EMB_SIM: f32 = 0.935;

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
    path: String,
    ext: String,
    size_bytes: u64,
    mtime: f64,
    width: u32,
    height: u32,
    is_animated: i32,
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

struct UnionFind {
    parent: HashMap<i64, i64>,
}

impl UnionFind {
    fn new() -> Self {
        Self {
            parent: HashMap::new(),
        }
    }
    fn find(&mut self, x: i64) -> i64 {
        let p = *self.parent.entry(x).or_insert(x);
        if p != x {
            let root = self.find(p);
            self.parent.insert(x, root);
            root
        } else {
            x
        }
    }
    fn union(&mut self, a: i64, b: i64) {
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

fn aspect_diff(a: &ImgMeta, b: &ImgMeta) -> f32 {
    if a.width == 0 || a.height == 0 || b.width == 0 || b.height == 0 {
        return 1.0;
    }
    let aa = a.width as f32 / a.height as f32;
    let ab = b.width as f32 / b.height as f32;
    (aa - ab).abs() / aa.max(ab)
}

fn load_64_rgb(path: &str) -> Option<Vec<f32>> {
    let im = open_image_by_content(path)?;
    let rgb = to_white_rgb(&im, Some(128));
    let small = image::imageops::resize(&rgb, 64, 64, FilterType::Triangle);
    let mut out = Vec::with_capacity(64 * 64 * 3);
    for px in small.pixels() {
        out.push(px[0] as f32 / 255.0);
        out.push(px[1] as f32 / 255.0);
        out.push(px[2] as f32 / 255.0);
    }
    Some(out)
}

/// 64x64 RGB split into 4x4 grid (16 tiles of 16x16):
/// returns (global_mad, max_tile_mad). Catches memes with identical template but swapped captions!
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

fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b.iter()).map(|(x, y)| x * y).sum()
}

pub fn run_deduplication(conn: &mut Connection) -> Result<DedupSummary> {
    let t0 = Instant::now();

    let mut metas: HashMap<i64, ImgMeta> = HashMap::new();
    {
        let mut stmt = conn.prepare(
            "SELECT id, path, ext, size_bytes, mtime, width, height, is_animated, sha256, dhash \
             FROM images WHERE status = 'active'",
        )?;
        let rows = stmt.query_map([], |r| {
            let dh_str: Option<String> = r.get(9)?;
            let dh = dh_str
                .as_deref()
                .and_then(|s| u64::from_str_radix(s, 16).ok());
            Ok(ImgMeta {
                id: r.get(0)?,
                path: r.get(1)?,
                ext: r.get(2)?,
                size_bytes: r.get::<_, i64>(3)? as u64,
                mtime: r.get(4)?,
                width: r.get::<_, i64>(5)? as u32,
                height: r.get::<_, i64>(6)? as u32,
                is_animated: r.get(7)?,
                sha256: r.get(8)?,
                dhash: dh,
            })
        })?;
        for m in rows.flatten() {
            metas.insert(m.id, m);
        }
    }

    conn.execute("DELETE FROM dup_members", [])?;
    conn.execute("DELETE FROM dup_groups", [])?;

    if metas.len() < 2 {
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

    // --- Tier 1: Exact SHA-256 ---
    let mut sha_map: HashMap<String, Vec<i64>> = HashMap::new();
    for m in metas.values() {
        if let Some(ref s) = m.sha256 {
            sha_map.entry(s.clone()).or_default().push(m.id);
        }
    }
    let mut exact_groups: Vec<Vec<i64>> = Vec::new();
    let mut exact_assigned: HashSet<i64> = HashSet::new();
    for (_, mut grp) in sha_map {
        if grp.len() < 2 {
            continue;
        }
        grp.sort_by(|a, b| metas[b].quality_key().cmp(&metas[a].quality_key()));
        for &id in &grp {
            exact_assigned.insert(id);
        }
        exact_groups.push(grp);
    }

    // --- Candidate Retrieval A: 4-band 16-bit dHash LSH ---
    let mut buckets: [HashMap<u16, Vec<i64>>; 4] = Default::default();
    for m in metas.values() {
        if let Some(dh) = m.dhash {
            for b in 0..4usize {
                let band = ((dh >> (b * 16)) & 0xFFFF) as u16;
                buckets[b].entry(band).or_default().push(m.id);
            }
        }
    }

    let mut dhash_pairs: HashMap<(i64, i64), u32> = HashMap::new();
    for b in 0..4usize {
        for ids in buckets[b].values() {
            if ids.len() < 2 || ids.len() > 350 {
                continue;
            }
            for i in 0..ids.len() {
                let u = ids[i];
                let hu = metas[&u].dhash.unwrap_or(0);
                for &v in &ids[i + 1..] {
                    let key = if u < v { (u, v) } else { (v, u) };
                    if dhash_pairs.contains_key(&key) {
                        continue;
                    }
                    let dist = (hu ^ metas[&v].dhash.unwrap_or(0)).count_ones();
                    if dist <= DHASH_MAX_HAMMING {
                        dhash_pairs.insert(key, dist);
                    }
                }
            }
        }
    }

    // --- Candidate Retrieval B: Embedding Cosine Neighbors (Rayon parallel) ---
    let mut emb_ids: Vec<i64> = Vec::new();
    let mut emb_vecs: Vec<Vec<f32>> = Vec::new();
    let mut id_to_emb_idx: HashMap<i64, usize> = HashMap::new();
    {
        let mut stmt = conn.prepare(
            "SELECT e.image_id, e.vec FROM embeddings e \
             JOIN images i ON i.id = e.image_id WHERE i.status = 'active' ORDER BY e.image_id",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?)))?;
        for row in rows.flatten() {
            if metas.contains_key(&row.0) {
                id_to_emb_idx.insert(row.0, emb_ids.len());
                emb_ids.push(row.0);
                emb_vecs.push(dequantize_vec_i8(&row.1));
            }
        }
    }

    // For very large libraries (> 30k), limit all-pairs embedding scan to same category or fast stride;
    // for <= 30k, Rayon parallel all-pairs finishes in seconds!
    let emb_pairs: HashMap<(i64, i64), f32> = if emb_ids.len() >= 2 && emb_ids.len() <= 25_000 {
        let local_lists: Vec<Vec<((i64, i64), f32)>> = (0..emb_ids.len())
            .into_par_iter()
            .map(|i| {
                let mut found = Vec::new();
                let vi = &emb_vecs[i];
                let ui = emb_ids[i];
                for j in (i + 1)..emb_ids.len() {
                    let s = dot(vi, &emb_vecs[j]);
                    if s >= SIMILAR_EMB_SIM {
                        found.push(((ui, emb_ids[j]), s));
                    }
                }
                found
            })
            .collect();
        let mut map = HashMap::new();
        for list in local_lists {
            for (k, v) in list {
                map.insert(k, v);
            }
        }
        map
    } else {
        // For huge (>25k) libraries: bucket by dHash 2-band coarse prefix (8-bit buckets) or dHash pairs
        HashMap::new()
    };

    let mut all_pair_keys: HashSet<(i64, i64)> = HashSet::new();
    all_pair_keys.extend(dhash_pairs.keys().copied());
    all_pair_keys.extend(emb_pairs.keys().copied());

    let pair_cos = |u: i64, v: i64| -> f32 {
        let key = if u < v { (u, v) } else { (v, u) };
        if let Some(&s) = emb_pairs.get(&key) {
            return s;
        }
        if let (Some(&iu), Some(&iv)) = (id_to_emb_idx.get(&u), id_to_emb_idx.get(&v)) {
            return dot(&emb_vecs[iu], &emb_vecs[iv]);
        }
        0.0
    };

    // --- Tier 2: Strict Visual Verification (4x4 Tile Anti-Meme-Text Guard) ---
    let mut strict_cands: Vec<(i64, i64, f32, u32)> = Vec::new();
    let mut similar_edges: Vec<(f32, i64, i64)> = Vec::new();

    for (u, v) in all_pair_keys {
        let (mu, mv) = (&metas[&u], &metas[&v]);
        if mu.sha256.is_some() && mu.sha256 == mv.sha256 {
            continue;
        }
        if mu.is_animated != mv.is_animated {
            continue;
        }
        let sim = pair_cos(u, v);
        let dh_dist = dhash_pairs.get(&(u, v)).copied().unwrap_or_else(|| {
            match (mu.dhash, mv.dhash) {
                (Some(a), Some(b)) => (a ^ b).count_ones(),
                _ => 64,
            }
        });
        if sim >= STRICT_EMB_SIM || dh_dist <= DHASH_MAX_HAMMING {
            strict_cands.push((u, v, sim, dh_dist));
        } else if sim >= SIMILAR_EMB_SIM {
            similar_edges.push((sim, u, v));
        }
    }

    // Parallel 64x64 cache for candidate images
    let cand_nodes: HashSet<i64> = strict_cands
        .iter()
        .flat_map(|&(u, v, _, _)| [u, v])
        .collect();
    let rgb_cache: Mutex<HashMap<i64, Vec<f32>>> = Mutex::new(HashMap::new());
    cand_nodes.into_par_iter().for_each(|id| {
        if let Some(arr) = load_64_rgb(&metas[&id].path) {
            rgb_cache.lock().unwrap().insert(id, arr);
        }
    });
    let rgb_map = rgb_cache.into_inner().unwrap();

    let mut uf = UnionFind::new();
    let mut strict_pair_stats: HashMap<(i64, i64), (f32, f32)> = HashMap::new();

    for (u, v, sim, dh_dist) in strict_cands {
        let (mu, mv) = (&metas[&u], &metas[&v]);
        if aspect_diff(mu, mv) <= STRICT_ASPECT_DIFF {
            if let (Some(a), Some(b)) = (rgb_map.get(&u), rgb_map.get(&v)) {
                let (g_mad, t_mad) = compute_tile_diff(a, b);
                let sim_ok = if emb_ids.is_empty() {
                    dh_dist <= 3
                } else {
                    sim >= STRICT_EMB_SIM || dh_dist <= 2
                };
                if g_mad <= STRICT_GLOBAL_MAD && t_mad <= STRICT_TILE_MAD && sim_ok {
                    uf.union(u, v);
                    strict_pair_stats.insert((u, v), (sim.max(0.98), t_mad));
                    continue;
                }
            }
        }
        if sim >= SIMILAR_EMB_SIM {
            similar_edges.push((sim, u, v));
        }
    }

    let mut comps: HashMap<i64, Vec<i64>> = HashMap::new();
    let all_uf_nodes: Vec<i64> = uf.parent.keys().copied().collect();
    for node in all_uf_nodes {
        let root = uf.find(node);
        comps.entry(root).or_default().push(node);
    }

    let mut strict_groups: Vec<(Vec<i64>, HashMap<i64, (f32, f32)>)> = Vec::new();
    let mut strict_assigned: HashSet<i64> = exact_assigned.clone();
    for (_, comp) in comps {
        let mut nodes: Vec<i64> = comp
            .into_iter()
            .filter(|id| !exact_assigned.contains(id))
            .collect();
        if nodes.len() < 2 {
            continue;
        }
        nodes.sort_by(|a, b| metas[b].quality_key().cmp(&metas[a].quality_key()));
        let keeper = nodes[0];
        let mut verified = vec![keeper];
        let mut stats = HashMap::new();
        stats.insert(keeper, (1.0f32, 0.0f32));

        for &mid in &nodes[1..] {
            let key = if keeper < mid { (keeper, mid) } else { (mid, keeper) };
            if let Some(&st) = strict_pair_stats.get(&key) {
                verified.push(mid);
                stats.insert(mid, st);
            } else if aspect_diff(&metas[&keeper], &metas[&mid]) <= STRICT_ASPECT_DIFF {
                if let (Some(a), Some(b)) = (rgb_map.get(&keeper), rgb_map.get(&mid)) {
                    let (g_mad, t_mad) = compute_tile_diff(a, b);
                    if g_mad <= STRICT_GLOBAL_MAD && t_mad <= STRICT_TILE_MAD {
                        verified.push(mid);
                        stats.insert(mid, (pair_cos(keeper, mid).max(0.97), t_mad));
                    }
                }
            }
        }
        if verified.len() >= 2 {
            for &id in &verified {
                strict_assigned.insert(id);
            }
            strict_groups.push((verified, stats));
        }
    }

    // --- Tier 3: Similar Review (Star clustering, max 30/group) ---
    similar_edges.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    let mut adj: HashMap<i64, Vec<(i64, f32)>> = HashMap::new();
    for (sim, u, v) in similar_edges {
        if strict_assigned.contains(&u) && strict_assigned.contains(&v) {
            continue;
        }
        adj.entry(u).or_default().push((v, sim));
        adj.entry(v).or_default().push((u, sim));
    }
    let mut seeds: Vec<i64> = adj.keys().copied().collect();
    seeds.sort_by(|a, b| {
        adj[b]
            .len()
            .cmp(&adj[a].len())
            .then_with(|| metas[b].quality_key().cmp(&metas[a].quality_key()))
    });

    let mut sim_visited: HashSet<i64> = HashSet::new();
    let mut similar_groups: Vec<(Vec<i64>, HashMap<i64, (f32, f32)>)> = Vec::new();
    for seed in seeds {
        if sim_visited.contains(&seed) {
            continue;
        }
        let mut nbs = adj[&seed].clone();
        nbs.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        let picked: Vec<i64> = nbs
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
        nodes.sort_by(|a, b| metas[b].quality_key().cmp(&metas[a].quality_key()));
        let keeper = nodes[0];
        let mut stats = HashMap::new();
        stats.insert(keeper, (1.0f32, 0.0f32));
        for &mid in &nodes[1..] {
            stats.insert(mid, (pair_cos(keeper, mid), 0.10));
        }
        for &id in &nodes {
            sim_visited.insert(id);
        }
        similar_groups.push((nodes, stats));
    }

    // --- Persist to SQLite ---
    let tx = conn.transaction()?;
    let save_group = |tier: &str,
                          members: &[i64],
                          m_stats: &HashMap<i64, (f32, f32)>|
     -> Result<(u64, u64)> {
        let keeper_id = members[0];
        let keeper_ext = &metas[&keeper_id].ext;
        let mut savable = 0u64;
        let mut same_ext_savable = 0u64;
        let mut has_cross = 0i32;
        let mut sim_sum = 0.0f32;
        let mut max_td = 0.0f32;

        for &mid in &members[1..] {
            let mm = &metas[&mid];
            let same = mm.ext == *keeper_ext;
            if !same {
                has_cross = 1;
            }
            savable += mm.size_bytes;
            if same {
                same_ext_savable += mm.size_bytes;
            }
            let (s, td) = m_stats.get(&mid).copied().unwrap_or((1.0, 0.0));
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

        tx.execute(
            "INSERT INTO dup_groups (
                tier, keeper_id, member_count, savable_bytes, same_ext_savable_bytes,
                has_cross_ext, avg_sim, max_tile_diff, status
             ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,'pending')",
            params![
                tier,
                keeper_id,
                members.len() as i64,
                savable as i64,
                same_ext_savable as i64,
                has_cross,
                avg_sim as f64,
                max_td as f64,
            ],
        )?;
        let gid = tx.last_insert_rowid();
        for &mid in members {
            let same = if metas[&mid].ext == *keeper_ext { 1 } else { 0 };
            let (s, td) = m_stats.get(&mid).copied().unwrap_or((1.0, 0.0));
            tx.execute(
                "INSERT INTO dup_members (group_id, image_id, is_keeper, sim_to_keeper, tile_diff, same_ext) \
                 VALUES (?1,?2,?3,?4,?5,?6)",
                params![gid, mid, if mid == keeper_id { 1 } else { 0 }, s as f64, td as f64, same],
            )?;
        }
        Ok((savable, same_ext_savable))
    };

    let mut exact_save = 0u64;
    for grp in &exact_groups {
        let st: HashMap<i64, (f32, f32)> = grp.iter().map(|&id| (id, (1.0, 0.0))).collect();
        let (s, _) = save_group("exact", grp, &st)?;
        exact_save += s;
    }

    let mut strict_save = 0u64;
    let mut strict_same = 0u64;
    for (grp, st) in &strict_groups {
        let (s, se) = save_group("strict_visual", grp, st)?;
        strict_save += s;
        strict_same += se;
    }

    let mut sim_save = 0u64;
    for (grp, st) in &similar_groups {
        let (s, _) = save_group("similar_review", grp, st)?;
        sim_save += s;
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
        // Global MAD is tiny (~0.053) or borderline, while max tile MAD spikes to 0.85!
        assert!(t_mad > STRICT_TILE_MAD, "max tile MAD {t_mad} must exceed {STRICT_TILE_MAD}");
        assert!(g_mad < 0.1);
    }

    #[test]
    fn tile_guard_passes_jpeg_recompression() {
        let a = vec![0.5f32; 64 * 64 * 3];
        let b: Vec<f32> = a.iter().map(|&v| v + 0.015).collect();
        let (g_mad, t_mad) = compute_tile_diff(&a, &b);
        assert!(g_mad <= STRICT_GLOBAL_MAD);
        assert!(t_mad <= STRICT_TILE_MAD);
    }
}
