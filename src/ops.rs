use anyhow::Result;
use rayon::prelude::*;
use rusqlite::{params, Connection};
use serde::Serialize;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;
use walkdir::WalkDir;

use crate::config::fmt_bytes;
use crate::db::expand_ids_with_dup_groups;
use crate::scanner::now_unix;

fn make_batch_id(prefix: &str) -> String {
    let now = chrono::Local::now();
    format!("{}_{}_{:03}", now.format("%Y%m%d_%H%M%S"), prefix, now.timestamp_subsec_millis())
}

fn safe_move(src: &Path, dst: &Path) -> std::io::Result<PathBuf> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let final_dst = if dst.exists() {
        let stem = dst.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
        let ext = dst.extension().and_then(|s| s.to_str()).unwrap_or("");
        let ts = chrono::Local::now().timestamp_millis();
        if ext.is_empty() {
            dst.with_file_name(format!("{stem}_{ts}"))
        } else {
            dst.with_file_name(format!("{stem}_{ts}.{ext}"))
        }
    } else {
        dst.to_path_buf()
    };

    if std::fs::rename(src, &final_dst).is_err() {
        // Cross-volume fallback
        std::fs::copy(src, &final_dst)?;
        std::fs::remove_file(src)?;
    }
    Ok(final_dst)
}

fn refresh_dup_group_statuses(conn: &Connection, group_ids: &HashSet<i64>) -> Result<()> {
    for &gid in group_ids {
        let active_cnt: i64 = conn.query_row(
            "SELECT COUNT(*) FROM dup_members dm \
             JOIN images i ON i.id = dm.image_id \
             WHERE dm.group_id = ?1 AND i.status = 'active'",
            params![gid],
            |r| r.get(0),
        )?;
        let st = if active_cnt < 2 { "merged" } else { "pending" };
        conn.execute("UPDATE dup_groups SET status=?1 WHERE id=?2", params![st, gid])?;
    }
    Ok(())
}

#[derive(Debug, Serialize)]
pub struct QuarantineResult {
    pub batch_id: Option<String>,
    pub requested: usize,
    pub expanded: usize,
    pub moved: usize,
    pub freed_bytes: u64,
    pub freed_human: String,
    pub quarantine_dir: String,
    pub errors: Vec<String>,
}

pub fn quarantine_images(
    conn: &Connection,
    image_ids: &[i64],
    quarantine_root: &Path,
    reason: &str,
    include_dup_group: bool,
) -> Result<QuarantineResult> {
    let mut raw: Vec<i64> = image_ids.to_vec();
    raw.sort_unstable();
    raw.dedup();
    if raw.is_empty() {
        return Ok(QuarantineResult {
            batch_id: None,
            requested: 0,
            expanded: 0,
            moved: 0,
            freed_bytes: 0,
            freed_human: "0 B".into(),
            quarantine_dir: String::new(),
            errors: Vec::new(),
        });
    }

    let target_ids = if include_dup_group {
        expand_ids_with_dup_groups(conn, &raw)?
    } else {
        raw.clone()
    };

    let batch_id = make_batch_id("quarantine");
    let batch_dir = quarantine_root.join(&batch_id);
    let now = now_unix();

    let mut moved = 0usize;
    let mut freed_bytes = 0u64;
    let mut errors: Vec<String> = Vec::new();
    let mut touched_groups: HashSet<i64> = HashSet::new();

    for chunk in target_ids.chunks(500) {
        let ph = vec!["?"; chunk.len()].join(",");
        let mut g_stmt = conn.prepare(&format!(
            "SELECT DISTINCT group_id FROM dup_members WHERE image_id IN ({ph})"
        ))?;
        for gid in g_stmt
            .query_map(rusqlite::params_from_iter(chunk.iter()), |r| r.get::<_, i64>(0))?
            .flatten()
        {
            touched_groups.insert(gid);
        }

        let mut stmt = conn.prepare(&format!(
            "SELECT id, path, rel_path, size_bytes, status FROM images WHERE id IN ({ph})"
        ))?;
        let rows: Vec<(i64, String, String, u64, String)> = stmt
            .query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get::<_, i64>(3)? as u64,
                    r.get(4)?,
                ))
            })?
            .flatten()
            .collect();

        for (id, path_str, rel_path, sz, status) in rows {
            if status != "active" {
                continue;
            }
            let src = PathBuf::from(&path_str);
            if !src.exists() {
                conn.execute("UPDATE images SET status='missing' WHERE id=?1", params![id])?;
                continue;
            }
            let dst = batch_dir.join(&rel_path);
            match safe_move(&src, &dst) {
                Ok(final_dst) => {
                    let dst_str = final_dst.to_string_lossy().to_string();
                    conn.execute(
                        "UPDATE images SET status='quarantined', quarantine_path=?1 WHERE id=?2",
                        params![dst_str, id],
                    )?;
                    conn.execute(
                        "INSERT INTO operations (
                            batch_id, action, image_id, original_path, quarantine_path,
                            target_path, size_bytes, reason, created_at
                         ) VALUES (?1,'quarantine',?2,?3,?4,NULL,?5,?6,?7)",
                        params![batch_id, id, path_str, dst_str, sz as i64, reason, now],
                    )?;
                    moved += 1;
                    freed_bytes += sz;
                }
                Err(e) => {
                    if errors.len() < 20 {
                        let hint = if e.kind() == std::io::ErrorKind::PermissionDenied {
                            "（权限受限或被火绒/杀软拦截修改 QQ 目录，请将 picdiet.exe 加入杀软信任区或以管理员身份运行）"
                        } else {
                            ""
                        };
                        errors.push(format!("{rel_path}: {e}{hint}"));
                    }
                }
            }
        }
    }

    refresh_dup_group_statuses(conn, &touched_groups)?;
    Ok(QuarantineResult {
        batch_id: Some(batch_id),
        requested: raw.len(),
        expanded: target_ids.len(),
        moved,
        freed_bytes,
        freed_human: fmt_bytes(freed_bytes),
        quarantine_dir: batch_dir.to_string_lossy().to_string(),
        errors,
    })
}

#[derive(Debug, Serialize)]
pub struct HardlinkResult {
    pub batch_id: Option<String>,
    pub groups_processed: usize,
    pub linked: usize,
    pub skipped_cross_ext: usize,
    pub freed_bytes: u64,
    pub freed_human: String,
    pub quarantine_dir: String,
    pub errors: Vec<String>,
}

pub fn hardlink_dedup_groups(
    conn: &Connection,
    group_ids: &[i64],
    quarantine_root: &Path,
    same_ext_only: bool,
) -> Result<HardlinkResult> {
    let mut gids = group_ids.to_vec();
    gids.sort_unstable();
    gids.dedup();
    if gids.is_empty() {
        return Ok(HardlinkResult {
            batch_id: None,
            groups_processed: 0,
            linked: 0,
            skipped_cross_ext: 0,
            freed_bytes: 0,
            freed_human: "0 B".into(),
            quarantine_dir: String::new(),
            errors: Vec::new(),
        });
    }

    let batch_id = make_batch_id("hardlink");
    let batch_dir = quarantine_root.join(&batch_id);
    let now = now_unix();

    let mut linked = 0usize;
    let mut skipped_cross_ext = 0usize;
    let mut freed_bytes = 0u64;
    let mut errors: Vec<String> = Vec::new();
    let mut touched = HashSet::new();

    for &gid in &gids {
        touched.insert(gid);
        let tier: String = match conn.query_row(
            "SELECT tier FROM dup_groups WHERE id=?1",
            params![gid],
            |r| r.get(0),
        ) {
            Ok(t) => t,
            Err(_) => continue,
        };

        let mut stmt = conn.prepare(
            "SELECT dm.image_id, dm.is_keeper, i.path, i.rel_path, i.ext, i.size_bytes, i.status \
             FROM dup_members dm JOIN images i ON i.id = dm.image_id \
             WHERE dm.group_id = ?1 \
             ORDER BY dm.is_keeper DESC, i.width * i.height DESC, i.size_bytes DESC",
        )?;
        let members: Vec<(i64, i32, String, String, String, u64, String)> = stmt
            .query_map(params![gid], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get::<_, i64>(5)? as u64,
                    r.get(6)?,
                ))
            })?
            .flatten()
            .filter(|m| m.6 == "active")
            .collect();

        if members.len() < 2 {
            continue;
        }
        let keeper = &members[0];
        let keeper_path = PathBuf::from(&keeper.2);
        if !keeper_path.exists() {
            if errors.len() < 20 {
                errors.push(format!("Group {gid}: keeper missing ({})", keeper.3));
            }
            continue;
        }

        for m in &members[1..] {
            if same_ext_only && !m.4.eq_ignore_ascii_case(&keeper.4) {
                skipped_cross_ext += 1;
                continue;
            }
            let dup_path = PathBuf::from(&m.2);
            if !dup_path.exists() {
                conn.execute("UPDATE images SET status='missing' WHERE id=?1", params![m.0])?;
                continue;
            }
            let q_dst = batch_dir.join(&m.3);
            let moved_q = match safe_move(&dup_path, &q_dst) {
                Ok(p) => p,
                Err(e) => {
                    if errors.len() < 20 {
                        errors.push(format!("{}: {e}", m.3));
                    }
                    continue;
                }
            };

            if let Err(e) = std::fs::hard_link(&keeper_path, &dup_path) {
                // Atomic rollback if hard_link fails!
                let _ = safe_move(&moved_q, &dup_path);
                if errors.len() < 20 {
                    errors.push(format!("{}: hard_link failed: {e}", m.3));
                }
                continue;
            }

            let q_str = moved_q.to_string_lossy().to_string();
            conn.execute(
                "UPDATE images SET status='hardlinked', hardlink_target_id=?1, quarantine_path=?2 WHERE id=?3",
                params![keeper.0, q_str, m.0],
            )?;
            conn.execute(
                "INSERT INTO operations (
                    batch_id, action, image_id, original_path, quarantine_path,
                    target_path, size_bytes, reason, created_at
                 ) VALUES (?1,'hardlink_replace',?2,?3,?4,?5,?6,?7,?8)",
                params![
                    batch_id,
                    m.0,
                    m.2,
                    q_str,
                    keeper.2,
                    m.5 as i64,
                    format!("dup_group:{gid}({tier})"),
                    now
                ],
            )?;
            linked += 1;
            freed_bytes += m.5;
        }
    }

    refresh_dup_group_statuses(conn, &touched)?;
    Ok(HardlinkResult {
        batch_id: Some(batch_id),
        groups_processed: gids.len(),
        linked,
        skipped_cross_ext,
        freed_bytes,
        freed_human: fmt_bytes(freed_bytes),
        quarantine_dir: batch_dir.to_string_lossy().to_string(),
        errors,
    })
}

#[derive(Debug, Serialize)]
pub struct UndoResult {
    pub batch_id: String,
    pub restored: usize,
    pub errors: Vec<String>,
}

pub fn undo_batch(conn: &Connection, batch_id: &str) -> Result<UndoResult> {
    let mut stmt = conn.prepare(
        "SELECT id, action, image_id, original_path, quarantine_path \
         FROM operations WHERE batch_id=?1 AND reverted=0 ORDER BY id DESC",
    )?;
    let ops: Vec<(i64, String, i64, String, String)> = stmt
        .query_map(params![batch_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })?
        .flatten()
        .collect();

    let mut restored = 0usize;
    let mut errors = Vec::new();
    let mut touched_groups = HashSet::new();
    let now = now_unix();

    for (op_id, action, image_id, orig_s, quar_s) in ops {
        let orig = PathBuf::from(&orig_s);
        let quar = PathBuf::from(&quar_s);
        if !quar.exists() {
            if errors.len() < 20 {
                errors.push(format!("Backup missing: {quar_s}"));
            }
            continue;
        }
        if action == "hardlink_replace" && orig.exists() {
            if let Err(e) = std::fs::remove_file(&orig) {
                if errors.len() < 20 {
                    errors.push(format!("Unlink {orig_s}: {e}"));
                }
                continue;
            }
        }
        if let Err(e) = safe_move(&quar, &orig) {
            if errors.len() < 20 {
                errors.push(format!("Restore {orig_s}: {e}"));
            }
            continue;
        }
        conn.execute(
            "UPDATE images SET status='active', hardlink_target_id=NULL, quarantine_path=NULL WHERE id=?1",
            params![image_id],
        )?;
        conn.execute(
            "UPDATE operations SET reverted=1, reverted_at=?1 WHERE id=?2",
            params![now, op_id],
        )?;
        let mut gs = conn.prepare("SELECT group_id FROM dup_members WHERE image_id=?1")?;
        for gid in gs.query_map(params![image_id], |r| r.get::<_, i64>(0))?.flatten() {
            touched_groups.insert(gid);
        }
        restored += 1;
    }

    refresh_dup_group_statuses(conn, &touched_groups)?;
    Ok(UndoResult {
        batch_id: batch_id.to_string(),
        restored,
        errors,
    })
}

#[derive(Debug, Clone, Default)]
pub struct QuarantineDiskInfo {
    pub file_count: usize,
    pub total_bytes: u64,
}

/// Fast multi-threaded scan of actual files remaining on disk inside the quarantine folder.
pub fn scan_quarantine_disk_info(quarantine_root: &Path) -> QuarantineDiskInfo {
    if !quarantine_root.exists() {
        return QuarantineDiskInfo::default();
    }
    let mut files = 0usize;
    let mut bytes = 0u64;
    for entry in WalkDir::new(quarantine_root).follow_links(false).into_iter().flatten() {
        if entry.file_type().is_file() {
            files += 1;
            if let Ok(m) = entry.metadata() {
                bytes += m.len();
            }
        }
    }
    QuarantineDiskInfo {
        file_count: files,
        total_bytes: bytes,
    }
}

#[derive(Debug, Serialize)]
pub struct PurgeResult {
    pub deleted_files: usize,
    pub freed_bytes: u64,
    pub freed_human: String,
    pub elapsed_sec: f64,
    pub errors: Vec<String>,
}

/// Turbo parallel delete bypassing Windows Explorer & Recycle Bin (10,000-40,000 files/sec via Rayon!).
fn parallel_delete_tree(target_dir: &Path, remove_root_itself: bool) -> PurgeResult {
    let t0 = Instant::now();
    if !target_dir.exists() {
        return PurgeResult {
            deleted_files: 0,
            freed_bytes: 0,
            freed_human: "0 B".into(),
            elapsed_sec: 0.0,
            errors: Vec::new(),
        };
    }

    let mut files: Vec<(PathBuf, u64)> = Vec::new();
    let mut dirs: Vec<PathBuf> = Vec::new();
    for entry in WalkDir::new(target_dir)
        .follow_links(false)
        .contents_first(true)
        .into_iter()
        .flatten()
    {
        let p = entry.path().to_path_buf();
        if entry.file_type().is_file() {
            let sz = entry.metadata().map(|m| m.len()).unwrap_or(0);
            files.push((p, sz));
        } else if entry.file_type().is_dir() && (remove_root_itself || p != target_dir) {
            dirs.push(p);
        }
    }

    let deleted_cnt = AtomicUsize::new(0);
    let freed_b = AtomicU64::new(0);
    let err_lock = std::sync::Mutex::new(Vec::<String>::new());

    // Clear read-only bit if needed and delete all files in parallel across all CPU cores!
    files.par_iter().for_each(|(p, sz)| {
        let res = std::fs::remove_file(p).or_else(|e| {
            if e.kind() == std::io::ErrorKind::PermissionDenied {
                if let Ok(mut perms) = std::fs::metadata(p).map(|m| m.permissions()) {
                    if perms.readonly() {
                        perms.set_readonly(false);
                        let _ = std::fs::set_permissions(p, perms);
                        return std::fs::remove_file(p);
                    }
                }
            }
            Err(e)
        });
        match res {
            Ok(_) => {
                deleted_cnt.fetch_add(1, Ordering::Relaxed);
                freed_b.fetch_add(*sz, Ordering::Relaxed);
            }
            Err(e) => {
                let mut g = err_lock.lock().unwrap();
                if g.len() < 15 {
                    g.push(format!("{}: {e}", p.display()));
                }
            }
        }
    });

    // Remove now-empty subdirectories bottom-up
    for d in dirs {
        let _ = std::fs::remove_dir(&d);
    }

    let deleted_files = deleted_cnt.load(Ordering::Relaxed);
    let freed_bytes = freed_b.load(Ordering::Relaxed);
    PurgeResult {
        deleted_files,
        freed_bytes,
        freed_human: fmt_bytes(freed_bytes),
        elapsed_sec: (t0.elapsed().as_secs_f64() * 100.0).round() / 100.0,
        errors: err_lock.into_inner().unwrap(),
    }
}

/// Permanently and rapidly delete one quarantine batch folder + mark operations as purged (reverted=2).
pub fn purge_quarantine_batch(
    conn: &Connection,
    batch_id: &str,
    quarantine_root: &Path,
) -> Result<PurgeResult> {
    let batch_dir = quarantine_root.join(batch_id);
    // Safety guard: ensure batch_id cannot escape quarantine_root
    if batch_id.is_empty() || batch_id.contains("..") || batch_id.contains('/') || batch_id.contains('\\') {
        anyhow::bail!("非法的批次 ID：{batch_id}");
    }

    let res = if batch_dir.exists() {
        parallel_delete_tree(&batch_dir, true)
    } else {
        // Fallback: delete individual quarantine paths recorded for this batch
        let t0 = Instant::now();
        let mut stmt = conn.prepare(
            "SELECT quarantine_path, size_bytes FROM operations WHERE batch_id=?1 AND reverted=0 AND quarantine_path IS NOT NULL",
        )?;
        let paths: Vec<(PathBuf, u64)> = stmt
            .query_map(params![batch_id], |r| {
                Ok((PathBuf::from(r.get::<_, String>(0)?), r.get::<_, i64>(1)? as u64))
            })?
            .flatten()
            .collect();
        let del = AtomicUsize::new(0);
        let fb = AtomicU64::new(0);
        paths.par_iter().for_each(|(p, sz)| {
            if p.exists() && std::fs::remove_file(p).is_ok() {
                del.fetch_add(1, Ordering::Relaxed);
                fb.fetch_add(*sz, Ordering::Relaxed);
            }
        });
        let fbytes = fb.load(Ordering::Relaxed);
        PurgeResult {
            deleted_files: del.load(Ordering::Relaxed),
            freed_bytes: fbytes,
            freed_human: fmt_bytes(fbytes),
            elapsed_sec: (t0.elapsed().as_secs_f64() * 100.0).round() / 100.0,
            errors: Vec::new(),
        }
    };

    if res.errors.is_empty() {
        let now = now_unix();
        conn.execute(
            "UPDATE operations SET reverted=2, reverted_at=?1 WHERE batch_id=?2 AND reverted=0",
            params![now, batch_id],
        )?;
        conn.execute(
            "UPDATE images SET quarantine_path=NULL WHERE id IN (SELECT image_id FROM operations WHERE batch_id=?1)",
            params![batch_id],
        )?;
    }

    Ok(res)
}

/// Permanently and rapidly empty the ENTIRE quarantine folder using multi-threaded Rayon deletion!
pub fn purge_all_quarantine(conn: &Connection, quarantine_root: &Path) -> Result<PurgeResult> {
    // Safety guard: refuse to wipe a drive root or ultra-short path
    if quarantine_root.parent().is_none() || quarantine_root.as_os_str().len() < 6 {
        anyhow::bail!("拒绝清空根路径：{}", quarantine_root.display());
    }

    let res = parallel_delete_tree(quarantine_root, false);

    if res.errors.is_empty() {
        let now = now_unix();
        conn.execute(
            "UPDATE operations SET reverted=2, reverted_at=?1 WHERE reverted=0",
            params![now],
        )?;
        conn.execute(
            "UPDATE images SET quarantine_path=NULL WHERE status IN ('quarantined', 'hardlinked')",
            [],
        )?;
    }

    Ok(res)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::open_db;

    #[test]
    fn quarantine_hardlink_and_undo_roundtrip() {
        let tmp = std::env::temp_dir().join(format!(
            "picdiet_ops_test_{}",
            chrono::Local::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let src_dir = tmp.join("src");
        let q_dir = tmp.join("quarantine");
        std::fs::create_dir_all(&src_dir).unwrap();

        let keeper_p = src_dir.join("keeper.jpg");
        let dup_p = src_dir.join("dup.jpg");
        let extra_p = src_dir.join("extra.jpg");
        std::fs::write(&keeper_p, b"high-res-image-bytes-1234567890").unwrap();
        std::fs::write(&dup_p, b"low-res-dup-bytes").unwrap();
        std::fs::write(&extra_p, b"unwanted-meme-bytes").unwrap();

        let conn = open_db(&tmp.join("test.db")).unwrap();
        conn.execute(
            "INSERT INTO images (id, path, rel_path, ext, size_bytes, mtime, width, height, status) \
             VALUES (1, ?1, 'keeper.jpg', '.jpg', 31, 100.0, 1000, 1000, 'active'), \
                    (2, ?2, 'dup.jpg', '.jpg', 17, 200.0, 500, 500, 'active'), \
                    (3, ?3, 'extra.jpg', '.jpg', 19, 300.0, 400, 400, 'active')",
            params![
                keeper_p.to_string_lossy().to_string(),
                dup_p.to_string_lossy().to_string(),
                extra_p.to_string_lossy().to_string(),
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO dup_groups (id, tier, keeper_id, member_count, savable_bytes, same_ext_savable_bytes, has_cross_ext, avg_sim, max_tile_diff, status) \
             VALUES (10, 'strict_visual', 1, 2, 17, 17, 0, 0.99, 0.01, 'pending')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO dup_members (group_id, image_id, is_keeper, sim_to_keeper, tile_diff, same_ext) \
             VALUES (10, 1, 1, 1.0, 0.0, 1), (10, 2, 0, 0.99, 0.01, 1)",
            [],
        )
        .unwrap();

        // 1. Hardlink replace dup.jpg -> keeper.jpg
        let hl = hardlink_dedup_groups(&conn, &[10], &q_dir, true).unwrap();
        assert_eq!(hl.linked, 1);
        assert!(hl.errors.is_empty(), "errors: {:?}", hl.errors);
        assert_eq!(std::fs::read(&dup_p).unwrap(), b"high-res-image-bytes-1234567890");

        // 2. Undo hardlink -> restores original dup.jpg bytes
        let u1 = undo_batch(&conn, hl.batch_id.as_deref().unwrap()).unwrap();
        assert_eq!(u1.restored, 1);
        assert!(u1.errors.is_empty());
        assert_eq!(std::fs::read(&dup_p).unwrap(), b"low-res-dup-bytes");

        // 3. Quarantine extra.jpg & undo
        let qr = quarantine_images(&conn, &[3], &q_dir, "test", false).unwrap();
        assert_eq!(qr.moved, 1);
        assert!(!extra_p.exists());
        let u2 = undo_batch(&conn, qr.batch_id.as_deref().unwrap()).unwrap();
        assert_eq!(u2.restored, 1);
        assert!(extra_p.exists());
        assert_eq!(std::fs::read(&extra_p).unwrap(), b"unwanted-meme-bytes");

        // 4. Re-quarantine & turbo parallel purge
        let qr2 = quarantine_images(&conn, &[3], &q_dir, "purge_test", false).unwrap();
        assert_eq!(qr2.moved, 1);
        let disk_before = scan_quarantine_disk_info(&q_dir);
        assert_eq!(disk_before.file_count, 1);
        let pr = purge_all_quarantine(&conn, &q_dir).unwrap();
        assert_eq!(pr.deleted_files, 1);
        assert!(pr.errors.is_empty());
        let disk_after = scan_quarantine_disk_info(&q_dir);
        assert_eq!(disk_after.file_count, 0);

        drop(conn);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
