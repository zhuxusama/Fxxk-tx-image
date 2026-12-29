use anyhow::Result;
use rusqlite::{params, Connection};
use std::collections::HashSet;
use std::path::Path;

const SCHEMA_SQL: &str = r#"
PRAGMA journal_mode=WAL;
PRAGMA synchronous=NORMAL;
PRAGMA foreign_keys=ON;

CREATE TABLE IF NOT EXISTS meta (
    key TEXT PRIMARY KEY,
    value TEXT
);

CREATE TABLE IF NOT EXISTS images (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    path TEXT UNIQUE NOT NULL,
    rel_path TEXT NOT NULL,
    ext TEXT NOT NULL,
    size_bytes INTEGER NOT NULL,
    mtime REAL NOT NULL,
    width INTEGER DEFAULT 0,
    height INTEGER DEFAULT 0,
    is_animated INTEGER DEFAULT 0,
    n_frames INTEGER DEFAULT 1,
    sha256 TEXT,
    dhash TEXT,
    file_index TEXT,
    top_category TEXT,
    top_score REAL DEFAULT 0.0,
    scores_json TEXT,
    status TEXT DEFAULT 'active',
    hardlink_target_id INTEGER,
    quarantine_path TEXT,
    scanned_at REAL
);

CREATE TABLE IF NOT EXISTS embeddings (
    image_id INTEGER PRIMARY KEY,
    dim INTEGER NOT NULL,
    vec BLOB NOT NULL,
    FOREIGN KEY (image_id) REFERENCES images(id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS dup_groups (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    tier TEXT NOT NULL,
    keeper_id INTEGER NOT NULL,
    member_count INTEGER NOT NULL,
    savable_bytes INTEGER NOT NULL,
    same_ext_savable_bytes INTEGER NOT NULL,
    has_cross_ext INTEGER DEFAULT 0,
    avg_sim REAL DEFAULT 1.0,
    max_tile_diff REAL DEFAULT 0.0,
    status TEXT DEFAULT 'pending'
);

CREATE TABLE IF NOT EXISTS dup_members (
    group_id INTEGER NOT NULL,
    image_id INTEGER NOT NULL,
    is_keeper INTEGER DEFAULT 0,
    sim_to_keeper REAL DEFAULT 1.0,
    tile_diff REAL DEFAULT 0.0,
    same_ext INTEGER DEFAULT 1,
    PRIMARY KEY (group_id, image_id),
    FOREIGN KEY (group_id) REFERENCES dup_groups(id) ON DELETE CASCADE,
    FOREIGN KEY (image_id) REFERENCES images(id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS operations (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    batch_id TEXT NOT NULL,
    action TEXT NOT NULL,
    image_id INTEGER,
    original_path TEXT NOT NULL,
    quarantine_path TEXT NOT NULL,
    target_path TEXT,
    size_bytes INTEGER DEFAULT 0,
    reason TEXT,
    created_at REAL NOT NULL,
    reverted INTEGER DEFAULT 0,
    reverted_at REAL
);

CREATE INDEX IF NOT EXISTS idx_images_status ON images(status);
CREATE INDEX IF NOT EXISTS idx_images_cat_score ON images(status, top_category, top_score DESC);
CREATE INDEX IF NOT EXISTS idx_images_cat_size ON images(status, top_category, size_bytes DESC, top_score);
CREATE INDEX IF NOT EXISTS idx_images_ext_size ON images(status, ext, size_bytes DESC);
CREATE INDEX IF NOT EXISTS idx_images_size ON images(status, size_bytes DESC);
CREATE INDEX IF NOT EXISTS idx_images_mtime ON images(status, mtime DESC);
CREATE INDEX IF NOT EXISTS idx_images_sha256 ON images(sha256);
CREATE INDEX IF NOT EXISTS idx_images_dhash ON images(dhash);
CREATE INDEX IF NOT EXISTS idx_dup_groups_tier ON dup_groups(tier, status, same_ext_savable_bytes DESC);
CREATE INDEX IF NOT EXISTS idx_dup_members_img ON dup_members(image_id);
CREATE INDEX IF NOT EXISTS idx_ops_batch ON operations(batch_id, reverted);
"#;

pub fn open_db(path: &Path) -> Result<Connection> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let conn = Connection::open(path)?;
    conn.busy_timeout(std::time::Duration::from_secs(60))?;
    conn.execute_batch(SCHEMA_SQL)?;
    conn.execute_batch("PRAGMA temp_store=MEMORY; PRAGMA cache_size=-65536;")?;
    Ok(conn)
}

/// Fast UI read connection (skips DDL schema checks so UI never contends with active scan writes).
pub fn open_db_fast(path: &Path) -> Result<Connection> {
    if !path.exists() {
        return open_db(path);
    }
    let conn = Connection::open(path)?;
    conn.busy_timeout(std::time::Duration::from_secs(3))?;
    let _ = conn.execute_batch("PRAGMA temp_store=MEMORY; PRAGMA cache_size=-32768;");
    Ok(conn)
}

pub fn set_meta(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO meta(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![key, value],
    )?;
    Ok(())
}

pub fn get_meta(conn: &Connection, key: &str) -> Option<String> {
    conn.query_row("SELECT value FROM meta WHERE key=?1", params![key], |r| {
        r.get::<_, String>(0)
    })
    .ok()
}

/// Encode f32 unit vector as compact int8 quantized bytes (1 byte/dim -> 768 bytes per image!)
/// 2x smaller than fp16 and 4x smaller than fp32 with >0.999 cosine preservation!
pub fn quantize_vec_i8(vec: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(vec.len());
    for &v in vec {
        let q = (v * 127.0).round().clamp(-127.0, 127.0) as i8;
        out.push(q as u8);
    }
    out
}

#[allow(dead_code)]
pub fn dequantize_vec_i8(bytes: &[u8]) -> Vec<f32> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut norm_sq = 0.0f32;
    for &b in bytes {
        let v = (b as i8) as f32 / 127.0;
        norm_sq += v * v;
        out.push(v);
    }
    let inv = 1.0 / norm_sq.sqrt().max(1e-6);
    for v in &mut out {
        *v *= inv;
    }
    out
}

/// Expand image IDs to include all active members of their exact/strict_visual duplicate groups.
pub fn expand_ids_with_dup_groups(conn: &Connection, base_ids: &[i64]) -> Result<Vec<i64>> {
    if base_ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut out: HashSet<i64> = base_ids.iter().copied().collect();
    let mut group_ids: HashSet<i64> = HashSet::new();

    for chunk in base_ids.chunks(500) {
        let ph = vec!["?"; chunk.len()].join(",");
        let sql = format!(
            "SELECT DISTINCT dm.group_id FROM dup_members dm \
             JOIN dup_groups dg ON dg.id = dm.group_id \
             WHERE dm.image_id IN ({ph}) AND dg.tier IN ('exact', 'strict_visual')"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
            r.get::<_, i64>(0)
        })?;
        for gid in rows.flatten() {
            group_ids.insert(gid);
        }
    }

    if !group_ids.is_empty() {
        let gvec: Vec<i64> = group_ids.into_iter().collect();
        for chunk in gvec.chunks(500) {
            let ph = vec!["?"; chunk.len()].join(",");
            let sql = format!(
                "SELECT dm.image_id FROM dup_members dm \
                 JOIN images i ON i.id = dm.image_id \
                 WHERE dm.group_id IN ({ph}) AND i.status = 'active'"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                r.get::<_, i64>(0)
            })?;
            for id in rows.flatten() {
                out.insert(id);
            }
        }
    }

    let mut sorted: Vec<i64> = out.into_iter().collect();
    sorted.sort_unstable();
    Ok(sorted)
}
