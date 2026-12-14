use serde::Serialize;
use std::path::{Path, PathBuf};

pub const IMG_SIZE: u32 = 224;
pub const EMB_DIM: usize = 768;

#[derive(Debug, Clone, Serialize)]
pub struct CategoryDef {
    pub key: &'static str,
    pub label: &'static str,
    pub color: &'static str,
}

pub const CATEGORIES: &[CategoryDef] = &[
    CategoryDef { key: "anime", label: "动漫 / 二次元", color: "#ec4899" },
    CategoryDef { key: "meme", label: "表情包 / 梗图", color: "#f59e0b" },
    CategoryDef { key: "screenshot", label: "截图（聊天 / 软件 / 游戏）", color: "#3b82f6" },
    CategoryDef { key: "document", label: "文字 / 文档 / 二维码", color: "#10b981" },
    CategoryDef { key: "photo", label: "真实照片（生活 / 风景 / 人像）", color: "#8b5cf6" },
    CategoryDef { key: "artwork_3d", label: "3D 渲染 / 游戏立绘 / 海报", color: "#06b6d4" },
];

pub fn category_info(key: &str) -> (&'static str, &'static str) {
    for c in CATEGORIES {
        if c.key == key {
            return (c.label, c.color);
        }
    }
    ("未分类", "#64748b")
}

pub fn is_supported_ext(ext: &str) -> bool {
    matches!(
        ext.to_ascii_lowercase().as_str(),
        ".jpg" | ".jpeg" | ".png" | ".gif" | ".webp" | ".bmp"
    )
}

pub fn ext_quality_rank(ext: &str) -> i32 {
    match ext.to_ascii_lowercase().as_str() {
        ".png" | ".bmp" => 4,
        ".webp" => 3,
        ".jpg" | ".jpeg" => 2,
        ".gif" => 1,
        _ => 0,
    }
}

#[derive(Debug, Clone)]
pub struct AppPaths {
    pub app_dir: PathBuf,
    pub data_dir: PathBuf,
    pub db_path: PathBuf,
    pub thumb_dir: PathBuf,
    pub models_dir: PathBuf,
}

impl AppPaths {
    pub fn discover() -> Self {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

        // If running via `cargo run` inside target/debug or target/release, anchor at repo root
        let app_dir = if exe_dir.join("models").exists() || exe_dir.join("onnxruntime.dll").exists()
        {
            exe_dir
        } else if let Some(parent2) = exe_dir.parent().and_then(|p| p.parent()) {
            if parent2.join("Cargo.toml").exists() {
                parent2.to_path_buf()
            } else {
                exe_dir
            }
        } else {
            exe_dir
        };

        let data_dir = app_dir.join("data");
        let db_path = data_dir.join("picdiet.db");
        let thumb_dir = data_dir.join("thumbs");
        let models_dir = app_dir.join("models");

        let _ = std::fs::create_dir_all(&data_dir);
        let _ = std::fs::create_dir_all(&thumb_dir);
        let _ = std::fs::create_dir_all(&models_dir);

        Self {
            app_dir,
            data_dir,
            db_path,
            thumb_dir,
            models_dir,
        }
    }

    pub fn default_quarantine_for(&self, target_dir: &Path) -> PathBuf {
        // Place quarantine beside target folder on the SAME volume for instant O(1) atomic moves
        if let Some(parent) = target_dir.parent() {
            if parent.parent().is_some() {
                // Avoid placing directly in drive root (e.g., D:\) to dodge root ACL restrictions
                return parent.join("_PicDiet_Quarantine");
            }
        }
        self.data_dir.join("quarantine")
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct DirPreset {
    pub label: String,
    pub path: String,
    pub exists: bool,
}

/// Auto-detect common QQ, WeChat, Telegram, and user image folders across drives.
pub fn detect_image_presets() -> Vec<DirPreset> {
    let mut presets: Vec<DirPreset> = Vec::new();
    let mut seen = std::collections::HashSet::<String>::new();

    let mut push_unique = |label: String, p: PathBuf| {
        if !p.exists() || !p.is_dir() {
            return;
        }
        let s = p.to_string_lossy().to_string();
        if seen.insert(s.to_ascii_lowercase()) {
            presets.push(DirPreset {
                label,
                path: s,
                exists: true,
            });
        }
    };

    // Candidate roots where users commonly store Tencent / WeChat data
    let mut tencent_roots: Vec<PathBuf> = Vec::new();
    if let Some(doc) = dirs::document_dir() {
        tencent_roots.push(doc.join("Tencent Files"));
        tencent_roots.push(doc.join("WeChat Files"));
        tencent_roots.push(doc.join("xwechat_files"));
    }
    for drive in ["D:\\", "E:\\", "C:\\", "F:\\"] {
        let base = PathBuf::from(drive);
        if !base.exists() {
            continue;
        }
        tencent_roots.push(base.join("Tencent Files"));
        tencent_roots.push(base.join("Tencent Files").join("Tencent Files"));
        tencent_roots.push(base.join("WeChat Files"));
        tencent_roots.push(base.join("xwechat_files"));
        tencent_roots.push(base.join("weixin"));
    }

    for root in tencent_roots {
        if !root.exists() {
            continue;
        }
        if let Ok(rd) = std::fs::read_dir(&root) {
            for entry in rd.flatten() {
                let p = entry.path();
                if !p.is_dir() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().to_string();
                // QQ classic account directory (digits)
                if name.len() >= 5 && name.chars().all(|c| c.is_ascii_digit()) {
                    let g2 = p.join("Image").join("Group2");
                    if g2.exists() {
                        push_unique(format!("QQ 群图 Group2 ({name})"), g2);
                    }
                    let c2c = p.join("Image").join("C2C");
                    if c2c.exists() {
                        push_unique(format!("QQ 私聊 C2C ({name})"), c2c);
                    }
                    let nt_pic = p.join("nt_qq").join("nt_data").join("Pic");
                    if nt_pic.exists() {
                        push_unique(format!("NTQQ 图片 ({name})"), nt_pic);
                    }
                }
                // WeChat account directory
                let wx_img = p.join("FileStorage").join("Image");
                if wx_img.exists() {
                    push_unique(format!("微信图片 ({name})"), wx_img);
                }
            }
        }
    }

    if let Some(pic) = dirs::picture_dir() {
        push_unique("系统图片库 (Pictures)".to_string(), pic);
    }
    if let Some(dl) = dirs::download_dir() {
        push_unique("下载文件夹 (Downloads)".to_string(), dl);
    }

    presets
}

pub fn fmt_bytes(n: u64) -> String {
    let mut val = n as f64;
    for unit in ["B", "KB", "MB", "GB", "TB"] {
        if val < 1024.0 {
            return if unit == "B" {
                format!("{n} B")
            } else {
                format!("{val:.2} {unit}")
            };
        }
        val /= 1024.0;
    }
    format!("{val:.2} PB")
}
