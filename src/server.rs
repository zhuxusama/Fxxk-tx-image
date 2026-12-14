use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rayon::prelude::*;
use rusqlite::{params, Connection};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

use crate::ai::{probe_model_status, TextSearchEngine};
use crate::config::{category_info, detect_image_presets, fmt_bytes, AppPaths, CATEGORIES};
use crate::db::{dequantize_vec_i8, get_meta, open_db, set_meta};
use crate::dedup::run_deduplication;
use crate::ops::{hardlink_dedup_groups, quarantine_images, undo_batch};
use crate::scanner::{
    encode_jpeg_thumb, run_scan_pipeline, thumb_cache_path, to_white_rgb, PipelineProgress,
};

const INDEX_HTML: &str = include_str!("../assets/index.html");

pub struct AppState {
    pub paths: AppPaths,
    pub db: Mutex<Connection>,
    pub pipe_progress: Arc<RwLock<PipelineProgress>>,
    pub pipe_stop: Mutex<Arc<AtomicBool>>,
    pub text_engine: Mutex<Option<Arc<TextSearchEngine>>>,
    pub emb_cache: RwLock<Option<(Vec<i64>, Vec<Vec<f32>>)>>,
}

impl AppState {
    pub fn new(paths: AppPaths) -> anyhow::Result<Self> {
        let conn = open_db(&paths.db_path)?;
        Ok(Self {
            paths,
            db: Mutex::new(conn),
            pipe_progress: Arc::new(RwLock::new(PipelineProgress::default())),
            pipe_stop: Mutex::new(Arc::new(AtomicBool::new(false))),
            text_engine: Mutex::new(None),
            emb_cache: RwLock::new(None),
        })
    }

    fn invalidate_emb_cache(&self) {
        if let Ok(mut guard) = self.emb_cache.write() {
            *guard = None;
        }
    }

    fn get_quarantine_dir(&self, conn: &Connection) -> PathBuf {
        if let Some(saved) = get_meta(conn, "quarantine_dir") {
            let p = PathBuf::from(saved);
            if !p.as_os_str().is_empty() {
                return p;
            }
        }
        if let Some(tdir) = get_meta(conn, "target_dir") {
            return self.paths.default_quarantine_for(Path::new(&tdir));
        }
        self.paths.data_dir.join("quarantine")
    }
}

pub fn build_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/", get(api_index))
        .route("/api/stats", get(api_stats))
        .route("/api/images", get(api_images))
        .route("/api/search", post(api_search))
        .route("/api/thumb/{image_id}", get(api_thumb))
        .route("/api/image/{image_id}", get(api_image))
        .route("/api/dedup/groups", get(api_dedup_groups))
        .route("/api/pipeline/presets", get(api_pipeline_presets))
        .route("/api/pipeline/status", get(api_pipeline_status))
        .route("/api/pipeline/start", post(api_pipeline_start))
        .route("/api/pipeline/stop", post(api_pipeline_stop))
        .route("/api/ops/quarantine", post(api_ops_quarantine))
        .route("/api/ops/quarantine_config", post(api_ops_quarantine_config))
        .route("/api/ops/hardlink", post(api_ops_hardlink))
        .route("/api/ops/dismiss_group", post(api_dismiss_group))
        .route("/api/ops/batches", get(api_ops_batches))
        .route("/api/ops/undo/{batch_id}", post(api_ops_undo))
        .route("/api/ops/purge/{batch_id}", post(api_ops_purge))
        .route("/api/ops/recompute_dedup", post(api_recompute_dedup))
        .with_state(state)
}

fn json_err(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "detail": msg.into() }))).into_response()
}

async fn api_index() -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    (headers, Html(INDEX_HTML)).into_response()
}

async fn api_stats(State(st): State<Arc<AppState>>) -> Response {
    let model_status = probe_model_status(&st.paths);
    let conn = st.db.lock().unwrap();
    let target_dir = get_meta(&conn, "target_dir").unwrap_or_default();
    let q_dir = st.get_quarantine_dir(&conn);

    let totals = conn
        .query_row(
            "SELECT
                SUM(CASE WHEN status='active' THEN 1 ELSE 0 END),
                COALESCE(SUM(CASE WHEN status='active' THEN size_bytes ELSE 0 END), 0),
                SUM(CASE WHEN status='active' AND top_category IS NOT NULL THEN 1 ELSE 0 END),
                SUM(CASE WHEN status='quarantined' THEN 1 ELSE 0 END),
                COALESCE(SUM(CASE WHEN status='quarantined' THEN size_bytes ELSE 0 END), 0),
                SUM(CASE WHEN status='hardlinked' THEN 1 ELSE 0 END),
                COALESCE(SUM(CASE WHEN status='hardlinked' THEN size_bytes ELSE 0 END), 0),
                SUM(CASE WHEN status='corrupt' THEN 1 ELSE 0 END)
             FROM images",
            [],
            |r| {
                Ok((
                    r.get::<_, Option<i64>>(0)?.unwrap_or(0) as u64,
                    r.get::<_, Option<i64>>(1)?.unwrap_or(0) as u64,
                    r.get::<_, Option<i64>>(2)?.unwrap_or(0) as u64,
                    r.get::<_, Option<i64>>(3)?.unwrap_or(0) as u64,
                    r.get::<_, Option<i64>>(4)?.unwrap_or(0) as u64,
                    r.get::<_, Option<i64>>(5)?.unwrap_or(0) as u64,
                    r.get::<_, Option<i64>>(6)?.unwrap_or(0) as u64,
                    r.get::<_, Option<i64>>(7)?.unwrap_or(0) as u64,
                ))
            },
        )
        .unwrap_or((0, 0, 0, 0, 0, 0, 0, 0));

    let mut categories_out = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT COALESCE(top_category, 'unclassified'), COUNT(*), COALESCE(SUM(size_bytes), 0), COALESCE(AVG(top_score), 0.0) \
         FROM images WHERE status='active' GROUP BY COALESCE(top_category, 'unclassified') ORDER BY SUM(size_bytes) DESC",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)? as u64,
                r.get::<_, i64>(2)? as u64,
                r.get::<_, f64>(3)?,
            ))
        }) {
            for (k, cnt, bytes, avg) in rows.flatten() {
                let (label, color) = category_info(&k);
                categories_out.push(json!({
                    "key": k,
                    "label": label,
                    "color": color,
                    "count": cnt,
                    "bytes": bytes,
                    "human": fmt_bytes(bytes),
                    "avg_score": (avg * 1000.0).round() / 1000.0
                }));
            }
        }
    }

    let mut ext_out = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT ext, COUNT(*), COALESCE(SUM(size_bytes), 0) FROM images WHERE status='active' GROUP BY ext ORDER BY SUM(size_bytes) DESC",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64, r.get::<_, i64>(2)? as u64))
        }) {
            for (ext, cnt, bytes) in rows.flatten() {
                ext_out.push(json!({ "ext": ext, "count": cnt, "bytes": bytes, "human": fmt_bytes(bytes) }));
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
                    (r.get::<_, Option<i64>>(0)?.unwrap_or(0) as u64, r.get::<_, Option<i64>>(1)?.unwrap_or(0) as u64),
                    (r.get::<_, Option<i64>>(2)?.unwrap_or(0) as u64, r.get::<_, Option<i64>>(3)?.unwrap_or(0) as u64),
                    (r.get::<_, Option<i64>>(4)?.unwrap_or(0) as u64, r.get::<_, Option<i64>>(5)?.unwrap_or(0) as u64),
                    (r.get::<_, Option<i64>>(6)?.unwrap_or(0) as u64, r.get::<_, Option<i64>>(7)?.unwrap_or(0) as u64),
                    (r.get::<_, Option<i64>>(8)?.unwrap_or(0) as u64, r.get::<_, Option<i64>>(9)?.unwrap_or(0) as u64),
                ])
            },
        )
        .unwrap_or([(0, 0); 5]);

    let mut dedup_map = serde_json::Map::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT tier, COUNT(*), COALESCE(SUM(member_count - 1), 0), \
         COALESCE(SUM(savable_bytes), 0), COALESCE(SUM(same_ext_savable_bytes), 0) \
         FROM dup_groups WHERE status='pending' GROUP BY tier",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)? as u64,
                r.get::<_, i64>(2)? as u64,
                r.get::<_, i64>(3)? as u64,
                r.get::<_, i64>(4)? as u64,
            ))
        }) {
            for (tier, g_cnt, d_cnt, sb_tot, sb_same) in rows.flatten() {
                dedup_map.insert(
                    tier,
                    json!({
                        "groups": g_cnt,
                        "dup_files": d_cnt,
                        "savable_bytes": sb_tot,
                        "savable_human": fmt_bytes(sb_tot),
                        "same_ext_savable_bytes": sb_same,
                        "same_ext_savable_human": fmt_bytes(sb_same),
                    }),
                );
            }
        }
    }

    Json(json!({
        "target_dir": target_dir,
        "quarantine_dir": q_dir.to_string_lossy(),
        "model_status": model_status,
        "totals": {
            "active_count": totals.0,
            "active_bytes": totals.1,
            "active_human": fmt_bytes(totals.1),
            "embedded_count": totals.2,
            "quarantined_count": totals.3,
            "quarantined_bytes": totals.4,
            "quarantined_human": fmt_bytes(totals.4),
            "hardlinked_count": totals.5,
            "hardlinked_bytes": totals.6,
            "hardlinked_human": fmt_bytes(totals.6),
            "corrupt_count": totals.7,
        },
        "categories": categories_out,
        "category_defs": CATEGORIES,
        "extensions": ext_out,
        "size_buckets": [
            { "label": "≥ 5 MB", "min_mb": 5.0, "count": sb[0].0, "bytes": sb[0].1, "human": fmt_bytes(sb[0].1) },
            { "label": "2 ~ 5 MB", "min_mb": 2.0, "count": sb[1].0, "bytes": sb[1].1, "human": fmt_bytes(sb[1].1) },
            { "label": "1 ~ 2 MB", "min_mb": 1.0, "count": sb[2].0, "bytes": sb[2].1, "human": fmt_bytes(sb[2].1) },
            { "label": "500 KB ~ 1 MB", "min_mb": 0.5, "count": sb[3].0, "bytes": sb[3].1, "human": fmt_bytes(sb[3].1) },
            { "label": "< 500 KB", "min_mb": 0.0, "count": sb[4].0, "bytes": sb[4].1, "human": fmt_bytes(sb[4].1) },
        ],
        "dedup": Value::Object(dedup_map),
    }))
    .into_response()
}

#[derive(Deserialize)]
struct ImagesQuery {
    #[serde(default = "default_all")]
    category: String,
    #[serde(default)]
    min_score: f64,
    #[serde(default = "default_one")]
    max_score: f64,
    #[serde(default = "default_all")]
    ext: String,
    #[serde(default)]
    min_mb: f64,
    #[serde(default = "default_size_desc")]
    sort: String,
    #[serde(default = "default_page")]
    page: usize,
    #[serde(default = "default_page_size")]
    page_size: usize,
}
fn default_all() -> String { "all".into() }
fn default_one() -> f64 { 1.0 }
fn default_size_desc() -> String { "size_desc".into() }
fn default_page() -> usize { 1 }
fn default_page_size() -> usize { 60 }

fn build_filter_where(
    category: &str,
    min_score: f64,
    max_score: f64,
    ext: &str,
    min_mb: f64,
) -> (String, Vec<rusqlite::types::Value>) {
    let mut clauses = vec!["status = 'active'".to_string()];
    let mut vals: Vec<rusqlite::types::Value> = Vec::new();
    if !category.is_empty() && category != "all" {
        clauses.push("top_category = ?".into());
        vals.push(category.to_string().into());
    }
    if min_score > 0.0 {
        clauses.push("top_score >= ?".into());
        vals.push(min_score.into());
    }
    if max_score < 1.0 {
        clauses.push("top_score <= ?".into());
        vals.push(max_score.into());
    }
    if !ext.is_empty() && ext != "all" {
        clauses.push("ext = ?".into());
        vals.push(ext.to_ascii_lowercase().into());
    }
    if min_mb > 0.0 {
        clauses.push("size_bytes >= ?".into());
        vals.push(((min_mb * 1024.0 * 1024.0) as i64).into());
    }
    (clauses.join(" AND "), vals)
}

async fn api_images(State(st): State<Arc<AppState>>, Query(q): Query<ImagesQuery>) -> Response {
    let page = q.page.max(1);
    let page_size = q.page_size.clamp(1, 1000);
    let offset = (page - 1) * page_size;
    let (where_sql, base_vals) =
        build_filter_where(&q.category, q.min_score, q.max_score, &q.ext, q.min_mb);
    let order_sql = match q.sort.as_str() {
        "score_desc" => "top_score DESC, size_bytes DESC",
        "score_asc" => "top_score ASC, size_bytes DESC",
        "mtime_desc" => "mtime DESC",
        "mtime_asc" => "mtime ASC",
        _ => "size_bytes DESC, id ASC",
    };

    let (total_count, total_bytes, items, next_page_ids, prewarm_list) = {
        let conn = st.db.lock().unwrap();
        let (cnt, tot_b): (u64, u64) = conn
            .query_row(
                &format!("SELECT COUNT(*), COALESCE(SUM(size_bytes), 0) FROM images WHERE {where_sql}"),
                rusqlite::params_from_iter(base_vals.iter()),
                |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)),
            )
            .unwrap_or((0, 0));

        let mut p_vals = base_vals.clone();
        p_vals.push((page_size as i64).into());
        p_vals.push((offset as i64).into());
        let mut stmt = conn
            .prepare(&format!(
                "SELECT id, path, rel_path, ext, size_bytes, width, height, is_animated, mtime, \
                 COALESCE(top_category, 'unclassified'), COALESCE(top_score, 0.0) \
                 FROM images WHERE {where_sql} ORDER BY {order_sql} LIMIT ? OFFSET ?"
            ))
            .unwrap();

        let mut items = Vec::new();
        let mut prewarm: Vec<(i64, String)> = Vec::new();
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
                r.get::<_, f64>(8)?,
                r.get::<_, String>(9)?,
                r.get::<_, f64>(10)?,
            ))
        }) {
            for (id, path, rel_path, ext, sz, w, h, anim, mtime, cat, score) in rows.flatten() {
                let (clabel, ccolor) = category_info(&cat);
                prewarm.push((id, path));
                items.push(json!({
                    "id": id,
                    "rel_path": rel_path,
                    "ext": ext,
                    "size_bytes": sz,
                    "size_human": fmt_bytes(sz),
                    "width": w,
                    "height": h,
                    "is_animated": anim,
                    "mtime": mtime,
                    "top_category": cat,
                    "category_label": clabel,
                    "category_color": ccolor,
                    "top_score": (score * 10000.0).round() / 10000.0,
                }));
            }
        }

        // Next page IDs for instant prewarming
        let mut np_vals = base_vals;
        np_vals.push((page_size.min(200) as i64).into());
        np_vals.push(((offset + page_size) as i64).into());
        let mut np_ids = Vec::new();
        if let Ok(mut nstmt) = conn.prepare(&format!(
            "SELECT id, path FROM images WHERE {where_sql} ORDER BY {order_sql} LIMIT ? OFFSET ?"
        )) {
            if let Ok(nrows) = nstmt.query_map(rusqlite::params_from_iter(np_vals.iter()), |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            }) {
                for (nid, npath) in nrows.flatten() {
                    if np_ids.len() < 48 {
                        np_ids.push(nid);
                    }
                    prewarm.push((nid, npath));
                }
            }
        }

        (cnt, tot_b, items, np_ids, prewarm)
    };

    // Background thumbnail prewarmer (non-blocking!)
    let thumb_dir = st.paths.thumb_dir.clone();
    tokio::task::spawn_blocking(move || {
        prewarm_list.into_par_iter().take(120).for_each(|(id, p)| {
            let cf = thumb_cache_path(&thumb_dir, id);
            if cf.exists() {
                return;
            }
            if let Ok(im) = image::open(&p) {
                let rgb = to_white_rgb(&im, Some(280));
                if let Some(bytes) = encode_jpeg_thumb(&rgb, 260, 76) {
                    if let Some(parent) = cf.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    let _ = std::fs::write(&cf, bytes);
                }
            }
        });
    });

    Json(json!({
        "total_count": total_count,
        "total_bytes": total_bytes,
        "total_human": fmt_bytes(total_bytes),
        "page": page,
        "page_size": page_size,
        "items": items,
        "next_page_ids": next_page_ids,
    }))
    .into_response()
}

#[derive(Deserialize)]
struct SearchReq {
    query: String,
    #[serde(default = "default_min_sim")]
    min_sim: f32,
    #[serde(default)]
    min_mb: f64,
    #[serde(default = "default_all")]
    ext: String,
    #[serde(default = "default_sim_desc")]
    sort: String,
    #[serde(default = "default_search_limit")]
    limit: usize,
}
fn default_min_sim() -> f32 { 0.10 }
fn default_sim_desc() -> String { "sim_desc".into() }
fn default_search_limit() -> usize { 180 }

async fn api_search(State(st): State<Arc<AppState>>, Json(req): Json<SearchReq>) -> Response {
    let q = req.query.trim().to_string();
    if q.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "搜索词不能为空");
    }
    let t0 = Instant::now();

    // Lazy load text encoder
    let engine = {
        let mut guard = st.text_engine.lock().unwrap();
        if let Some(ref e) = *guard {
            Arc::clone(e)
        } else {
            match TextSearchEngine::try_load(&st.paths) {
                Ok(e) => {
                    let a = Arc::new(e);
                    *guard = Some(Arc::clone(&a));
                    a
                }
                Err(err) => return json_err(StatusCode::BAD_REQUEST, err.to_string()),
            }
        }
    };

    let q_vec = match engine.encode_query(&q) {
        Ok(v) => v,
        Err(e) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    // Ensure embeddings cache loaded
    {
        let need_load = st.emb_cache.read().unwrap().is_none();
        if need_load {
            let conn = st.db.lock().unwrap();
            let mut ids = Vec::new();
            let mut vecs = Vec::new();
            if let Ok(mut stmt) = conn.prepare(
                "SELECT e.image_id, e.vec FROM embeddings e \
                 JOIN images i ON i.id = e.image_id WHERE i.status='active' ORDER BY e.image_id",
            ) {
                if let Ok(rows) =
                    stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?)))
                {
                    for (id, blob) in rows.flatten() {
                        ids.push(id);
                        vecs.push(dequantize_vec_i8(&blob));
                    }
                }
            }
            *st.emb_cache.write().unwrap() = Some((ids, vecs));
        }
    }

    // Parallel Rayon cosine similarity across all cached embeddings!
    let mut hits: Vec<(i64, f32)> = {
        let guard = st.emb_cache.read().unwrap();
        let Some((ids, vecs)) = guard.as_ref() else {
            return Json(json!({ "total_count": 0, "total_bytes": 0, "total_human": "0 B", "items": [], "all_ids": [] })).into_response();
        };
        ids.par_iter()
            .zip(vecs.par_iter())
            .filter_map(|(&id, v)| {
                let s: f32 = v.iter().zip(q_vec.iter()).map(|(a, b)| a * b).sum();
                if s >= req.min_sim { Some((id, s)) } else { None }
            })
            .collect()
    };
    hits.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    let sim_map: HashMap<i64, f32> = hits.iter().copied().collect();

    let min_bytes = (req.min_mb * 1024.0 * 1024.0) as u64;
    let ext_filter = if req.ext.is_empty() || req.ext == "all" {
        None
    } else {
        Some(req.ext.to_ascii_lowercase())
    };

    let mut matched_rows = Vec::new();
    {
        let conn = st.db.lock().unwrap();
        let hit_ids: Vec<i64> = hits.iter().map(|h| h.0).collect();
        for chunk in hit_ids.chunks(500) {
            let ph = vec!["?"; chunk.len()].join(",");
            if let Ok(mut stmt) = conn.prepare(&format!(
                "SELECT id, rel_path, ext, size_bytes, width, height, is_animated, \
                 COALESCE(top_category,'unclassified'), COALESCE(top_score,0.0) \
                 FROM images WHERE status='active' AND id IN ({ph})"
            )) {
                if let Ok(rows) = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)? as u64,
                        r.get::<_, i64>(4)? as u32,
                        r.get::<_, i64>(5)? as u32,
                        r.get::<_, i32>(6)? != 0,
                        r.get::<_, String>(7)?,
                        r.get::<_, f64>(8)?,
                    ))
                }) {
                    for row in rows.flatten() {
                        if row.3 < min_bytes {
                            continue;
                        }
                        if let Some(ref ef) = ext_filter {
                            if row.2.to_ascii_lowercase() != *ef {
                                continue;
                            }
                        }
                        matched_rows.push(row);
                    }
                }
            }
        }
    }

    if req.sort == "size_desc" {
        matched_rows.sort_by(|a, b| b.3.cmp(&a.3));
    } else {
        matched_rows.sort_by(|a, b| {
            let sa = sim_map.get(&a.0).copied().unwrap_or(0.0);
            let sb = sim_map.get(&b.0).copied().unwrap_or(0.0);
            sb.partial_cmp(&sa).unwrap_or(std::cmp::Ordering::Equal)
        });
    }

    let total_bytes: u64 = matched_rows.iter().map(|r| r.3).sum();
    let all_ids: Vec<i64> = matched_rows.iter().take(50_000).map(|r| r.0).collect();
    let lim = req.limit.clamp(1, 1000);
    let items: Vec<Value> = matched_rows
        .iter()
        .take(lim)
        .map(|r| {
            let (clabel, ccolor) = category_info(&r.7);
            let s = sim_map.get(&r.0).copied().unwrap_or(0.0);
            json!({
                "id": r.0,
                "rel_path": r.1,
                "ext": r.2,
                "size_bytes": r.3,
                "size_human": fmt_bytes(r.3),
                "width": r.4,
                "height": r.5,
                "is_animated": r.6,
                "top_category": r.7,
                "category_label": clabel,
                "category_color": ccolor,
                "top_score": (r.8 * 10000.0).round() / 10000.0,
                "search_sim": (s as f64 * 10000.0).round() / 10000.0,
            })
        })
        .collect();

    Json(json!({
        "query": q,
        "elapsed_ms": (t0.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0,
        "total_count": matched_rows.len(),
        "total_bytes": total_bytes,
        "total_human": fmt_bytes(total_bytes),
        "all_ids": all_ids,
        "items": items,
    }))
    .into_response()
}

async fn api_thumb(State(st): State<Arc<AppState>>, AxumPath(image_id): AxumPath<i64>) -> Response {
    let cache_file = thumb_cache_path(&st.paths.thumb_dir, image_id);
    if let Ok(bytes) = std::fs::read(&cache_file) {
        return jpeg_response(bytes);
    }

    let src_opt: Option<(String, Option<String>)> = {
        let conn = st.db.lock().unwrap();
        conn.query_row(
            "SELECT path, quarantine_path FROM images WHERE id=?1",
            params![image_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok()
    };

    let Some((p_str, q_opt)) = src_opt else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mut src = PathBuf::from(&p_str);
    if !src.exists() {
        if let Some(qp) = q_opt {
            src = PathBuf::from(qp);
        }
    }
    if !src.exists() {
        return StatusCode::NOT_FOUND.into_response();
    }

    let built = tokio::task::spawn_blocking(move || {
        let im = image::open(&src).ok()?;
        let rgb = to_white_rgb(&im, Some(280));
        let bytes = encode_jpeg_thumb(&rgb, 260, 76)?;
        if let Some(parent) = cache_file.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(&cache_file, &bytes);
        Some(bytes)
    })
    .await
    .ok()
    .flatten();

    match built {
        Some(bytes) => jpeg_response(bytes),
        None => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

fn jpeg_response(bytes: Vec<u8>) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("image/jpeg"));
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=604800, immutable"),
    );
    (headers, bytes).into_response()
}

async fn api_image(State(st): State<Arc<AppState>>, AxumPath(image_id): AxumPath<i64>) -> Response {
    let src_opt: Option<(String, Option<String>, String)> = {
        let conn = st.db.lock().unwrap();
        conn.query_row(
            "SELECT path, quarantine_path, ext FROM images WHERE id=?1",
            params![image_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .ok()
    };
    let Some((p_str, q_opt, ext)) = src_opt else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mut src = PathBuf::from(&p_str);
    if !src.exists() {
        if let Some(qp) = q_opt {
            src = PathBuf::from(qp);
        }
    }
    match std::fs::read(&src) {
        Ok(bytes) => {
            let mime = match ext.to_ascii_lowercase().as_str() {
                ".png" => "image/png",
                ".gif" => "image/gif",
                ".webp" => "image/webp",
                ".bmp" => "image/bmp",
                _ => "image/jpeg",
            };
            let mut headers = HeaderMap::new();
            headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
            (headers, bytes).into_response()
        }
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

#[derive(Deserialize)]
struct DedupQuery {
    #[serde(default = "default_strict")]
    tier: String,
    #[serde(default = "default_pending")]
    status: String,
    #[serde(default = "default_page")]
    page: usize,
    #[serde(default = "default_dedup_ps")]
    page_size: usize,
}
fn default_strict() -> String { "strict_visual".into() }
fn default_pending() -> String { "pending".into() }
fn default_dedup_ps() -> usize { 15 }

async fn api_dedup_groups(State(st): State<Arc<AppState>>, Query(q): Query<DedupQuery>) -> Response {
    let page = q.page.max(1);
    let page_size = q.page_size.clamp(1, 200);
    let offset = (page - 1) * page_size;
    let conn = st.db.lock().unwrap();

    let (total_groups, total_savable, same_ext_savable): (u64, u64, u64) = conn
        .query_row(
            "SELECT COUNT(*), COALESCE(SUM(savable_bytes), 0), COALESCE(SUM(same_ext_savable_bytes), 0) \
             FROM dup_groups WHERE tier=?1 AND status=?2",
            params![q.tier, q.status],
            |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64, r.get::<_, i64>(2)? as u64)),
        )
        .unwrap_or((0, 0, 0));

    let mut out_groups = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT id, tier, keeper_id, member_count, savable_bytes, same_ext_savable_bytes, \
         has_cross_ext, avg_sim, max_tile_diff, status \
         FROM dup_groups WHERE tier=?1 AND status=?2 \
         ORDER BY same_ext_savable_bytes DESC, savable_bytes DESC LIMIT ?3 OFFSET ?4",
    ) {
        if let Ok(grows) = stmt.query_map(
            params![q.tier, q.status, page_size as i64, offset as i64],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)? as u64,
                    r.get::<_, i64>(5)? as u64,
                    r.get::<_, i32>(6)? != 0,
                    r.get::<_, f64>(7)?,
                    r.get::<_, f64>(8)?,
                    r.get::<_, String>(9)?,
                ))
            },
        ) {
            for g in grows.flatten() {
                let mut members = Vec::new();
                if let Ok(mut mstmt) = conn.prepare(
                    "SELECT dm.image_id, dm.is_keeper, dm.sim_to_keeper, dm.tile_diff, dm.same_ext, \
                     i.rel_path, i.ext, i.size_bytes, i.width, i.height, i.status, COALESCE(i.top_category,'') \
                     FROM dup_members dm JOIN images i ON i.id = dm.image_id \
                     WHERE dm.group_id=?1 \
                     ORDER BY dm.is_keeper DESC, i.width*i.height DESC, i.size_bytes DESC",
                ) {
                    if let Ok(mrows) = mstmt.query_map(params![g.0], |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, i32>(1)? != 0,
                            r.get::<_, f64>(2)?,
                            r.get::<_, f64>(3)?,
                            r.get::<_, i32>(4)? != 0,
                            r.get::<_, String>(5)?,
                            r.get::<_, String>(6)?,
                            r.get::<_, i64>(7)? as u64,
                            r.get::<_, i64>(8)? as u32,
                            r.get::<_, i64>(9)? as u32,
                            r.get::<_, String>(10)?,
                            r.get::<_, String>(11)?,
                        ))
                    }) {
                        for m in mrows.flatten() {
                            members.push(json!({
                                "id": m.0, "is_keeper": m.1, "sim_to_keeper": m.2, "tile_diff": m.3,
                                "same_ext": m.4, "rel_path": m.5, "ext": m.6,
                                "size_bytes": m.7, "size_human": fmt_bytes(m.7),
                                "width": m.8, "height": m.9, "status": m.10, "top_category": m.11
                            }));
                        }
                    }
                }
                out_groups.push(json!({
                    "id": g.0, "tier": g.1, "keeper_id": g.2, "member_count": g.3,
                    "savable_bytes": g.4, "savable_human": fmt_bytes(g.4),
                    "same_ext_savable_bytes": g.5, "same_ext_savable_human": fmt_bytes(g.5),
                    "has_cross_ext": g.6, "avg_sim": g.7, "max_tile_diff": g.8,
                    "status": g.9, "members": members,
                }));
            }
        }
    }

    Json(json!({
        "tier": q.tier,
        "status": q.status,
        "total_groups": total_groups,
        "total_savable_bytes": total_savable,
        "total_savable_human": fmt_bytes(total_savable),
        "same_ext_savable_bytes": same_ext_savable,
        "same_ext_savable_human": fmt_bytes(same_ext_savable),
        "page": page,
        "page_size": page_size,
        "groups": out_groups,
    }))
    .into_response()
}

async fn api_pipeline_presets(State(st): State<Arc<AppState>>) -> Response {
    let presets = detect_image_presets();
    let default_dir = {
        let conn = st.db.lock().unwrap();
        get_meta(&conn, "target_dir").unwrap_or_else(|| {
            presets
                .first()
                .map(|p| p.path.clone())
                .unwrap_or_default()
        })
    };
    let model_status = probe_model_status(&st.paths);
    Json(json!({
        "default_dir": default_dir,
        "presets": presets,
        "model_status": model_status,
    }))
    .into_response()
}

async fn api_pipeline_status(State(st): State<Arc<AppState>>) -> Response {
    let p = st.pipe_progress.read().unwrap().clone();
    Json(p).into_response()
}

#[derive(Deserialize)]
struct PipelineStartReq {
    target_dir: String,
    limit: Option<usize>,
    #[serde(default = "default_bs")]
    batch_size: usize,
    #[serde(default = "default_true")]
    run_dedup: bool,
    #[serde(default)]
    only_dedup: bool,
}
fn default_bs() -> usize { 64 }
fn default_true() -> bool { true }

async fn api_pipeline_start(
    State(st): State<Arc<AppState>>,
    Json(req): Json<PipelineStartReq>,
) -> Response {
    if st.pipe_progress.read().unwrap().running {
        return json_err(StatusCode::CONFLICT, "已有扫描分析任务正在运行中");
    }
    let target = PathBuf::from(req.target_dir.trim());
    if !req.only_dedup && !target.exists() {
        return json_err(StatusCode::BAD_REQUEST, format!("目录不存在: {}", target.display()));
    }

    let stop = Arc::new(AtomicBool::new(false));
    *st.pipe_stop.lock().unwrap() = Arc::clone(&stop);
    {
        let mut p = st.pipe_progress.write().unwrap();
        p.running = true;
        p.stage = "enumerating".into();
        p.stage_label = "准备启动...".into();
    }

    let st_bg = Arc::clone(&st);
    let bs = req.batch_size;
    let lim = req.limit.filter(|&v| v > 0);
    let run_dedup = req.run_dedup;
    let only_dedup = req.only_dedup;

    std::thread::spawn(move || {
        let _ = run_scan_pipeline(
            &st_bg.paths,
            &target,
            lim,
            bs,
            run_dedup,
            only_dedup,
            Arc::clone(&st_bg.pipe_progress),
            stop,
        );
        st_bg.invalidate_emb_cache();
    });

    let p = st.pipe_progress.read().unwrap().clone();
    Json(p).into_response()
}

async fn api_pipeline_stop(State(st): State<Arc<AppState>>) -> Response {
    if !st.pipe_progress.read().unwrap().running {
        return Json(json!({ "ok": true, "message": "当前没有运行中的任务" })).into_response();
    }
    st.pipe_stop.lock().unwrap().store(true, Ordering::Relaxed);
    st.pipe_progress
        .write()
        .unwrap()
        .push_log("收到停止指令，正在等待当前批次写入完成后安全退出...");
    Json(json!({ "ok": true, "message": "已发送优雅停止指令，当前批次写完即停" })).into_response()
}

#[derive(Deserialize)]
struct QuarantineReq {
    image_ids: Option<Vec<i64>>,
    category: Option<String>,
    #[serde(default)]
    min_score: f64,
    #[serde(default = "default_one")]
    max_score: f64,
    #[serde(default = "default_all")]
    ext: String,
    #[serde(default)]
    min_mb: f64,
    #[serde(default = "default_reason")]
    reason: String,
    #[serde(default = "default_true")]
    include_dup_group: bool,
}
fn default_reason() -> String { "ui_clean".into() }

async fn api_ops_quarantine(
    State(st): State<Arc<AppState>>,
    Json(req): Json<QuarantineReq>,
) -> Response {
    if st.pipe_progress.read().unwrap().running {
        return json_err(StatusCode::CONFLICT, "扫描分析运行中，请先停止或等待完成后再清理");
    }

    let res = {
        let conn = st.db.lock().unwrap();
        let ids: Vec<i64> = if let Some(list) = req.image_ids {
            list
        } else if let Some(ref cat) = req.category {
            let (where_sql, vals) =
                build_filter_where(cat, req.min_score, req.max_score, &req.ext, req.min_mb);
            let mut stmt = conn
                .prepare(&format!("SELECT id FROM images WHERE {where_sql}"))
                .unwrap();
            stmt.query_map(rusqlite::params_from_iter(vals.iter()), |r| r.get::<_, i64>(0))
                .unwrap()
                .flatten()
                .collect()
        } else {
            return json_err(StatusCode::BAD_REQUEST, "请提供 image_ids 或筛选条件");
        };

        let q_root = st.get_quarantine_dir(&conn);
        match quarantine_images(&conn, &ids, &q_root, &req.reason, req.include_dup_group) {
            Ok(r) => r,
            Err(e) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        }
    };
    st.invalidate_emb_cache();
    Json(res).into_response()
}

#[derive(Deserialize)]
struct QuarantineCfgReq {
    quarantine_dir: String,
}

async fn api_ops_quarantine_config(
    State(st): State<Arc<AppState>>,
    Json(req): Json<QuarantineCfgReq>,
) -> Response {
    let qpath = PathBuf::from(req.quarantine_dir.trim());
    if qpath.as_os_str().is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "隔离区路径不能为空");
    }
    let probe = qpath.join("_picdiet_write_probe");
    if let Err(e) = std::fs::create_dir_all(&probe).and_then(|_| std::fs::remove_dir(&probe)) {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("该目录不可写 ({e})。若盘符受保护，请右键以管理员身份运行 picdiet.exe，或在安全软件中放行。"),
        );
    }
    let conn = st.db.lock().unwrap();
    let _ = set_meta(&conn, "quarantine_dir", &qpath.to_string_lossy());
    Json(json!({ "ok": true, "quarantine_dir": qpath.to_string_lossy() })).into_response()
}

#[derive(Deserialize)]
struct HardlinkReq {
    group_ids: Option<Vec<i64>>,
    tier: Option<String>,
    #[serde(default = "default_true")]
    same_ext_only: bool,
}

async fn api_ops_hardlink(
    State(st): State<Arc<AppState>>,
    Json(req): Json<HardlinkReq>,
) -> Response {
    if st.pipe_progress.read().unwrap().running {
        return json_err(StatusCode::CONFLICT, "扫描分析运行中，请先停止或等待完成后再执行硬链接");
    }
    let res = {
        let conn = st.db.lock().unwrap();
        let gids: Vec<i64> = if let Some(list) = req.group_ids {
            list
        } else if let Some(ref tier) = req.tier {
            if tier != "exact" && tier != "strict_visual" {
                return json_err(StatusCode::BAD_REQUEST, "仅支持 exact 或 strict_visual 批量硬链接");
            }
            let mut stmt = conn
                .prepare("SELECT id FROM dup_groups WHERE tier=?1 AND status='pending'")
                .unwrap();
            stmt.query_map(params![tier], |r| r.get::<_, i64>(0))
                .unwrap()
                .flatten()
                .collect()
        } else {
            return json_err(StatusCode::BAD_REQUEST, "请提供 group_ids 或 tier");
        };
        let q_root = st.get_quarantine_dir(&conn);
        match hardlink_dedup_groups(&conn, &gids, &q_root, req.same_ext_only) {
            Ok(r) => r,
            Err(e) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        }
    };
    st.invalidate_emb_cache();
    Json(res).into_response()
}

#[derive(Deserialize)]
struct DismissReq {
    group_id: i64,
}

async fn api_dismiss_group(
    State(st): State<Arc<AppState>>,
    Json(req): Json<DismissReq>,
) -> Response {
    let conn = st.db.lock().unwrap();
    let _ = conn.execute(
        "UPDATE dup_groups SET status='dismissed' WHERE id=?1",
        params![req.group_id],
    );
    Json(json!({ "ok": true, "group_id": req.group_id })).into_response()
}

async fn api_ops_batches(State(st): State<Arc<AppState>>) -> Response {
    let conn = st.db.lock().unwrap();
    let q_root = st.get_quarantine_dir(&conn);
    let mut batches = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT batch_id, action, COALESCE(reason,''), COUNT(*), \
         SUM(CASE WHEN reverted=0 THEN 1 ELSE 0 END), COALESCE(SUM(size_bytes),0), MIN(created_at) \
         FROM operations GROUP BY batch_id, action, reason ORDER BY MIN(created_at) DESC LIMIT 100",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)? as u64,
                r.get::<_, f64>(6)?,
            ))
        }) {
            for (bid, action, reason, op_cnt, active_ops, tot_b, created_at) in rows.flatten() {
                let bdir = q_root.join(&bid);
                batches.push(json!({
                    "batch_id": bid,
                    "action": action,
                    "reason": reason,
                    "op_count": op_cnt,
                    "active_ops": active_ops,
                    "total_bytes": tot_b,
                    "total_human": fmt_bytes(tot_b),
                    "created_at": created_at,
                    "quarantine_exists": bdir.exists(),
                    "quarantine_dir": bdir.to_string_lossy(),
                }));
            }
        }
    }
    Json(json!({ "quarantine_root": q_root.to_string_lossy(), "batches": batches })).into_response()
}

async fn api_ops_undo(
    State(st): State<Arc<AppState>>,
    AxumPath(batch_id): AxumPath<String>,
) -> Response {
    let res = {
        let conn = st.db.lock().unwrap();
        match undo_batch(&conn, &batch_id) {
            Ok(r) => r,
            Err(e) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        }
    };
    st.invalidate_emb_cache();
    Json(res).into_response()
}

async fn api_ops_purge(
    State(st): State<Arc<AppState>>,
    AxumPath(batch_id): AxumPath<String>,
) -> Response {
    if batch_id.contains('/') || batch_id.contains('\\') || batch_id.contains("..") {
        return json_err(StatusCode::BAD_REQUEST, "Invalid batch_id");
    }
    let q_root = {
        let conn = st.db.lock().unwrap();
        st.get_quarantine_dir(&conn)
    };
    let target = q_root.join(&batch_id);
    if !target.exists() {
        return Json(json!({ "batch_id": batch_id, "purged": false, "message": "目录已清空" }))
            .into_response();
    }
    match std::fs::remove_dir_all(&target) {
        Ok(_) => Json(json!({ "batch_id": batch_id, "purged": true })).into_response(),
        Err(e) => json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn api_recompute_dedup(State(st): State<Arc<AppState>>) -> Response {
    if st.pipe_progress.read().unwrap().running {
        return json_err(StatusCode::CONFLICT, "扫描分析运行中，请稍后再试");
    }
    let mut conn = st.db.lock().unwrap();
    match run_deduplication(&mut conn) {
        Ok(s) => Json(s).into_response(),
        Err(e) => json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}
