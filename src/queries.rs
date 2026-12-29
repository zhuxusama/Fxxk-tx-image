use anyhow::Result;
use rayon::prelude::*;
use rusqlite::{params, Connection};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Instant;

use crate::ai::{probe_model_status, ModelStatus, TextSearchEngine};
use crate::config::{category_info, AppPaths, EMB_DIM};
use crate::db::{get_meta, set_meta};

#[derive(Debug, Clone, Default)]
pub struct TotalsStat {
    pub active_count: u64,
    pub active_bytes: u64,
    pub embedded_count: u64,
    pub quarantined_count: u64,
    pub quarantined_bytes: u64,
    pub hardlinked_count: u64,
    pub hardlinked_bytes: u64,
    pub corrupt_count: u64,
}

#[derive(Debug, Clone)]
pub struct CategoryStat {
    pub key: String,
    pub label: String,
    pub color: String,
    pub count: u64,
    pub bytes: u64,
}

#[derive(Debug, Clone)]
pub struct ExtStat {
    pub ext: String,
    pub count: u64,
    pub bytes: u64,
}

#[derive(Debug, Clone)]
pub struct SizeBucketStat {
    pub label: String,
    pub min_mb: f64,
    pub count: u64,
    pub bytes: u64,
}

#[derive(Debug, Clone, Default)]
pub struct DedupTierStat {
    pub groups: u64,
    pub dup_files: u64,
    pub savable_bytes: u64,
    pub same_ext_savable_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct DashboardStats {
    pub target_dir: String,
    pub quarantine_dir: String,
    pub model_status: ModelStatus,
    pub totals: TotalsStat,
    pub categories: Vec<CategoryStat>,
    pub extensions: Vec<ExtStat>,
    pub size_buckets: Vec<SizeBucketStat>,
    pub dedup: HashMap<String, DedupTierStat>,
}

#[derive(Debug, Clone)]
pub struct ImageFilter {
    pub category: String,
    pub min_score: f64,
    pub max_score: f64,
    pub ext: String,
    pub min_mb: f64,
    pub sort: String,
    pub page: usize,
    pub page_size: usize,
}

impl Default for ImageFilter {
    fn default() -> Self {
        Self {
            category: "all".into(),
            min_score: 0.0,
            max_score: 1.0,
            ext: "all".into(),
            min_mb: 0.0,
            sort: "size_desc".into(),
            page: 1,
            page_size: 48,
        }
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct ImageItem {
    pub id: i64,
    pub path: String,
    pub rel_path: String,
    pub ext: String,
    pub size_bytes: u64,
    pub width: u32,
    pub height: u32,
    pub is_animated: bool,
    pub top_category: String,
    pub category_label: String,
    pub category_color: String,
    pub top_score: f64,
    pub search_sim: Option<f32>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Default)]
pub struct ImagePageResult {
    pub total_count: u64,
    pub total_bytes: u64,
    pub page: usize,
    pub page_size: usize,
    pub items: Vec<ImageItem>,
    pub next_page_prewarm: Vec<(i64, String)>,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct DedupMemberItem {
    pub id: i64,
    pub path: String,
    pub rel_path: String,
    pub ext: String,
    pub size_bytes: u64,
    pub width: u32,
    pub height: u32,
    pub is_keeper: bool,
    pub sim_to_keeper: f64,
    pub tile_diff: f64,
    pub same_ext: bool,
    pub status: String,
}

#[derive(Debug, Clone)]
pub struct DedupGroupItem {
    pub id: i64,
    pub tier: String,
    pub member_count: i64,
    pub savable_bytes: u64,
    pub same_ext_savable_bytes: u64,
    pub has_cross_ext: bool,
    pub avg_sim: f64,
    pub max_tile_diff: f64,
    pub members: Vec<DedupMemberItem>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Default)]
pub struct DedupPageResult {
    pub tier: String,
    pub total_groups: u64,
    pub total_savable_bytes: u64,
    pub same_ext_savable_bytes: u64,
    pub page: usize,
    pub page_size: usize,
    pub groups: Vec<DedupGroupItem>,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct OpBatchItem {
    pub batch_id: String,
    pub action: String,
    pub reason: String,
    pub file_count: u64,
    pub active_count: u64,
    pub purged_count: u64,
    pub total_bytes: u64,
    pub created_at: f64,
    pub sample_quarantine_path: String,
}

#[derive(Debug, Clone, Default)]
pub struct SearchResult {
    pub query: String,
    pub elapsed_ms: f64,
    pub total_count: usize,
    pub total_bytes: u64,
    pub all_ids: Vec<i64>,
    pub items: Vec<ImageItem>,
}

pub fn current_quarantine_dir(conn: &Connection, paths: &AppPaths) -> PathBuf {
    if let Some(custom) = get_meta(conn, "quarantine_dir") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    if let Some(tdir) = get_meta(conn, "target_dir") {
        let p = PathBuf::from(tdir.trim());
        if p.exists() {
            return paths.default_quarantine_for(&p);
        }
    }
    paths.data_dir.join("quarantine")
}

pub fn save_quarantine_dir(conn: &Connection, dir: &str) -> Result<()> {
    set_meta(conn, "quarantine_dir", dir.trim())
}

pub fn test_quarantine_writable(dir: &PathBuf) -> Result<String> {
    std::fs::create_dir_all(dir)?;
    let probe = dir.join(".picdiet_write_test.tmp");
    std::fs::write(&probe, b"ok")?;
    let _ = std::fs::remove_file(&probe);
    Ok(format!("隔离区可正常写入：{}", dir.display()))
}

pub fn fetch_stats(conn: &Connection, paths: &AppPaths) -> DashboardStats {
    let target_dir = get_meta(conn, "target_dir").unwrap_or_default();
    let q_dir = current_quarantine_dir(conn, paths);
    let model_status = probe_model_status(paths);

    let totals = conn
        .query_row(
            "SELECT
                COALESCE(SUM(CASE WHEN status='active' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN status='active' THEN size_bytes ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN status='active' AND top_category IS NOT NULL THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN status='quarantined' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN status='quarantined' THEN size_bytes ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN status='hardlinked' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN status='hardlinked' THEN size_bytes ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN status='corrupt' THEN 1 ELSE 0 END), 0)
             FROM images",
            [],
            |r| {
                Ok(TotalsStat {
                    active_count: r.get::<_, i64>(0)? as u64,
                    active_bytes: r.get::<_, i64>(1)? as u64,
                    embedded_count: r.get::<_, i64>(2)? as u64,
                    quarantined_count: r.get::<_, i64>(3)? as u64,
                    quarantined_bytes: r.get::<_, i64>(4)? as u64,
                    hardlinked_count: r.get::<_, i64>(5)? as u64,
                    hardlinked_bytes: r.get::<_, i64>(6)? as u64,
                    corrupt_count: r.get::<_, i64>(7)? as u64,
                })
            },
        )
        .unwrap_or_default();

    let mut categories = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT COALESCE(top_category, 'unclassified'), COUNT(*), COALESCE(SUM(size_bytes), 0)
         FROM images WHERE status='active'
         GROUP BY COALESCE(top_category, 'unclassified')
         ORDER BY SUM(size_bytes) DESC",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)? as u64,
                r.get::<_, i64>(2)? as u64,
            ))
        }) {
            for (k, cnt, bytes) in rows.flatten() {
                let (label, color) = category_info(&k);
                categories.push(CategoryStat {
                    key: k,
                    label: label.to_string(),
                    color: color.to_string(),
                    count: cnt,
                    bytes,
                });
            }
        }
    }

    let mut extensions = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT ext, COUNT(*), COALESCE(SUM(size_bytes), 0)
         FROM images WHERE status='active'
         GROUP BY ext ORDER BY SUM(size_bytes) DESC",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)? as u64,
                r.get::<_, i64>(2)? as u64,
            ))
        }) {
            for (ext, count, bytes) in rows.flatten() {
                extensions.push(ExtStat { ext, count, bytes });
            }
        }
    }

    let sb = conn
        .query_row(
            "SELECT
                SUM(CASE WHEN size_bytes >= 5242880 THEN 1 ELSE 0 END),
                COALESCE(SUM(CASE WHEN size_bytes >= 5242880 THEN size_bytes ELSE 0 END), 0),
                SUM(CASE WHEN size_bytes >= 2097152 AND size_bytes < 5242880 THEN 1 ELSE 0 END),
                COALESCE(SUM(CASE WHEN size_bytes >= 2097152 AND size_bytes < 5242880 THEN size_bytes ELSE 0 END), 0),
                SUM(CASE WHEN size_bytes >= 1048576 AND size_bytes < 2097152 THEN 1 ELSE 0 END),
                COALESCE(SUM(CASE WHEN size_bytes >= 1048576 AND size_bytes < 2097152 THEN size_bytes ELSE 0 END), 0),
                SUM(CASE WHEN size_bytes >= 524288 AND size_bytes < 1048576 THEN 1 ELSE 0 END),
                COALESCE(SUM(CASE WHEN size_bytes >= 524288 AND size_bytes < 1048576 THEN size_bytes ELSE 0 END), 0),
                SUM(CASE WHEN size_bytes < 524288 THEN 1 ELSE 0 END),
                COALESCE(SUM(CASE WHEN size_bytes < 524288 THEN size_bytes ELSE 0 END), 0)
             FROM images WHERE status='active'",
            [],
            |r| {
                Ok([
                    (r.get::<_, Option<i64>>(0)?.unwrap_or(0) as u64, r.get::<_, i64>(1)? as u64),
                    (r.get::<_, Option<i64>>(2)?.unwrap_or(0) as u64, r.get::<_, i64>(3)? as u64),
                    (r.get::<_, Option<i64>>(4)?.unwrap_or(0) as u64, r.get::<_, i64>(5)? as u64),
                    (r.get::<_, Option<i64>>(6)?.unwrap_or(0) as u64, r.get::<_, i64>(7)? as u64),
                    (r.get::<_, Option<i64>>(8)?.unwrap_or(0) as u64, r.get::<_, i64>(9)? as u64),
                ])
            },
        )
        .unwrap_or([(0, 0); 5]);

    let size_buckets = vec![
        SizeBucketStat { label: "≥ 5 MB".into(), min_mb: 5.0, count: sb[0].0, bytes: sb[0].1 },
        SizeBucketStat { label: "2 ~ 5 MB".into(), min_mb: 2.0, count: sb[1].0, bytes: sb[1].1 },
        SizeBucketStat { label: "1 ~ 2 MB".into(), min_mb: 1.0, count: sb[2].0, bytes: sb[2].1 },
        SizeBucketStat { label: "500 KB ~ 1 MB".into(), min_mb: 0.5, count: sb[3].0, bytes: sb[3].1 },
        SizeBucketStat { label: "< 500 KB".into(), min_mb: 0.0, count: sb[4].0, bytes: sb[4].1 },
    ];

    let mut dedup = HashMap::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT tier, COUNT(*), COALESCE(SUM(member_count - 1), 0),
                COALESCE(SUM(savable_bytes), 0), COALESCE(SUM(same_ext_savable_bytes), 0)
         FROM dup_groups WHERE status='pending' GROUP BY tier",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                DedupTierStat {
                    groups: r.get::<_, i64>(1)? as u64,
                    dup_files: r.get::<_, i64>(2)? as u64,
                    savable_bytes: r.get::<_, i64>(3)? as u64,
                    same_ext_savable_bytes: r.get::<_, i64>(4)? as u64,
                },
            ))
        }) {
            for (tier, st) in rows.flatten() {
                dedup.insert(tier, st);
            }
        }
    }

    DashboardStats {
        target_dir,
        quarantine_dir: q_dir.to_string_lossy().to_string(),
        model_status,
        totals,
        categories,
        extensions,
        size_buckets,
        dedup,
    }
}

fn build_filter_where(f: &ImageFilter) -> (String, Vec<rusqlite::types::Value>) {
    let mut clauses = vec!["status = 'active'".to_string()];
    let mut vals: Vec<rusqlite::types::Value> = Vec::new();
    if !f.category.is_empty() && f.category != "all" {
        if f.category == "unclassified" {
            clauses.push("top_category IS NULL".into());
        } else {
            clauses.push("top_category = ?".into());
            vals.push(f.category.clone().into());
        }
    }
    if f.min_score > 0.0 {
        clauses.push("top_score >= ?".into());
        vals.push(f.min_score.into());
    }
    if f.max_score < 1.0 {
        clauses.push("top_score <= ?".into());
        vals.push(f.max_score.into());
    }
    if !f.ext.is_empty() && f.ext != "all" {
        clauses.push("ext = ?".into());
        vals.push(f.ext.to_ascii_lowercase().into());
    }
    if f.min_mb > 0.0 {
        clauses.push("size_bytes >= ?".into());
        vals.push(((f.min_mb * 1024.0 * 1024.0) as i64).into());
    }
    (clauses.join(" AND "), vals)
}

pub fn fetch_images(conn: &Connection, filter: &ImageFilter) -> ImagePageResult {
    let page = filter.page.max(1);
    let page_size = filter.page_size.clamp(6, 500);
    let offset = (page - 1) * page_size;
    let (where_sql, base_vals) = build_filter_where(filter);
    let order_sql = match filter.sort.as_str() {
        "score_desc" => "top_score DESC, size_bytes DESC",
        "score_asc" => "top_score ASC, size_bytes DESC",
        "mtime_desc" => "mtime DESC",
        "mtime_asc" => "mtime ASC",
        _ => "size_bytes DESC, id ASC",
    };

    let (total_count, total_bytes): (u64, u64) = conn
        .query_row(
            &format!("SELECT COUNT(*), COALESCE(SUM(size_bytes), 0) FROM images WHERE {where_sql}"),
            rusqlite::params_from_iter(base_vals.iter()),
            |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)),
        )
        .unwrap_or((0, 0));

    let mut p_vals = base_vals.clone();
    p_vals.push((page_size as i64).into());
    p_vals.push((offset as i64).into());

    let mut items = Vec::new();
    if let Ok(mut stmt) = conn.prepare(&format!(
        "SELECT id, path, rel_path, ext, size_bytes, width, height, is_animated,
                COALESCE(top_category, 'unclassified'), COALESCE(top_score, 0.0)
         FROM images WHERE {where_sql} ORDER BY {order_sql} LIMIT ? OFFSET ?"
    )) {
        if let Ok(rows) = stmt.query_map(rusqlite::params_from_iter(p_vals.iter()), |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)? as u64,
                r.get::<_, i64>(5)? as u32,
                r.get::<_, i64>(6)? as u32,
                r.get::<_, i32>(7)? != 0,
                r.get::<_, String>(8)?,
                r.get::<_, f64>(9)?,
            ))
        }) {
            for (id, path, rel_path, ext, sz, w, h, anim, cat, score) in rows.flatten() {
                let (clabel, ccolor) = category_info(&cat);
                items.push(ImageItem {
                    id,
                    path,
                    rel_path,
                    ext,
                    size_bytes: sz,
                    width: w,
                    height: h,
                    is_animated: anim,
                    top_category: cat,
                    category_label: clabel.to_string(),
                    category_color: ccolor.to_string(),
                    top_score: score,
                    search_sim: None,
                });
            }
        }
    }

    let mut next_page_prewarm = Vec::new();
    let mut np_vals = base_vals;
    np_vals.push((page_size.min(60) as i64).into());
    np_vals.push(((offset + page_size) as i64).into());
    if let Ok(mut nstmt) = conn.prepare(&format!(
        "SELECT id, path FROM images WHERE {where_sql} ORDER BY {order_sql} LIMIT ? OFFSET ?"
    )) {
        if let Ok(rows) = nstmt.query_map(rusqlite::params_from_iter(np_vals.iter()), |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        }) {
            for row in rows.flatten() {
                next_page_prewarm.push(row);
            }
        }
    }

    ImagePageResult {
        total_count,
        total_bytes,
        page,
        page_size,
        items,
        next_page_prewarm,
    }
}

pub fn fetch_filtered_ids(conn: &Connection, filter: &ImageFilter, limit: usize) -> Vec<i64> {
    let (where_sql, mut vals) = build_filter_where(filter);
    vals.push((limit as i64).into());
    let mut ids = Vec::new();
    if let Ok(mut stmt) = conn.prepare(&format!(
        "SELECT id FROM images WHERE {where_sql} ORDER BY size_bytes DESC LIMIT ?"
    )) {
        if let Ok(rows) = stmt.query_map(rusqlite::params_from_iter(vals.iter()), |r| r.get::<_, i64>(0)) {
            ids.extend(rows.flatten());
        }
    }
    ids
}

pub fn fetch_dedup_groups(
    conn: &Connection,
    tier: &str,
    page: usize,
    page_size: usize,
) -> DedupPageResult {
    let page = page.max(1);
    let page_size = page_size.clamp(1, 100);
    let offset = (page - 1) * page_size;

    let (total_groups, total_savable_bytes, same_ext_savable_bytes): (u64, u64, u64) = conn
        .query_row(
            "SELECT COUNT(*), COALESCE(SUM(savable_bytes), 0), COALESCE(SUM(same_ext_savable_bytes), 0)
             FROM dup_groups WHERE tier=?1 AND status='pending'",
            params![tier],
            |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64, r.get::<_, i64>(2)? as u64)),
        )
        .unwrap_or((0, 0, 0));

    let mut groups = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT id, tier, member_count, savable_bytes, same_ext_savable_bytes,
                has_cross_ext, avg_sim, max_tile_diff
         FROM dup_groups WHERE tier=?1 AND status='pending'
         ORDER BY same_ext_savable_bytes DESC, savable_bytes DESC
         LIMIT ?2 OFFSET ?3",
    ) {
        if let Ok(rows) = stmt.query_map(params![tier, page_size as i64, offset as i64], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)? as u64,
                r.get::<_, i64>(4)? as u64,
                r.get::<_, i32>(5)? != 0,
                r.get::<_, f64>(6)?,
                r.get::<_, f64>(7)?,
            ))
        }) {
            for g in rows.flatten() {
                let mut members = Vec::new();
                if let Ok(mut mstmt) = conn.prepare(
                    "SELECT dm.image_id, i.path, i.rel_path, i.ext, i.size_bytes, i.width, i.height,
                            dm.is_keeper, dm.sim_to_keeper, dm.tile_diff, dm.same_ext, i.status
                     FROM dup_members dm JOIN images i ON i.id = dm.image_id
                     WHERE dm.group_id=?1
                     ORDER BY dm.is_keeper DESC, i.width*i.height DESC, i.size_bytes DESC",
                ) {
                    if let Ok(mrows) = mstmt.query_map(params![g.0], |r| {
                        Ok(DedupMemberItem {
                            id: r.get(0)?,
                            path: r.get(1)?,
                            rel_path: r.get(2)?,
                            ext: r.get(3)?,
                            size_bytes: r.get::<_, i64>(4)? as u64,
                            width: r.get::<_, i64>(5)? as u32,
                            height: r.get::<_, i64>(6)? as u32,
                            is_keeper: r.get::<_, i32>(7)? != 0,
                            sim_to_keeper: r.get(8)?,
                            tile_diff: r.get(9)?,
                            same_ext: r.get::<_, i32>(10)? != 0,
                            status: r.get(11)?,
                        })
                    }) {
                        members.extend(mrows.flatten());
                    }
                }
                groups.push(DedupGroupItem {
                    id: g.0,
                    tier: g.1,
                    member_count: g.2,
                    savable_bytes: g.3,
                    same_ext_savable_bytes: g.4,
                    has_cross_ext: g.5,
                    avg_sim: g.6,
                    max_tile_diff: g.7,
                    members,
                });
            }
        }
    }

    DedupPageResult {
        tier: tier.to_string(),
        total_groups,
        total_savable_bytes,
        same_ext_savable_bytes,
        page,
        page_size,
        groups,
    }
}

pub fn fetch_all_pending_dedup_group_ids(conn: &Connection, tier: &str) -> Vec<i64> {
    let mut ids = Vec::new();
    if let Ok(mut stmt) =
        conn.prepare("SELECT id FROM dup_groups WHERE tier=?1 AND status='pending'")
    {
        if let Ok(rows) = stmt.query_map(params![tier], |r| r.get::<_, i64>(0)) {
            ids.extend(rows.flatten());
        }
    }
    ids
}

pub fn fetch_operations(conn: &Connection) -> Vec<OpBatchItem> {
    let mut out = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT batch_id, action, COALESCE(MAX(reason), ''),
                COUNT(*),
                SUM(CASE WHEN reverted=0 THEN 1 ELSE 0 END),
                SUM(CASE WHEN reverted=2 THEN 1 ELSE 0 END),
                COALESCE(SUM(CASE WHEN reverted=0 THEN size_bytes ELSE 0 END), 0),
                MAX(created_at),
                COALESCE(MIN(quarantine_path), '')
         FROM operations
         GROUP BY batch_id, action
         ORDER BY MAX(created_at) DESC
         LIMIT 100",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok(OpBatchItem {
                batch_id: r.get(0)?,
                action: r.get(1)?,
                reason: r.get(2)?,
                file_count: r.get::<_, i64>(3)? as u64,
                active_count: r.get::<_, i64>(4)? as u64,
                purged_count: r.get::<_, i64>(5)? as u64,
                total_bytes: r.get::<_, i64>(6)? as u64,
                created_at: r.get(7)?,
                sample_quarantine_path: r.get(8)?,
            })
        }) {
            out.extend(rows.flatten());
        }
    }
    out
}

/// Compact contiguous int8 embedding matrix (768 bytes/image = 4x less RAM than f32!).
/// Even 750,000 images take only ~550 MB RAM instead of 2.3 GB.
pub struct CompactEmbMatrix {
    pub ids: Vec<i64>,
    pub data: Vec<i8>,
    pub dim: usize,
}

pub fn load_embedding_matrix(conn: &Connection) -> CompactEmbMatrix {
    let mut ids = Vec::new();
    let mut data: Vec<i8> = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT e.image_id, e.vec FROM embeddings e
         JOIN images i ON i.id = e.image_id WHERE i.status='active' ORDER BY e.image_id",
    ) {
        if let Ok(rows) =
            stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?)))
        {
            for (id, blob) in rows.flatten() {
                if blob.len() == EMB_DIM {
                    ids.push(id);
                    data.extend(blob.into_iter().map(|b| b as i8));
                }
            }
        }
    }
    CompactEmbMatrix {
        ids,
        data,
        dim: EMB_DIM,
    }
}

pub fn search_images_by_text(
    conn: &Connection,
    engine: &TextSearchEngine,
    mat: &CompactEmbMatrix,
    query: &str,
    min_sim: f32,
    min_mb: f64,
    ext_filter: &str,
    sort_by_size: bool,
    limit: usize,
) -> Result<SearchResult> {
    let t0 = Instant::now();
    let q_vec = engine.encode_query(query)?;
    let dim = mat.dim;

    let mut hits: Vec<(i64, f32)> = mat
        .ids
        .par_iter()
        .enumerate()
        .filter_map(|(idx, &id)| {
            let slice = &mat.data[idx * dim..(idx + 1) * dim];
            let mut dot_val = 0.0f32;
            let mut norm_sq = 0.0f32;
            for (&q, &qv) in slice.iter().zip(q_vec.iter()) {
                let f = q as f32;
                dot_val += f * qv;
                norm_sq += f * f;
            }
            let s = dot_val / norm_sq.sqrt().max(1e-6);
            if s >= min_sim {
                Some((id, s))
            } else {
                None
            }
        })
        .collect();
    hits.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    let sim_map: HashMap<i64, f32> = hits.iter().copied().collect();

    let min_bytes = (min_mb * 1024.0 * 1024.0) as u64;
    let ext_opt = if ext_filter.is_empty() || ext_filter == "all" {
        None
    } else {
        Some(ext_filter.to_ascii_lowercase())
    };

    let mut matched = Vec::new();
    let hit_ids: Vec<i64> = hits.iter().map(|h| h.0).collect();
    for chunk in hit_ids.chunks(500) {
        let ph = vec!["?"; chunk.len()].join(",");
        if let Ok(mut stmt) = conn.prepare(&format!(
            "SELECT id, path, rel_path, ext, size_bytes, width, height, is_animated,
                    COALESCE(top_category,'unclassified'), COALESCE(top_score,0.0)
             FROM images WHERE status='active' AND id IN ({ph})"
        )) {
            if let Ok(rows) = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)? as u64,
                    r.get::<_, i64>(5)? as u32,
                    r.get::<_, i64>(6)? as u32,
                    r.get::<_, i32>(7)? != 0,
                    r.get::<_, String>(8)?,
                    r.get::<_, f64>(9)?,
                ))
            }) {
                for row in rows.flatten() {
                    if row.4 < min_bytes {
                        continue;
                    }
                    if let Some(ref ef) = ext_opt {
                        if row.3.to_ascii_lowercase() != *ef {
                            continue;
                        }
                    }
                    matched.push(row);
                }
            }
        }
    }

    if sort_by_size {
        matched.sort_by(|a, b| b.4.cmp(&a.4));
    } else {
        matched.sort_by(|a, b| {
            let sa = sim_map.get(&a.0).copied().unwrap_or(0.0);
            let sb = sim_map.get(&b.0).copied().unwrap_or(0.0);
            sb.partial_cmp(&sa).unwrap_or(std::cmp::Ordering::Equal)
        });
    }

    let total_bytes: u64 = matched.iter().map(|r| r.4).sum();
    let all_ids: Vec<i64> = matched.iter().take(50_000).map(|r| r.0).collect();
    let items: Vec<ImageItem> = matched
        .iter()
        .take(limit.clamp(1, 500))
        .map(|r| {
            let (clabel, ccolor) = category_info(&r.8);
            ImageItem {
                id: r.0,
                path: r.1.clone(),
                rel_path: r.2.clone(),
                ext: r.3.clone(),
                size_bytes: r.4,
                width: r.5,
                height: r.6,
                is_animated: r.7,
                top_category: r.8.clone(),
                category_label: clabel.to_string(),
                category_color: ccolor.to_string(),
                top_score: r.9,
                search_sim: sim_map.get(&r.0).copied(),
            }
        })
        .collect();

    Ok(SearchResult {
        query: query.to_string(),
        elapsed_ms: (t0.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0,
        total_count: matched.len(),
        total_bytes,
        all_ids,
        items,
    })
}

pub fn format_unix_ts(ts: f64) -> String {
    chrono::DateTime::from_timestamp(ts as i64, 0)
        .map(|dt| dt.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_else(|| "-".into())
}
