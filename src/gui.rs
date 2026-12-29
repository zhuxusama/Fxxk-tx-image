use eframe::egui::{
    self, Align, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, Frame, Id, Layout,
    Margin, RichText, ScrollArea, Sense, Stroke, TextureHandle, TextureOptions, Vec2,
};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use crate::ai::TextSearchEngine;
use crate::config::{detect_image_presets, fmt_bytes, AppPaths, DirPreset, CATEGORIES};
use crate::db::{open_db, open_db_fast};
use crate::ops::{
    delete_images_directly, hardlink_dedup_groups, purge_all_quarantine, purge_quarantine_batch,
    quarantine_images, scan_quarantine_disk_info, undo_batch, OpProgress, QuarantineDiskInfo,
};
use crate::queries::{
    current_quarantine_dir, fetch_all_pending_dedup_group_ids, fetch_dedup_groups,
    fetch_filtered_ids, fetch_images, fetch_operations, fetch_stats, format_unix_ts,
    load_embedding_matrix, save_quarantine_dir, search_images_by_text, test_quarantine_writable,
    CompactEmbMatrix, DashboardStats, DedupPageResult, ImageFilter, ImageItem, ImagePageResult,
    OpBatchItem, SearchResult,
};
use crate::scanner::{run_scan_pipeline, PipelineProgress};
use crate::thumbs::{decode_preview_frames, PreviewDecoded, ThumbManager};

// Palette (Slate / Indigo Dark Native Desktop Theme)
const BG_CANVAS: Color32 = Color32::from_rgb(15, 23, 42);
const BG_SIDEBAR: Color32 = Color32::from_rgb(17, 24, 39);
const BG_CARD: Color32 = Color32::from_rgb(30, 41, 59);
const BG_CARD_ALT: Color32 = Color32::from_rgb(23, 33, 52);
const BORDER_COLOR: Color32 = Color32::from_rgb(51, 65, 85);
const TEXT_PRIMARY: Color32 = Color32::from_rgb(241, 245, 249);
const TEXT_MUTED: Color32 = Color32::from_rgb(148, 163, 184);
const ACCENT: Color32 = Color32::from_rgb(99, 102, 241);
const SUCCESS: Color32 = Color32::from_rgb(16, 185, 129);
const WARNING: Color32 = Color32::from_rgb(245, 158, 11);
const DANGER: Color32 = Color32::from_rgb(239, 68, 68);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveTab {
    Dashboard,
    Scan,
    Browse,
    Search,
    Dedup,
    Quarantine,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToastKind {
    Info,
    Success,
    Error,
}

struct ToastMsg {
    text: String,
    kind: ToastKind,
    expires_at: Instant,
}

#[derive(Clone)]
enum ConfirmAction {
    QuarantineIds {
        ids: Vec<i64>,
        reason: String,
        include_dup_group: bool,
    },
    QuarantineFiltered {
        filter: ImageFilter,
        include_dup_group: bool,
    },
    DirectDeleteIds {
        ids: Vec<i64>,
        include_dup_group: bool,
    },
    DirectDeleteFiltered {
        filter: ImageFilter,
        include_dup_group: bool,
    },
    HardlinkGroups {
        group_ids: Vec<i64>,
        same_ext_only: bool,
    },
    HardlinkAllTier {
        tier: String,
        same_ext_only: bool,
    },
    UndoBatch {
        batch_id: String,
    },
    PurgeBatch {
        batch_id: String,
    },
    PurgeAllQuarantine,
}

struct ConfirmModal {
    title: String,
    body: String,
    confirm_label: String,
    danger: bool,
    action: ConfirmAction,
}

/// Open a file or directory using the OS default viewer on a background thread.
/// On Windows, initializes COM STA + calls Win32 `ShellExecuteW` directly — ZERO `powershell.exe`,
/// ZERO UI freeze, and 100% immune to `$`, `%`, `[`, `]`, `{`, `}` in QQ filenames!
fn open_path_async(path: PathBuf) {
    std::thread::spawn(move || {
        #[cfg(target_os = "windows")]
        {
            use std::ffi::OsStr;
            use std::os::windows::ffi::OsStrExt;
            #[link(name = "ole32")]
            extern "system" {
                fn CoInitializeEx(pv_reserved: *mut core::ffi::c_void, dw_coinit: u32) -> i32;
                fn CoUninitialize();
            }
            #[link(name = "shell32")]
            extern "system" {
                fn ShellExecuteW(
                    hwnd: *mut core::ffi::c_void,
                    lp_operation: *const u16,
                    lp_file: *const u16,
                    lp_parameters: *const u16,
                    lp_directory: *const u16,
                    n_show_cmd: i32,
                ) -> isize;
            }
            let op: Vec<u16> = OsStr::new("open").encode_wide().chain(Some(0)).collect();
            let file: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
            unsafe {
                // COINIT_APARTMENTTHREADED (0x2) | COINIT_DISABLE_OLE1DDE (0x4)
                let hr = CoInitializeEx(core::ptr::null_mut(), 0x2 | 0x4);
                ShellExecuteW(
                    core::ptr::null_mut(),
                    op.as_ptr(),
                    file.as_ptr(),
                    core::ptr::null(),
                    core::ptr::null(),
                    1, // SW_SHOWNORMAL
                );
                if hr >= 0 {
                    CoUninitialize();
                }
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = open::that_detached(&path);
        }
    });
}

/// Reveal and highlight a file inside Windows Explorer using official Win32 `SHOpenFolderAndSelectItems`.
/// Never spawns `explorer.exe` with `CREATE_NO_WINDOW` (which causes 0xc0000142) and never breaks on
/// spaces, commas, `$`, `{`, `}`, `[`, `]`, `%` in QQ filenames!
fn reveal_in_explorer_async(path: PathBuf) {
    std::thread::spawn(move || {
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::ffi::OsStrExt;
            #[link(name = "ole32")]
            extern "system" {
                fn CoInitializeEx(pv_reserved: *mut core::ffi::c_void, dw_coinit: u32) -> i32;
                fn CoUninitialize();
            }
            #[link(name = "shell32")]
            extern "system" {
                fn ILCreateFromPathW(psz_path: *const u16) -> *mut core::ffi::c_void;
                fn ILFree(pidl: *mut core::ffi::c_void);
                fn SHOpenFolderAndSelectItems(
                    pidl_folder: *const core::ffi::c_void,
                    cidl: u32,
                    apidl: *const *const core::ffi::c_void,
                    dw_flags: u32,
                ) -> i32;
            }
            // Normalize forward slashes to backslashes for Windows Shell PIDL resolution
            let norm = path.to_string_lossy().replace('/', "\\");
            let wide: Vec<u16> = std::ffi::OsStr::new(&norm)
                .encode_wide()
                .chain(Some(0))
                .collect();
            unsafe {
                let hr = CoInitializeEx(core::ptr::null_mut(), 0x2 | 0x4);
                let pidl = ILCreateFromPathW(wide.as_ptr());
                if !pidl.is_null() {
                    SHOpenFolderAndSelectItems(pidl, 0, core::ptr::null(), 0);
                    ILFree(pidl);
                } else if let Some(parent) = path.parent() {
                    open_path_async(parent.to_path_buf());
                }
                if hr >= 0 {
                    CoUninitialize();
                }
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            if let Some(parent) = path.parent() {
                let _ = open::that_detached(parent);
            }
        }
    });
}

struct PreviewModal {
    items: Vec<ImageItem>,
    index: usize,
    loaded_id: i64,
    loading: bool,
    frames: Vec<(TextureHandle, Duration)>,
    cur_frame: usize,
    next_frame_at: Instant,
    paused: bool,
    truncated: bool,
    /// None = Fit to viewport; Some(z) = explicit zoom multiplier (1.0 = 100% native pixels)
    explicit_zoom: Option<f32>,
    pan: Vec2,
}

enum BgEvent {
    SearchDone(Result<SearchResult, String>),
    OpDone {
        ok: bool,
        message: String,
        refresh_all: bool,
    },
    PreviewLoaded {
        id: i64,
        decoded: Option<PreviewDecoded>,
    },
    QuarantineDiskScanned(QuarantineDiskInfo),
}

pub fn run_native_app(paths: AppPaths) -> anyhow::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("PicDiet · 纯 Rust 本地 AI 图库瘦身 & 无损硬链接去重")
            .with_inner_size([1360.0, 860.0])
            .with_min_inner_size([960.0, 640.0])
            .with_drag_and_drop(true),
        ..Default::default()
    };

    eframe::run_native(
        "PicDiet",
        options,
        Box::new(move |cc| {
            configure_fonts(&cc.egui_ctx);
            configure_style(&cc.egui_ctx);
            Ok(Box::new(PicDietApp::new(paths, cc.egui_ctx.clone())))
        }),
    )
    .map_err(|e| anyhow::anyhow!("Native GUI error: {e}"))
}

fn configure_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();

    #[cfg(target_os = "windows")]
    let candidates = [
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\msyh.ttf",
        r"C:\Windows\Fonts\simhei.ttf",
        r"C:\Windows\Fonts\simsun.ttc",
    ];
    #[cfg(target_os = "macos")]
    let candidates = [
        "/System/Library/Fonts/PingFang.ttc",
        "/System/Library/Fonts/STHeiti Medium.ttc",
        "/System/Library/Fonts/Hiragino Sans GB.ttc",
    ];
    #[cfg(all(unix, not(target_os = "macos")))]
    let candidates = [
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
        "/usr/share/fonts/truetype/droid/DroidSansFallbackFull.ttf",
    ];

    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            fonts
                .font_data
                .insert("system_cjk".to_owned(), Arc::new(FontData::from_owned(bytes)));
            fonts
                .families
                .entry(FontFamily::Proportional)
                .or_default()
                .insert(0, "system_cjk".to_owned());
            fonts
                .families
                .entry(FontFamily::Monospace)
                .or_default()
                .push("system_cjk".to_owned());
            break;
        }
    }

    ctx.set_fonts(fonts);
}

fn configure_style(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = BG_CANVAS;
    visuals.window_fill = BG_CARD;
    visuals.extreme_bg_color = Color32::from_rgb(10, 15, 28);
    visuals.faint_bg_color = BG_CARD_ALT;
    visuals.selection.bg_fill = Color32::from_rgba_unmultiplied(99, 102, 241, 140);
    visuals.selection.stroke = Stroke::new(1.0_f32, ACCENT);
    visuals.widgets.noninteractive.bg_fill = BG_CARD;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER_COLOR);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    visuals.widgets.inactive.bg_fill = Color32::from_rgb(38, 50, 71);
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER_COLOR);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(6);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(51, 65, 85);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, ACCENT);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(6);
    visuals.widgets.active.bg_fill = ACCENT;
    visuals.widgets.active.corner_radius = CornerRadius::same(6);
    visuals.window_corner_radius = CornerRadius::same(10);
    visuals.window_stroke = Stroke::new(1.0_f32, BORDER_COLOR);

    let mut style = (*ctx.style()).clone();
    style.visuals = visuals;
    style.spacing.item_spacing = Vec2::new(8.0, 8.0);
    style.spacing.button_padding = Vec2::new(10.0, 5.0);
    ctx.set_style(style);
    ctx.options_mut(|o| o.zoom_with_keyboard = false);
}

fn parse_hex_color(hex: &str) -> Color32 {
    let s = hex.trim_start_matches('#');
    if s.len() == 6 {
        if let (Ok(r), Ok(g), Ok(b)) = (
            u8::from_str_radix(&s[0..2], 16),
            u8::from_str_radix(&s[2..4], 16),
            u8::from_str_radix(&s[4..6], 16),
        ) {
            return Color32::from_rgb(r, g, b);
        }
    }
    ACCENT
}

struct PicDietApp {
    paths: AppPaths,
    ctx: egui::Context,
    active_tab: ActiveTab,

    // Cached view state
    stats: DashboardStats,
    presets: Vec<DirPreset>,

    // Scan tab
    scan_dir: String,
    scan_limit_str: String,
    scan_batch_size: usize,
    scan_min_kb: u64,
    scan_run_dedup: bool,
    pipe_progress: Arc<RwLock<PipelineProgress>>,
    pipe_stop: Arc<AtomicBool>,
    was_scanning: bool,

    // Browse tab
    filter: ImageFilter,
    browse_page: ImagePageResult,
    browse_selected: HashSet<i64>,
    include_dup_group: bool,
    gallery_card_w: f32,

    // Search tab
    search_query: String,
    search_min_sim: f32,
    search_min_mb: f64,
    search_ext: String,
    search_sort_size: bool,
    search_limit: usize,
    search_running: bool,
    search_result: Option<SearchResult>,
    search_selected: HashSet<i64>,
    text_engine: Arc<Mutex<Option<Arc<TextSearchEngine>>>>,
    emb_cache: Arc<RwLock<Option<CompactEmbMatrix>>>,

    // Dedup tab
    dedup_tier: String,
    dedup_page_num: usize,
    dedup_page_size: usize,
    dedup_same_ext_only: bool,
    dedup_data: DedupPageResult,

    // Quarantine tab
    quarantine_input: String,
    operations: Vec<OpBatchItem>,
    quarantine_disk: QuarantineDiskInfo,
    quarantine_scanning: bool,

    // Async infrastructure
    thumbs: ThumbManager,
    bg_tx: Sender<BgEvent>,
    bg_rx: Receiver<BgEvent>,
    op_busy: bool,
    op_progress: Arc<RwLock<OpProgress>>,
    op_stop: Arc<AtomicBool>,

    // Overlays
    toast: Option<ToastMsg>,
    confirm_modal: Option<ConfirmModal>,
    preview_modal: Option<PreviewModal>,
}

impl PicDietApp {
    fn new(paths: AppPaths, ctx: egui::Context) -> Self {
        let presets = detect_image_presets();
        let conn = open_db(&paths.db_path).expect("failed to open PicDiet SQLite database");
        let stats = fetch_stats(&conn, &paths);
        let default_scan = if !stats.target_dir.is_empty() {
            stats.target_dir.clone()
        } else {
            presets
                .first()
                .map(|p| p.path.clone())
                .unwrap_or_default()
        };
        let quarantine_input = stats.quarantine_dir.clone();
        let filter = ImageFilter::default();
        let browse_page = fetch_images(&conn, &filter);
        let dedup_data = fetch_dedup_groups(&conn, "strict_visual", 1, 10);
        let operations = fetch_operations(&conn);
        drop(conn);

        let mut thumbs = ThumbManager::new(paths.thumb_dir.clone());
        thumbs.prewarm_low(&browse_page.next_page_prewarm);

        let (bg_tx, bg_rx) = mpsc::channel();
        let initial_tab = if stats.totals.active_count == 0 {
            ActiveTab::Scan
        } else {
            ActiveTab::Dashboard
        };

        Self {
            paths,
            ctx,
            active_tab: initial_tab,
            stats,
            presets,
            scan_dir: default_scan,
            scan_limit_str: String::new(),
            scan_batch_size: 128,
            scan_min_kb: 0,
            scan_run_dedup: true,
            pipe_progress: Arc::new(RwLock::new(PipelineProgress::default())),
            pipe_stop: Arc::new(AtomicBool::new(false)),
            was_scanning: false,
            filter,
            browse_page,
            browse_selected: HashSet::new(),
            include_dup_group: true,
            gallery_card_w: 220.0,
            search_query: String::new(),
            search_min_sim: 0.08,
            search_min_mb: 0.0,
            search_ext: "all".into(),
            search_sort_size: false,
            search_limit: 120,
            search_running: false,
            search_result: None,
            search_selected: HashSet::new(),
            text_engine: Arc::new(Mutex::new(None)),
            emb_cache: Arc::new(RwLock::new(None)),
            dedup_tier: "strict_visual".into(),
            dedup_page_num: 1,
            dedup_page_size: 10,
            dedup_same_ext_only: true,
            dedup_data,
            quarantine_input,
            operations,
            quarantine_disk: QuarantineDiskInfo::default(),
            quarantine_scanning: false,
            thumbs,
            bg_tx,
            bg_rx,
            op_busy: false,
            op_progress: Arc::new(RwLock::new(OpProgress::default())),
            op_stop: Arc::new(AtomicBool::new(false)),
            toast: None,
            confirm_modal: None,
            preview_modal: None,
        }
    }

    fn show_toast(&mut self, kind: ToastKind, msg: impl Into<String>) {
        self.toast = Some(ToastMsg {
            text: msg.into(),
            kind,
            expires_at: Instant::now() + Duration::from_secs(6),
        });
    }

    fn refresh_all(&mut self) {
        if let Ok(conn) = open_db_fast(&self.paths.db_path) {
            self.stats = fetch_stats(&conn, &self.paths);
            if self.quarantine_input.trim().is_empty() {
                self.quarantine_input = self.stats.quarantine_dir.clone();
            }
            self.browse_page = fetch_images(&conn, &self.filter);
            self.dedup_data = fetch_dedup_groups(
                &conn,
                &self.dedup_tier,
                self.dedup_page_num,
                self.dedup_page_size,
            );
            self.operations = fetch_operations(&conn);
            self.thumbs.prewarm_low(&self.browse_page.next_page_prewarm);
        }
        self.spawn_quarantine_disk_scan();
    }

    fn spawn_quarantine_disk_scan(&mut self) {
        if self.quarantine_scanning {
            return;
        }
        self.quarantine_scanning = true;
        let q_dir = PathBuf::from(&self.stats.quarantine_dir);
        let tx = self.bg_tx.clone();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let info = scan_quarantine_disk_info(&q_dir);
            let _ = tx.send(BgEvent::QuarantineDiskScanned(info));
            ctx.request_repaint();
        });
    }

    fn reload_browse(&mut self) {
        if let Ok(conn) = open_db_fast(&self.paths.db_path) {
            self.browse_page = fetch_images(&conn, &self.filter);
            self.browse_selected.clear();
            self.thumbs.prewarm_low(&self.browse_page.next_page_prewarm);
        }
    }

    fn reload_dedup(&mut self) {
        if let Ok(conn) = open_db_fast(&self.paths.db_path) {
            self.dedup_data = fetch_dedup_groups(
                &conn,
                &self.dedup_tier,
                self.dedup_page_num,
                self.dedup_page_size,
            );
        }
    }

    fn start_scan(&mut self, only_dedup: bool) {
        if self.pipe_progress.read().unwrap().running {
            self.show_toast(ToastKind::Info, "已有扫描任务正在运行中");
            return;
        }
        let target = PathBuf::from(self.scan_dir.trim());
        if !only_dedup && !target.exists() {
            self.show_toast(
                ToastKind::Error,
                format!("目录不存在：{}", target.display()),
            );
            return;
        }
        let limit: Option<usize> = self
            .scan_limit_str
            .trim()
            .parse::<usize>()
            .ok()
            .filter(|&v| v > 0);

        self.pipe_stop = Arc::new(AtomicBool::new(false));
        {
            let mut p = self.pipe_progress.write().unwrap();
            p.running = true;
            p.stage = "enumerating".into();
            p.stage_label = "正在启动扫描...".into();
            p.error.clear();
        }
        self.was_scanning = true;

        let paths = self.paths.clone();
        let prog = Arc::clone(&self.pipe_progress);
        let stop = Arc::clone(&self.pipe_stop);
        let emb_cache = Arc::clone(&self.emb_cache);
        let batch_size = self.scan_batch_size;
        let min_kb = self.scan_min_kb;
        let run_dedup = only_dedup || self.scan_run_dedup;
        let ctx = self.ctx.clone();

        std::thread::spawn(move || {
            let _ = run_scan_pipeline(
                &paths,
                &target,
                limit,
                batch_size,
                min_kb,
                run_dedup,
                only_dedup,
                prog,
                stop,
            );
            *emb_cache.write().unwrap() = None;
            ctx.request_repaint();
        });
    }

    fn start_search(&mut self) {
        let q = self.search_query.trim().to_string();
        if q.is_empty() {
            self.show_toast(ToastKind::Error, "请输入要搜索的中文或英文描述词");
            return;
        }
        if self.search_running {
            return;
        }
        self.search_running = true;
        self.search_selected.clear();

        let paths = self.paths.clone();
        let text_engine = Arc::clone(&self.text_engine);
        let emb_cache = Arc::clone(&self.emb_cache);
        let tx = self.bg_tx.clone();
        let ctx = self.ctx.clone();
        let min_sim = self.search_min_sim;
        let min_mb = self.search_min_mb;
        let ext = self.search_ext.clone();
        let sort_size = self.search_sort_size;
        let limit = self.search_limit;

        std::thread::spawn(move || {
            let res = (|| -> anyhow::Result<SearchResult> {
                let engine = {
                    let mut guard = text_engine.lock().unwrap();
                    if let Some(ref e) = *guard {
                        Arc::clone(e)
                    } else {
                        let loaded = Arc::new(TextSearchEngine::try_load(&paths)?);
                        *guard = Some(Arc::clone(&loaded));
                        loaded
                    }
                };

                let conn = open_db(&paths.db_path)?;
                {
                    if emb_cache.read().unwrap().is_none() {
                        let mat = load_embedding_matrix(&conn);
                        *emb_cache.write().unwrap() = Some(mat);
                    }
                }
                let guard = emb_cache.read().unwrap();
                let mat = guard.as_ref().unwrap();
                search_images_by_text(
                    &conn, &engine, mat, &q, min_sim, min_mb, &ext, sort_size, limit,
                )
            })();

            let _ = tx.send(BgEvent::SearchDone(res.map_err(|e| e.to_string())));
            ctx.request_repaint();
        });
    }

    fn execute_confirm_action(&mut self, action: ConfirmAction) {
        if self.op_busy {
            self.show_toast(ToastKind::Info, "上一个文件操作尚未完成，请稍候...");
            return;
        }
        self.op_busy = true;
        self.op_stop = Arc::new(AtomicBool::new(false));
        {
            let mut g = self.op_progress.write().unwrap();
            *g = OpProgress {
                active: true,
                label: "正在启动后台文件任务...".into(),
                done: 0,
                total: 0,
                freed_bytes: 0,
                speed_per_sec: 0.0,
            };
        }
        let paths = self.paths.clone();
        let emb_cache = Arc::clone(&self.emb_cache);
        let op_prog = Arc::clone(&self.op_progress);
        let op_stop = Arc::clone(&self.op_stop);
        let tx = self.bg_tx.clone();
        let ctx = self.ctx.clone();

        std::thread::spawn(move || {
            let event = match open_db(&paths.db_path) {
                Err(e) => BgEvent::OpDone {
                    ok: false,
                    message: format!("打开数据库失败：{e}"),
                    refresh_all: false,
                },
                Ok(mut conn) => {
                    let q_dir = current_quarantine_dir(&conn, &paths);
                    match action {
                        ConfirmAction::QuarantineIds {
                            ids,
                            reason,
                            include_dup_group,
                        } => match quarantine_images(
                            &mut conn,
                            &ids,
                            &q_dir,
                            &reason,
                            include_dup_group,
                            Some(&op_prog),
                            Some(op_stop.as_ref()),
                        ) {
                            Ok(r) => {
                                *emb_cache.write().unwrap() = None;
                                let stop_note = if r.stopped_early { "（已中途停止）" } else { "" };
                                if r.errors.is_empty() {
                                    BgEvent::OpDone {
                                        ok: true,
                                        message: format!(
                                            "已安全移入隔离区 {} 张（含同组扩展共 {} 张），释放 {}{stop_note}",
                                            r.moved, r.expanded, r.freed_human
                                        ),
                                        refresh_all: true,
                                    }
                                } else {
                                    BgEvent::OpDone {
                                        ok: r.moved > 0,
                                        message: format!(
                                            "移动 {} 张（释放 {}），有 {} 个错误：{}{stop_note}",
                                            r.moved,
                                            r.freed_human,
                                            r.errors.len(),
                                            r.errors[0]
                                        ),
                                        refresh_all: true,
                                    }
                                }
                            }
                            Err(e) => BgEvent::OpDone {
                                ok: false,
                                message: format!("移入隔离区失败：{e}"),
                                refresh_all: false,
                            },
                        },
                        ConfirmAction::QuarantineFiltered {
                            filter,
                            include_dup_group,
                        } => {
                            let ids = fetch_filtered_ids(&conn, &filter, 2_000_000);
                            let reason = format!("filter:{}", filter.category);
                            match quarantine_images(
                                &mut conn,
                                &ids,
                                &q_dir,
                                &reason,
                                include_dup_group,
                                Some(&op_prog),
                                Some(op_stop.as_ref()),
                            ) {
                                Ok(r) => {
                                    *emb_cache.write().unwrap() = None;
                                    let stop_note = if r.stopped_early { "（已中途停止）" } else { "" };
                                    BgEvent::OpDone {
                                        ok: r.errors.is_empty() || r.moved > 0,
                                        message: if r.errors.is_empty() {
                                            format!(
                                                "已按筛选安全移入隔离区 {} 张，释放 {}{stop_note}",
                                                r.moved, r.freed_human
                                            )
                                        } else {
                                            format!(
                                                "移动 {} 张（释放 {}），{} 个报错：{}{stop_note}",
                                                r.moved,
                                                r.freed_human,
                                                r.errors.len(),
                                                r.errors[0]
                                            )
                                        },
                                        refresh_all: true,
                                    }
                                }
                                Err(e) => BgEvent::OpDone {
                                    ok: false,
                                    message: format!("按筛选清理失败：{e}"),
                                    refresh_all: false,
                                },
                            }
                        }
                        ConfirmAction::DirectDeleteIds {
                            ids,
                            include_dup_group,
                        } => match delete_images_directly(
                            &mut conn,
                            &ids,
                            include_dup_group,
                            Some(&op_prog),
                            Some(op_stop.as_ref()),
                        ) {
                            Ok(r) => {
                                *emb_cache.write().unwrap() = None;
                                let fps = if r.elapsed_sec > 0.001 {
                                    (r.deleted as f64 / r.elapsed_sec).round() as usize
                                } else {
                                    r.deleted
                                };
                                let stop_note = if r.stopped_early { "（已中途停止）" } else { "" };
                                BgEvent::OpDone {
                                    ok: r.errors.is_empty() || r.deleted > 0,
                                    message: if r.errors.is_empty() {
                                        format!(
                                            "极速直删完成：已永久删除 {} 张（跳过隔离区），真实释放 {}（耗时 {:.2}s，{} 张/秒）{stop_note}",
                                            r.deleted, r.freed_human, r.elapsed_sec, fps
                                        )
                                    } else {
                                        format!(
                                            "已直删 {} 张（释放 {}），{} 个报错：{}{stop_note}",
                                            r.deleted,
                                            r.freed_human,
                                            r.errors.len(),
                                            r.errors[0]
                                        )
                                    },
                                    refresh_all: true,
                                }
                            }
                            Err(e) => BgEvent::OpDone {
                                ok: false,
                                message: format!("直接彻底删除失败：{e}"),
                                refresh_all: false,
                            },
                        },
                        ConfirmAction::DirectDeleteFiltered {
                            filter,
                            include_dup_group,
                        } => {
                            let ids = fetch_filtered_ids(&conn, &filter, 2_000_000);
                            match delete_images_directly(
                                &mut conn,
                                &ids,
                                include_dup_group,
                                Some(&op_prog),
                                Some(op_stop.as_ref()),
                            ) {
                                Ok(r) => {
                                    *emb_cache.write().unwrap() = None;
                                    let fps = if r.elapsed_sec > 0.001 {
                                        (r.deleted as f64 / r.elapsed_sec).round() as usize
                                    } else {
                                        r.deleted
                                    };
                                    let stop_note = if r.stopped_early { "（已中途停止）" } else { "" };
                                    BgEvent::OpDone {
                                        ok: r.errors.is_empty() || r.deleted > 0,
                                        message: if r.errors.is_empty() {
                                            format!(
                                                "整类极速直删完成：已永久删除 {} 张（跳过隔离区），真实释放 {}（耗时 {:.2}s，{} 张/秒）{stop_note}",
                                                r.deleted, r.freed_human, r.elapsed_sec, fps
                                            )
                                        } else {
                                            format!(
                                                "已直删 {} 张（释放 {}），{} 个报错：{}{stop_note}",
                                                r.deleted,
                                                r.freed_human,
                                                r.errors.len(),
                                                r.errors[0]
                                            )
                                        },
                                        refresh_all: true,
                                    }
                                }
                                Err(e) => BgEvent::OpDone {
                                    ok: false,
                                    message: format!("整类极速直删失败：{e}"),
                                    refresh_all: false,
                                },
                            }
                        }
                        ConfirmAction::HardlinkGroups {
                            group_ids,
                            same_ext_only,
                        } => match hardlink_dedup_groups(
                            &mut conn,
                            &group_ids,
                            &q_dir,
                            same_ext_only,
                            Some(&op_prog),
                            Some(op_stop.as_ref()),
                        ) {
                            Ok(r) => {
                                *emb_cache.write().unwrap() = None;
                                let stop_note = if r.stopped_early { "（已中途停止）" } else { "" };
                                BgEvent::OpDone {
                                    ok: r.errors.is_empty() || r.linked > 0,
                                    message: if r.errors.is_empty() {
                                        format!(
                                            "硬链接替换完成：{} 个重复副本已无损占位（跳过跨后缀 {} 个），释放 {}{stop_note}",
                                            r.linked, r.skipped_cross_ext, r.freed_human
                                        )
                                    } else {
                                        format!(
                                            "替换 {} 个（释放 {}），{} 个报错：{}{stop_note}",
                                            r.linked,
                                            r.freed_human,
                                            r.errors.len(),
                                            r.errors[0]
                                        )
                                    },
                                    refresh_all: true,
                                }
                            }
                            Err(e) => BgEvent::OpDone {
                                ok: false,
                                message: format!("硬链接合并失败：{e}"),
                                refresh_all: false,
                            },
                        },
                        ConfirmAction::HardlinkAllTier {
                            tier,
                            same_ext_only,
                        } => {
                            let gids = fetch_all_pending_dedup_group_ids(&conn, &tier);
                            match hardlink_dedup_groups(
                                &mut conn,
                                &gids,
                                &q_dir,
                                same_ext_only,
                                Some(&op_prog),
                                Some(op_stop.as_ref()),
                            ) {
                                Ok(r) => {
                                    *emb_cache.write().unwrap() = None;
                                    let stop_note = if r.stopped_early { "（已中途停止）" } else { "" };
                                    BgEvent::OpDone {
                                        ok: r.errors.is_empty() || r.linked > 0,
                                        message: if r.errors.is_empty() {
                                            format!(
                                                "整层硬链接合并完成：处理 {} 组，替换 {} 个副本，释放 {}{stop_note}",
                                                r.groups_processed, r.linked, r.freed_human
                                            )
                                        } else {
                                            format!(
                                                "替换 {} 个（释放 {}），{} 个报错：{}{stop_note}",
                                                r.linked,
                                                r.freed_human,
                                                r.errors.len(),
                                                r.errors[0]
                                            )
                                        },
                                        refresh_all: true,
                                    }
                                }
                                Err(e) => BgEvent::OpDone {
                                    ok: false,
                                    message: format!("整层合并失败：{e}"),
                                    refresh_all: false,
                                },
                            }
                        }
                        ConfirmAction::UndoBatch { batch_id } => {
                            match undo_batch(&mut conn, &batch_id, Some(&op_prog)) {
                                Ok(r) => {
                                    *emb_cache.write().unwrap() = None;
                                    BgEvent::OpDone {
                                        ok: r.errors.is_empty(),
                                        message: if r.errors.is_empty() {
                                            format!(
                                                "撤销成功：已恢复 {} 个文件回原路径（批次 {}）",
                                                r.restored, r.batch_id
                                            )
                                        } else {
                                            format!(
                                                "恢复 {} 个文件，{} 个报错：{}",
                                                r.restored,
                                                r.errors.len(),
                                                r.errors[0]
                                            )
                                        },
                                        refresh_all: true,
                                    }
                                }
                                Err(e) => BgEvent::OpDone {
                                    ok: false,
                                    message: format!("撤销失败：{e}"),
                                    refresh_all: false,
                                },
                            }
                        }
                        ConfirmAction::PurgeBatch { batch_id } => {
                            match purge_quarantine_batch(&conn, &batch_id, &q_dir, Some(&op_prog)) {
                                Ok(r) => {
                                    let fps = if r.elapsed_sec > 0.001 {
                                        (r.deleted_files as f64 / r.elapsed_sec).round() as usize
                                    } else {
                                        r.deleted_files
                                    };
                                    BgEvent::OpDone {
                                        ok: r.errors.is_empty(),
                                        message: if r.errors.is_empty() {
                                            format!(
                                                "极速彻底删除完成：{} 个文件已永久清除，真实释放 {}（耗时 {:.2}s，{} 文件/秒）",
                                                r.deleted_files, r.freed_human, r.elapsed_sec, fps
                                            )
                                        } else {
                                            format!(
                                                "已删除 {} 个（释放 {}），{} 个报错：{}",
                                                r.deleted_files, r.freed_human, r.errors.len(), r.errors[0]
                                            )
                                        },
                                        refresh_all: true,
                                    }
                                }
                                Err(e) => BgEvent::OpDone {
                                    ok: false,
                                    message: format!("彻底删除批次失败：{e}"),
                                    refresh_all: false,
                                },
                            }
                        }
                        ConfirmAction::PurgeAllQuarantine => {
                            match purge_all_quarantine(&conn, &q_dir, Some(&op_prog)) {
                                Ok(r) => {
                                    let fps = if r.elapsed_sec > 0.001 {
                                        (r.deleted_files as f64 / r.elapsed_sec).round() as usize
                                    } else {
                                        r.deleted_files
                                    };
                                    BgEvent::OpDone {
                                        ok: r.errors.is_empty(),
                                        message: if r.errors.is_empty() {
                                            format!(
                                                "多线程极速清空隔离区完成：彻底删除 {} 个文件，真实释放 {}（耗时 {:.2}s，{} 文件/秒）",
                                                r.deleted_files, r.freed_human, r.elapsed_sec, fps
                                            )
                                        } else {
                                            format!(
                                                "已删除 {} 个（释放 {}），{} 个报错：{}",
                                                r.deleted_files, r.freed_human, r.errors.len(), r.errors[0]
                                            )
                                        },
                                        refresh_all: true,
                                    }
                                }
                                Err(e) => BgEvent::OpDone {
                                    ok: false,
                                    message: format!("清空隔离区失败：{e}"),
                                    refresh_all: false,
                                },
                            }
                        }
                    }
                }
            };
            op_prog.write().unwrap().active = false;
            let _ = tx.send(event);
            ctx.request_repaint();
        });
    }

    fn open_preview(&mut self, items: Vec<ImageItem>, index: usize) {
        if items.is_empty() || index >= items.len() {
            return;
        }
        let target_id = items[index].id;
        let target_path = items[index].path.clone();
        self.preview_modal = Some(PreviewModal {
            items,
            index,
            loaded_id: target_id,
            loading: true,
            frames: Vec::new(),
            cur_frame: 0,
            next_frame_at: Instant::now(),
            paused: false,
            truncated: false,
            explicit_zoom: None,
            pan: Vec2::ZERO,
        });
        self.spawn_preview_decode(target_id, target_path);
    }

    fn spawn_preview_decode(&self, id: i64, path: String) {
        let tx = self.bg_tx.clone();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let decoded = decode_preview_frames(&path);
            let _ = tx.send(BgEvent::PreviewLoaded { id, decoded });
            ctx.request_repaint();
        });
    }

    fn poll_background(&mut self, ctx: &egui::Context) {
        self.thumbs.poll_uploads(ctx);

        // Drain background worker events
        while let Ok(ev) = self.bg_rx.try_recv() {
            match ev {
                BgEvent::SearchDone(res) => {
                    self.search_running = false;
                    match res {
                        Ok(sr) => {
                            self.show_toast(
                                ToastKind::Success,
                                format!(
                                    "搜图完成：命中 {} 张（{}），耗时 {:.1} ms",
                                    sr.total_count,
                                    fmt_bytes(sr.total_bytes),
                                    sr.elapsed_ms
                                ),
                            );
                            self.search_result = Some(sr);
                        }
                        Err(e) => self.show_toast(ToastKind::Error, e),
                    }
                }
                BgEvent::OpDone {
                    ok,
                    message,
                    refresh_all,
                } => {
                    self.op_busy = false;
                    self.show_toast(if ok { ToastKind::Success } else { ToastKind::Error }, message);
                    if refresh_all {
                        self.browse_selected.clear();
                        self.search_selected.clear();
                        self.refresh_all();
                        // Re-filter current search results if present
                        if self.search_result.is_some() && !self.search_query.trim().is_empty() {
                            self.start_search();
                        }
                    }
                }
                BgEvent::PreviewLoaded { id, decoded } => {
                    if let Some(ref mut pm) = self.preview_modal {
                        if pm.loaded_id == id {
                            pm.loading = false;
                            pm.frames.clear();
                            pm.cur_frame = 0;
                            pm.paused = false;
                            pm.truncated = false;
                            match decoded {
                                Some(PreviewDecoded::Static(ci)) => {
                                    let tex = ctx.load_texture(
                                        format!("preview_{id}_0"),
                                        ci,
                                        TextureOptions::LINEAR,
                                    );
                                    pm.frames.push((tex, Duration::from_secs(1)));
                                }
                                Some(PreviewDecoded::Animated { frames, truncated }) => {
                                    pm.truncated = truncated;
                                    for (fi, (ci, delay)) in frames.into_iter().enumerate() {
                                        let tex = ctx.load_texture(
                                            format!("preview_{id}_{fi}"),
                                            ci,
                                            TextureOptions::LINEAR,
                                        );
                                        pm.frames.push((tex, delay));
                                    }
                                    if let Some((_, d0)) = pm.frames.first() {
                                        pm.next_frame_at = Instant::now() + *d0;
                                    }
                                }
                                None => {}
                            }
                        }
                    }
                }
                BgEvent::QuarantineDiskScanned(info) => {
                    self.quarantine_scanning = false;
                    self.quarantine_disk = info;
                }
            }
        }

        // Keep repainting smoothly while a background bulk file operation is running
        if self.op_busy {
            ctx.request_repaint_after(Duration::from_millis(80));
        }

        // Detect scan completion
        let is_running = self.pipe_progress.read().unwrap().running;
        if is_running {
            ctx.request_repaint_after(Duration::from_millis(100));
        } else if self.was_scanning {
            self.was_scanning = false;
            let err = self.pipe_progress.read().unwrap().error.clone();
            self.refresh_all();
            if err.is_empty() {
                self.show_toast(ToastKind::Success, "扫描分析完成，大盘与去重数据已更新！");
            } else {
                self.show_toast(ToastKind::Error, format!("扫描出错：{err}"));
            }
        }

        // Expire toast
        if let Some(ref t) = self.toast {
            if Instant::now() >= t.expires_at {
                self.toast = None;
            } else {
                ctx.request_repaint_after(Duration::from_millis(500));
            }
        }

        // Handle Drag & Drop folder onto native window
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .collect()
        });
        if let Some(first) = dropped.into_iter().next() {
            let dir = if first.is_dir() {
                first
            } else {
                first.parent().map(|p| p.to_path_buf()).unwrap_or(first)
            };
            self.scan_dir = dir.to_string_lossy().to_string();
            self.active_tab = ActiveTab::Scan;
            self.show_toast(
                ToastKind::Info,
                format!("已拖入目录：{}，点击“开始扫描分析”即可处理", self.scan_dir),
            );
        }
    }
}

impl eframe::App for PicDietApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_background(ctx);

        // Left Native Navigation Sidebar
        egui::SidePanel::left("picdiet_sidebar")
            .resizable(false)
            .exact_width(214.0)
            .frame(
                Frame::new()
                    .fill(BG_SIDEBAR)
                    .inner_margin(Margin::symmetric(14, 16))
                    .stroke(Stroke::new(1.0_f32, BORDER_COLOR)),
            )
            .show(ctx, |ui| {
                self.render_sidebar(ui);
            });

        // Main Central Panel
        egui::CentralPanel::default()
            .frame(Frame::new().fill(BG_CANVAS).inner_margin(Margin::same(18)))
            .show(ctx, |ui| {
                // Toast Banner
                if let Some(toast) = self.toast.as_ref() {
                    let (bg, border, prefix) = match toast.kind {
                        ToastKind::Success => (Color32::from_rgb(6, 78, 59), SUCCESS, "[完成] "),
                        ToastKind::Error => (Color32::from_rgb(127, 29, 29), DANGER, "[错误] "),
                        ToastKind::Info => (Color32::from_rgb(30, 58, 138), ACCENT, "[提示] "),
                    };
                    let mut dismiss = false;
                    Frame::new()
                        .fill(bg)
                        .stroke(Stroke::new(1.0_f32, border))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(format!("{prefix}{}", toast.text))
                                        .color(TEXT_PRIMARY)
                                        .strong(),
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if ui.small_button("关闭").clicked() {
                                        dismiss = true;
                                    }
                                });
                            });
                        });
                    if dismiss {
                        self.toast = None;
                    }
                    ui.add_space(10.0);
                }

                // Live Bulk File Operation Progress Banner (never freezes UI!)
                if self.op_busy {
                    let op = self.op_progress.read().unwrap().clone();
                    Frame::new()
                        .fill(Color32::from_rgb(30, 41, 59))
                        .stroke(Stroke::new(1.5_f32, ACCENT))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(&op.label).color(TEXT_PRIMARY).strong());
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if danger_button(ui, "停止").clicked() {
                                        self.op_stop.store(true, Ordering::Relaxed);
                                    }
                                    let stat_txt = if op.total > 0 {
                                        let pct = (op.done as f64 / op.total as f64 * 100.0).min(100.0);
                                        format!(
                                            "{} / {} ({:.1}%) · 已释放 {} · {:.0} 项/秒",
                                            op.done,
                                            op.total,
                                            pct,
                                            fmt_bytes(op.freed_bytes),
                                            op.speed_per_sec
                                        )
                                    } else {
                                        "准备中...".into()
                                    };
                                    ui.label(RichText::new(stat_txt).color(ACCENT).strong());
                                });
                            });
                            ui.add_space(5.0);
                            let frac = if op.total > 0 {
                                (op.done as f32 / op.total as f32).clamp(0.0, 1.0)
                            } else {
                                0.05
                            };
                            draw_progress_bar(ui, frac, ACCENT, 7.0);
                        });
                    ui.add_space(10.0);
                }

                // Active Tab Content
                match self.active_tab {
                    ActiveTab::Dashboard => self.render_dashboard(ui),
                    ActiveTab::Scan => self.render_scan(ui),
                    ActiveTab::Browse => self.render_browse(ui),
                    ActiveTab::Search => self.render_search(ui),
                    ActiveTab::Dedup => self.render_dedup(ui),
                    ActiveTab::Quarantine => self.render_quarantine(ui),
                }
            });

        // Modals & Drag Overlay
        self.render_confirm_modal(ctx);
        self.render_preview_modal(ctx);
        self.render_drag_overlay(ctx);
    }
}

impl PicDietApp {
    fn render_sidebar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            Frame::new()
                .fill(ACCENT)
                .corner_radius(CornerRadius::same(7))
                .inner_margin(Margin::symmetric(8, 4))
                .show(ui, |ui| {
                    ui.label(RichText::new("PD").color(Color32::WHITE).strong().size(15.0));
                });
            ui.vertical(|ui| {
                ui.label(RichText::new("PicDiet").color(TEXT_PRIMARY).strong().size(18.0));
                ui.label(
                    RichText::new(format!("v{} 纯 Rust 原生版", env!("CARGO_PKG_VERSION")))
                        .color(TEXT_MUTED)
                        .size(11.0),
                );
            });
        });

        ui.add_space(16.0);

        let scanning = self.pipe_progress.read().unwrap().running;
        let nav_items: [(ActiveTab, &str, Option<String>); 6] = [
            (ActiveTab::Dashboard, "空间大盘", None),
            (
                ActiveTab::Scan,
                "扫描分析",
                if scanning { Some("运行中".into()) } else { None },
            ),
            (
                ActiveTab::Browse,
                "分类 & 大图清理",
                if self.stats.totals.active_count > 0 {
                    Some(format!("{}", self.stats.totals.active_count))
                } else {
                    None
                },
            ),
            (ActiveTab::Search, "中文 AI 搜图", None),
            (
                ActiveTab::Dedup,
                "重复图硬链接",
                {
                    let g: u64 = self.stats.dedup.values().map(|v| v.groups).sum();
                    if g > 0 { Some(format!("{g}组")) } else { None }
                },
            ),
            (
                ActiveTab::Quarantine,
                "隔离区 & 撤销",
                if self.stats.totals.quarantined_count > 0 {
                    Some(format!("{}", self.stats.totals.quarantined_count))
                } else {
                    None
                },
            ),
        ];

        for (tab, label, badge) in nav_items {
            let selected = self.active_tab == tab;
            let fill = if selected {
                Color32::from_rgba_unmultiplied(99, 102, 241, 48)
            } else {
                Color32::TRANSPARENT
            };
            let stroke = if selected {
                Stroke::new(1.0_f32, ACCENT)
            } else {
                Stroke::NONE
            };
            let resp = Frame::new()
                .fill(fill)
                .stroke(stroke)
                .corner_radius(CornerRadius::same(7))
                .inner_margin(Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal(|ui| {
                        let dot_color = if selected { ACCENT } else { TEXT_MUTED };
                        ui.label(RichText::new("●").color(dot_color).size(9.0));
                        ui.label(
                            RichText::new(label)
                                .color(if selected { TEXT_PRIMARY } else { Color32::from_rgb(203, 213, 225) })
                                .size(14.0)
                                .strong(),
                        );
                        if let Some(b) = badge {
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                Frame::new()
                                    .fill(Color32::from_rgb(30, 41, 59))
                                    .corner_radius(CornerRadius::same(10))
                                    .inner_margin(Margin::symmetric(6, 1))
                                    .show(ui, |ui| {
                                        ui.label(RichText::new(b).color(TEXT_MUTED).size(11.0));
                                    });
                            });
                        }
                    });
                })
                .response
                .interact(Sense::click());

            if resp.clicked() {
                self.active_tab = tab;
                if tab == ActiveTab::Dashboard || tab == ActiveTab::Quarantine {
                    self.refresh_all();
                } else if tab == ActiveTab::Dedup {
                    self.reload_dedup();
                }
            }
            ui.add_space(4.0);
        }

        // Bottom hardware status card (wrap inside ui.vertical so content flows top-to-bottom!)
        ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
            Frame::new()
                .fill(BG_CARD_ALT)
                .stroke(Stroke::new(1.0_f32, BORDER_COLOR))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::same(10))
                .show(ui, |ui| {
                    ui.vertical(|ui| {
                        ui.set_min_width(ui.available_width());
                        let ms = &self.stats.model_status;
                        ui.label(RichText::new("引擎状态（100% 本地离线）").color(TEXT_MUTED).size(11.0));
                        ui.add_space(4.0);
                        if ms.vision_ready {
                            ui.label(
                                RichText::new(format!("● 视觉 AI：{}", ms.vision_model))
                                    .color(SUCCESS)
                                    .size(11.5),
                            );
                            ui.label(
                                RichText::new(format!("  加速：{}", ms.vision_backend))
                                    .color(TEXT_MUTED)
                                    .size(11.0),
                            );
                        } else {
                            ui.label(
                                RichText::new("● 零模型极速模式")
                                    .color(WARNING)
                                    .size(11.5),
                            );
                        }
                        ui.add_space(2.0);
                        if ms.text_search_ready {
                            ui.label(RichText::new("● 中文搜图：已就绪").color(SUCCESS).size(11.5));
                        } else {
                            ui.label(RichText::new("○ 中文搜图：未安装插件").color(TEXT_MUTED).size(11.0));
                        }
                        ui.add_space(6.0);
                        if ui.small_button("刷新全部统计").clicked() {
                            self.refresh_all();
                            self.show_toast(ToastKind::Info, "已刷新最新数据库统计");
                        }
                    });
                });
        });
    }

    fn render_dashboard(&mut self, ui: &mut egui::Ui) {
        ScrollArea::vertical().show(ui, |ui| {
            // Safety Banner
            Frame::new()
                .fill(Color32::from_rgb(20, 32, 54))
                .stroke(Stroke::new(1.0_f32, Color32::from_rgb(49, 71, 110)))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::symmetric(14, 10))
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new("安全模式已启用：").color(SUCCESS).strong());
                        ui.label(
                            RichText::new(format!(
                                "所有清理与硬链接均先原子移动至同盘隔离区（{}），支持随时一键撤销，绝不直接永久删除。",
                                self.stats.quarantine_dir
                            ))
                            .color(TEXT_MUTED),
                        );
                    });
                });

            ui.add_space(14.0);

            // 4 KPI Cards
            let t = &self.stats.totals;
            let same_ext_savable: u64 = self
                .stats
                .dedup
                .iter()
                .filter(|(k, _)| k.as_str() == "exact" || k.as_str() == "strict_visual")
                .map(|(_, v)| v.same_ext_savable_bytes)
                .sum();
            let freed_total = t.quarantined_bytes + t.hardlinked_bytes;

            ui.columns(4, |cols| {
                kpi_card(
                    &mut cols[0],
                    "在库图片总数",
                    &format!("{} 张", t.active_count),
                    &format!("总占用 {}", fmt_bytes(t.active_bytes)),
                    ACCENT,
                );
                kpi_card(
                    &mut cols[1],
                    "AI 已智能分类",
                    &format!("{} 张", t.embedded_count),
                    &format!("损坏跳过 {} 张", t.corrupt_count),
                    Color32::from_rgb(56, 189, 248),
                );
                kpi_card(
                    &mut cols[2],
                    "重复图安全可省空间",
                    &fmt_bytes(same_ext_savable),
                    "保留最高画质，硬链接不裂图",
                    WARNING,
                );
                kpi_card(
                    &mut cols[3],
                    "已安全释放空间",
                    &fmt_bytes(freed_total),
                    &format!("隔离 {} 张 | 硬链接 {} 张", t.quarantined_count, t.hardlinked_count),
                    SUCCESS,
                );
            });

            ui.add_space(14.0);

            // 2-Column Breakdown
            let mut jump_category: Option<String> = None;
            let mut jump_min_mb: Option<f64> = None;
            let mut jump_ext: Option<String> = None;
            let total_bytes_f = (t.active_bytes.max(1)) as f32;

            ui.columns(2, |cols| {
                // Left: AI Categories
                card_frame(&mut cols[0], |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("AI 分类空间占比（点击行直接清理）").size(15.0).strong());
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if primary_button(ui, "去扫描 / 增量更新").clicked() {
                                self.active_tab = ActiveTab::Scan;
                            }
                        });
                    });
                    ui.add_space(10.0);
                    if self.stats.categories.is_empty() {
                        ui.label(
                            RichText::new("尚未扫描图片，点击右侧“去扫描”或直接把文件夹拖进本窗口！")
                                .color(TEXT_MUTED),
                        );
                    } else {
                        for c in &self.stats.categories {
                            let ratio = (c.bytes as f32 / total_bytes_f).clamp(0.0, 1.0);
                            let col = parse_hex_color(&c.color);
                            let row_resp = Frame::new()
                                .fill(BG_CARD_ALT)
                                .corner_radius(CornerRadius::same(6))
                                .inner_margin(Margin::symmetric(10, 7))
                                .show(ui, |ui| {
                                    ui.set_min_width(ui.available_width());
                                    ui.horizontal(|ui| {
                                        ui.label(RichText::new("●").color(col));
                                        ui.label(RichText::new(&c.label).strong());
                                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                            ui.label(
                                                RichText::new(format!(
                                                    "{} 张 · {} ({:.1}%)",
                                                    c.count,
                                                    fmt_bytes(c.bytes),
                                                    ratio * 100.0
                                                ))
                                                .color(TEXT_MUTED)
                                                .size(12.5),
                                            );
                                        });
                                    });
                                    ui.add_space(3.0);
                                    draw_progress_bar(ui, ratio, col, 6.0);
                                })
                                .response
                                .interact(Sense::click());
                            if row_resp.clicked() {
                                jump_category = Some(c.key.clone());
                            }
                            ui.add_space(6.0);
                        }
                    }
                });

                // Right: Size Buckets + Extensions
                card_frame(&mut cols[1], |ui| {
                    ui.label(RichText::new("文件体积分布（点击快速筛大图）").size(15.0).strong());
                    ui.add_space(8.0);
                    for sb in &self.stats.size_buckets {
                        let ratio = (sb.bytes as f32 / total_bytes_f).clamp(0.0, 1.0);
                        let resp = ui
                            .horizontal(|ui| {
                                ui.add_sized([110.0, 18.0], egui::Label::new(RichText::new(&sb.label).strong()));
                                ui.add_sized(
                                    [ui.available_width() - 150.0, 12.0],
                                    |ui: &mut egui::Ui| {
                                        draw_progress_bar(ui, ratio, ACCENT, 7.0)
                                    },
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    ui.label(
                                        RichText::new(format!("{} 张 · {}", sb.count, fmt_bytes(sb.bytes)))
                                            .color(TEXT_MUTED)
                                            .size(12.0),
                                    );
                                });
                            })
                            .response
                            .interact(Sense::click());
                        if resp.clicked() && sb.count > 0 {
                            jump_min_mb = Some(sb.min_mb);
                        }
                        ui.add_space(4.0);
                    }

                    ui.add_space(10.0);
                    ui.separator();
                    ui.add_space(8.0);
                    ui.label(RichText::new("格式空间占比（点击按后缀筛选）").size(14.0).strong());
                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        for e in &self.stats.extensions {
                            let label = format!("{}  {}张 · {}", e.ext.to_uppercase(), e.count, fmt_bytes(e.bytes));
                            if ui.button(label).clicked() {
                                jump_ext = Some(e.ext.clone());
                            }
                        }
                    });
                });
            });

            if let Some(cat) = jump_category {
                self.filter = ImageFilter {
                    category: cat,
                    ..Default::default()
                };
                self.reload_browse();
                self.active_tab = ActiveTab::Browse;
            } else if let Some(mb) = jump_min_mb {
                self.filter = ImageFilter {
                    min_mb: mb,
                    ..Default::default()
                };
                self.reload_browse();
                self.active_tab = ActiveTab::Browse;
            } else if let Some(ext) = jump_ext {
                self.filter = ImageFilter {
                    ext,
                    ..Default::default()
                };
                self.reload_browse();
                self.active_tab = ActiveTab::Browse;
            }

            ui.add_space(14.0);

            // Dedup Overview Card
            card_frame(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("三级重复图硬链接概览（保留最高画质，聊天记录不裂图）").size(15.0).strong());
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if primary_button(ui, "前往重复图合并 ->").clicked() {
                            self.reload_dedup();
                            self.active_tab = ActiveTab::Dedup;
                        }
                    });
                });
                ui.add_space(10.0);
                let tiers = [
                    ("exact", "L1 精确完全相同（SHA-256 100%一致）", SUCCESS),
                    ("strict_visual", "L2 严格视觉同图（已过 4×4 防表情包换字校验）", WARNING),
                    ("similar_review", "L3 相似图人工复核（仅查看，不自动合并）", ACCENT),
                ];
                ui.columns(3, |cols| {
                    for (idx, (key, title, col)) in tiers.iter().enumerate() {
                        let st = self.stats.dedup.get(*key).cloned().unwrap_or_default();
                        Frame::new()
                            .fill(BG_CARD_ALT)
                            .stroke(Stroke::new(1.0_f32, BORDER_COLOR))
                            .corner_radius(CornerRadius::same(8))
                            .inner_margin(Margin::same(12))
                            .show(&mut cols[idx], |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.label(RichText::new(*title).color(*col).strong().size(12.5));
                                ui.add_space(4.0);
                                ui.label(
                                    RichText::new(format!("{} 组 / {} 个副本", st.groups, st.dup_files))
                                        .size(18.0)
                                        .strong(),
                                );
                                ui.label(
                                    RichText::new(format!(
                                        "同后缀安全可省：{}（总计 {}）",
                                        fmt_bytes(st.same_ext_savable_bytes),
                                        fmt_bytes(st.savable_bytes)
                                    ))
                                    .color(TEXT_MUTED)
                                    .size(12.0),
                                );
                            });
                    }
                });
            });
        });
    }

    fn render_scan(&mut self, ui: &mut egui::Ui) {
        let prog = self.pipe_progress.read().unwrap().clone();

        ScrollArea::vertical().show(ui, |ui| {
            card_frame(ui, |ui| {
                ui.label(RichText::new("选择要清理的图库目录（也支持直接把文件夹拖入本窗口！）").size(16.0).strong());
                ui.add_space(8.0);

                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.scan_dir)
                            .desired_width(ui.available_width() - 120.0)
                            .hint_text("输入或选择任意文件夹路径..."),
                    );
                    if ui.button("选择文件夹...").clicked() {
                        if let Some(picked) = rfd::FileDialog::new().pick_folder() {
                            self.scan_dir = picked.to_string_lossy().to_string();
                        }
                    }
                });

                if !self.presets.is_empty() {
                    ui.add_space(8.0);
                    ui.label(RichText::new("自动探测到的常见图库目录（点击一键填入）：").color(TEXT_MUTED).size(12.5));
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        for p in &self.presets {
                            let is_sel = self.scan_dir.eq_ignore_ascii_case(&p.path);
                            let btn = egui::Button::new(RichText::new(&p.label).size(12.5))
                                .fill(if is_sel {
                                    Color32::from_rgba_unmultiplied(99, 102, 241, 70)
                                } else {
                                    BG_CARD_ALT
                                });
                            if ui.add(btn).on_hover_text(&p.path).clicked() {
                                self.scan_dir = p.path.clone();
                            }
                        }
                    });
                }

                ui.add_space(12.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label("最小扫描体积：");
                    let min_lbl = match self.scan_min_kb {
                        0 => "全部图片 (0 KB)",
                        200 => "≥ 200 KB（跳过海量小表情，快 3~5 倍）",
                        500 => "≥ 500 KB（极速清大图，先拿回 80% 空间）",
                        1024 => "≥ 1 MB（只扫超大原图/截图）",
                        _ => "自定义",
                    };
                    egui::ComboBox::from_id_salt("scan_min_kb")
                        .selected_text(min_lbl)
                        .width(245.0)
                        .show_ui(ui, |ui| {
                            for (kb, lbl) in [
                                (0u64, "全部图片 (0 KB)"),
                                (200, "≥ 200 KB（跳过海量小表情，快 3~5 倍）"),
                                (500, "≥ 500 KB（极速清大图，先拿回 80% 空间）"),
                                (1024, "≥ 1 MB（只扫超大原图/截图）"),
                            ] {
                                ui.selectable_value(&mut self.scan_min_kb, kb, lbl);
                            }
                        });

                    ui.add_space(10.0);
                    ui.label("GPU 批大小：");
                    egui::ComboBox::from_id_salt("scan_bs")
                        .selected_text(format!("{}", self.scan_batch_size))
                        .width(72.0)
                        .show_ui(ui, |ui| {
                            for bs in [64usize, 128, 256] {
                                ui.selectable_value(&mut self.scan_batch_size, bs, format!("{bs}"));
                            }
                        });

                    ui.add_space(10.0);
                    ui.label("试跑上限：");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.scan_limit_str)
                            .desired_width(68.0)
                            .hint_text("全部"),
                    );

                    ui.add_space(10.0);
                    ui.checkbox(&mut self.scan_run_dedup, "扫完自动三级去重");
                });
                ui.add_space(4.0);
                ui.label(
                    RichText::new("引擎优化：大图从大到小优先扫 · CPU/GPU 双缓冲异步流水线 · 零缩略图写盘（浏览时按需秒开）· 中途随时可优雅停止并续扫")
                        .color(TEXT_MUTED)
                        .size(11.5),
                );

                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    if !prog.running {
                        if primary_button(ui, "开始扫描与 AI 分析").clicked() {
                            self.start_scan(false);
                        }
                        if ui.button("仅重跑三级去重（不重扫图片）").clicked() {
                            self.start_scan(true);
                        }
                    } else if danger_button(ui, "优雅停止（写完当前批即停）").clicked() {
                        self.pipe_stop.store(true, Ordering::Relaxed);
                        self.show_toast(ToastKind::Info, "已发送停止信号，当前批次入库后安全退出");
                    }
                });
            });

            ui.add_space(14.0);

            // Live Progress & Log Console Card
            card_frame(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("实时任务状态：{}", prog.stage_label))
                            .size(15.0)
                            .strong(),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let eta_txt = if prog.eta_sec >= 60.0 {
                            format!("{:.1} 分钟", prog.eta_sec / 60.0)
                        } else {
                            format!("{:.0}s", prog.eta_sec)
                        };
                        ui.label(
                            RichText::new(format!(
                                "{:.1}%  |  {:.2}/{:.2} GB  |  {:.1} MB/秒  |  {:.1} 张/秒  |  预计剩余 {}",
                                prog.percent,
                                prog.scanned_gb,
                                prog.total_gb,
                                prog.mb_per_sec,
                                prog.img_per_sec,
                                eta_txt
                            ))
                            .color(if prog.running { ACCENT } else { TEXT_MUTED })
                            .strong(),
                        );
                    });
                });
                ui.add_space(8.0);
                draw_progress_bar(
                    ui,
                    (prog.percent as f32 / 100.0).clamp(0.0, 1.0),
                    if prog.running { ACCENT } else { SUCCESS },
                    12.0,
                );
                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    stat_chip(ui, "发现图片", &format!("{}", prog.total_found));
                    stat_chip(ui, "增量跳过", &format!("{}", prog.skipped));
                    stat_chip(ui, "本次处理", &format!("{} / {}", prog.processed, prog.total_todo));
                    stat_chip(ui, "损坏跳过", &format!("{}", prog.corrupt));
                    stat_chip(ui, "已耗时", &format!("{:.1}s", prog.elapsed_sec));
                });

                ui.add_space(10.0);
                Frame::new()
                    .fill(Color32::from_rgb(10, 15, 28))
                    .stroke(Stroke::new(1.0_f32, BORDER_COLOR))
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(Margin::same(10))
                    .show(ui, |ui| {
                        ScrollArea::vertical()
                            .id_salt("scan_log_scroll")
                            .max_height(280.0)
                            .stick_to_bottom(true)
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                if prog.logs.is_empty() {
                                    ui.label(
                                        RichText::new("等待启动扫描任务... 支持随时中断，下次启动自动增量跳过已分析图片。")
                                            .color(TEXT_MUTED)
                                            .monospace(),
                                    );
                                } else {
                                    for line in &prog.logs {
                                        ui.label(
                                            RichText::new(line)
                                                .color(Color32::from_rgb(203, 213, 225))
                                                .monospace()
                                                .size(12.0),
                                        );
                                    }
                                }
                            });
                    });
            });
        });
    }

    fn render_browse(&mut self, ui: &mut egui::Ui) {
        let mut filter_changed = false;

        // Filter Bar
        card_frame(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label("分类：");
                let cur_cat_label = if self.filter.category == "all" {
                    "全部分类".to_string()
                } else if self.filter.category == "unclassified" {
                    "未分类".to_string()
                } else {
                    CATEGORIES
                        .iter()
                        .find(|c| c.key == self.filter.category)
                        .map(|c| c.label.to_string())
                        .unwrap_or_else(|| self.filter.category.clone())
                };
                egui::ComboBox::from_id_salt("f_cat")
                    .selected_text(cur_cat_label)
                    .width(160.0)
                    .show_ui(ui, |ui| {
                        if ui.selectable_value(&mut self.filter.category, "all".into(), "全部分类").changed() {
                            filter_changed = true;
                        }
                        for c in CATEGORIES {
                            if ui.selectable_value(&mut self.filter.category, c.key.into(), c.label).changed() {
                                filter_changed = true;
                            }
                        }
                        if ui.selectable_value(&mut self.filter.category, "unclassified".into(), "未分类").changed() {
                            filter_changed = true;
                        }
                    });

                ui.label("格式：");
                egui::ComboBox::from_id_salt("f_ext")
                    .selected_text(if self.filter.ext == "all" { "全部" } else { &self.filter.ext })
                    .width(75.0)
                    .show_ui(ui, |ui| {
                        for e in ["all", ".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp"] {
                            let lbl = if e == "all" { "全部" } else { e };
                            if ui.selectable_value(&mut self.filter.ext, e.into(), lbl).changed() {
                                filter_changed = true;
                            }
                        }
                    });

                ui.label("最小体积：");
                egui::ComboBox::from_id_salt("f_mb")
                    .selected_text(if self.filter.min_mb <= 0.0 {
                        "不限".into()
                    } else {
                        format!("≥ {:.1} MB", self.filter.min_mb)
                    })
                    .width(88.0)
                    .show_ui(ui, |ui| {
                        for (v, lbl) in [
                            (0.0, "不限"),
                            (0.5, "≥ 0.5 MB"),
                            (1.0, "≥ 1 MB"),
                            (2.0, "≥ 2 MB"),
                            (5.0, "≥ 5 MB"),
                        ] {
                            if ui.selectable_value(&mut self.filter.min_mb, v, lbl).changed() {
                                filter_changed = true;
                            }
                        }
                    });

                ui.label("排序：");
                let sort_lbl = match self.filter.sort.as_str() {
                    "score_desc" => "置信度 高→低",
                    "score_asc" => "置信度 低→高",
                    "mtime_desc" => "时间 新→旧",
                    "mtime_asc" => "时间 旧→新",
                    _ => "体积 大→小",
                };
                egui::ComboBox::from_id_salt("f_sort")
                    .selected_text(sort_lbl)
                    .width(105.0)
                    .show_ui(ui, |ui| {
                        for (k, lbl) in [
                            ("size_desc", "体积 大→小"),
                            ("score_desc", "置信度 高→低"),
                            ("score_asc", "置信度 低→高"),
                            ("mtime_desc", "时间 新→旧"),
                            ("mtime_asc", "时间 旧→新"),
                        ] {
                            if ui.selectable_value(&mut self.filter.sort, k.into(), lbl).changed() {
                                filter_changed = true;
                            }
                        }
                    });

                ui.label("每页：");
                egui::ComboBox::from_id_salt("f_ps")
                    .selected_text(format!("{} 张", self.filter.page_size))
                    .width(76.0)
                    .show_ui(ui, |ui| {
                        for ps in [24usize, 48, 96, 180] {
                            if ui.selectable_value(&mut self.filter.page_size, ps, format!("{ps} 张")).changed() {
                                filter_changed = true;
                            }
                        }
                    });

                ui.separator();
                render_gallery_zoom_controls(ui, &mut self.gallery_card_w);
            });
        });

        // Windows Explorer style Ctrl + Mouse Wheel card zoom (only when preview modal is closed)
        if self.preview_modal.is_none() {
            handle_ctrl_wheel_gallery_zoom(ui.ctx(), &mut self.gallery_card_w);
        }

        if filter_changed {
            self.filter.page = 1;
            self.reload_browse();
        }

        ui.add_space(8.0);
        let mut page_delta: i32 = 0;

        // Top Batch Action & Pagination Bar
        self.render_browse_action_bar(ui, &mut page_delta);
        ui.add_space(8.0);

        // Scrollable GPU Thumbnail Grid
        let items_snapshot = self.browse_page.items.clone();
        let mut preview_idx: Option<usize> = None;

        ScrollArea::vertical()
            .id_salt("browse_grid_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if items_snapshot.is_empty() {
                    ui.add_space(40.0);
                    ui.centered_and_justified(|ui| {
                        ui.label(
                            RichText::new("当前筛选条件下没有图片。试试切换分类或前往“扫描分析”扫描图库。")
                                .color(TEXT_MUTED)
                                .size(15.0),
                        );
                    });
                } else {
                    render_image_grid(
                        ui,
                        &items_snapshot,
                        &mut self.browse_selected,
                        &mut self.thumbs,
                        self.gallery_card_w,
                        &mut preview_idx,
                    );
                }

                ui.add_space(12.0);
                // Bottom Action & Pagination Bar (convenient after scrolling to page bottom!)
                self.render_browse_action_bar(ui, &mut page_delta);
                ui.add_space(8.0);
            });

        if let Some(idx) = preview_idx {
            self.open_preview(items_snapshot, idx);
        }

        if page_delta != 0 {
            let max_p = ((self.browse_page.total_count as usize) + self.filter.page_size - 1)
                / self.filter.page_size.max(1);
            let max_p = max_p.max(1);
            let next_p = if page_delta < 0 {
                self.filter.page.saturating_sub(1).max(1)
            } else {
                (self.filter.page + 1).min(max_p)
            };
            if next_p != self.filter.page {
                self.filter.page = next_p;
                self.reload_browse();
            }
        }
    }

    fn render_browse_action_bar(&mut self, ui: &mut egui::Ui, page_delta: &mut i32) {
        let total_pages = (((self.browse_page.total_count as usize) + self.filter.page_size - 1)
            / self.filter.page_size.max(1))
        .max(1);
        let sel_count = self.browse_selected.len();

        Frame::new()
            .fill(BG_CARD_ALT)
            .stroke(Stroke::new(1.0_f32, BORDER_COLOR))
            .corner_radius(CornerRadius::same(7))
            .inner_margin(Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "命中 {} 张（{}）",
                            self.browse_page.total_count,
                            fmt_bytes(self.browse_page.total_bytes)
                        ))
                        .strong(),
                    );
                    if ui.small_button("全选本页").clicked() {
                        for it in &self.browse_page.items {
                            self.browse_selected.insert(it.id);
                        }
                    }
                    if ui.small_button("清空勾选").clicked() {
                        self.browse_selected.clear();
                    }
                    ui.checkbox(&mut self.include_dup_group, "连同同组重复图");

                    if sel_count > 0 && !self.op_busy {
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new(format!("移入隔离区 ({sel_count} 张)"))
                                        .color(Color32::WHITE)
                                        .size(12.5),
                                )
                                .fill(Color32::from_rgb(217, 119, 6)),
                            )
                            .clicked()
                        {
                            let ids: Vec<i64> = self.browse_selected.iter().copied().collect();
                            self.confirm_modal = Some(ConfirmModal {
                                title: "确认移入安全隔离区".into(),
                                body: format!(
                                    "即将把已选的 {} 张图片{}移入同盘隔离区（{}）。\n不会永久删除，随时可在“隔离区 & 撤销”一键还原。",
                                    ids.len(),
                                    if self.include_dup_group { "（含同组重复副本）" } else { "" },
                                    self.stats.quarantine_dir
                                ),
                                confirm_label: format!("确认移动 {} 张", ids.len()),
                                danger: false,
                                action: ConfirmAction::QuarantineIds {
                                    ids,
                                    reason: format!("browse:{}", self.filter.category),
                                    include_dup_group: self.include_dup_group,
                                },
                            });
                        }
                        if danger_button(ui, &format!("直接彻底删除 ({sel_count} 张)")).clicked() {
                            let ids: Vec<i64> = self.browse_selected.iter().copied().collect();
                            self.confirm_modal = Some(ConfirmModal {
                                title: "高危操作：跳过隔离区直接永久删除".into(),
                                body: format!(
                                    "即将跳过隔离区与回收站，直接永久删除已选的 {} 张图片{}！\n使用多线程 NTFS POSIX 极速直删，立即释放硬盘空间，删除后无法撤销！",
                                    ids.len(),
                                    if self.include_dup_group { "（含同组重复副本）" } else { "" }
                                ),
                                confirm_label: format!("确认直接彻底删除 {} 张（不可恢复）", ids.len()),
                                danger: true,
                                action: ConfirmAction::DirectDeleteIds {
                                    ids,
                                    include_dup_group: self.include_dup_group,
                                },
                            });
                        }
                    }

                    if self.browse_page.total_count > 0 && !self.op_busy {
                        if ui
                            .small_button(format!("整类移入隔离区 ({} 张)", self.browse_page.total_count))
                            .clicked()
                        {
                            self.confirm_modal = Some(ConfirmModal {
                                title: "确认按当前筛选全部移入隔离区".into(),
                                body: format!(
                                    "即将把当前筛选命中的全部 {} 张图片（总计 {}）安全移入隔离区。\n支持一键整批撤销。",
                                    self.browse_page.total_count,
                                    fmt_bytes(self.browse_page.total_bytes)
                                ),
                                confirm_label: "确认整批移入隔离区".into(),
                                danger: false,
                                action: ConfirmAction::QuarantineFiltered {
                                    filter: self.filter.clone(),
                                    include_dup_group: self.include_dup_group,
                                },
                            });
                        }
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new(format!(
                                        "整类直接彻底删除 ({} 张)",
                                        self.browse_page.total_count
                                    ))
                                    .color(Color32::WHITE)
                                    .size(12.0),
                                )
                                .fill(Color32::from_rgb(185, 28, 28)),
                            )
                            .on_hover_text("不移动到隔离区，多线程 POSIX 直接永久删除当前筛选的全部图片（极快、不可撤销）")
                            .clicked()
                        {
                            self.confirm_modal = Some(ConfirmModal {
                                title: "高危操作：整类跳过隔离区直接永久删除".into(),
                                body: format!(
                                    "即将跳过隔离区与回收站，直接永久删除当前筛选命中的全部 {} 张图片（总计 {}）{}！\n采用多线程 NTFS POSIX 极速直删，几秒释放海量空间，但删除后【绝对无法恢复】！\n请先确认当前筛选分类（如截图/表情包）无误。",
                                    self.browse_page.total_count,
                                    fmt_bytes(self.browse_page.total_bytes),
                                    if self.include_dup_group { "（含同组重复副本）" } else { "" }
                                ),
                                confirm_label: format!(
                                    "确认直接彻底删除全部 {} 张（不可恢复）",
                                    self.browse_page.total_count
                                ),
                                danger: true,
                                action: ConfirmAction::DirectDeleteFiltered {
                                    filter: self.filter.clone(),
                                    include_dup_group: self.include_dup_group,
                                },
                            });
                        }
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui
                            .add_enabled(self.filter.page < total_pages, egui::Button::new("下一页 >").small())
                            .clicked()
                        {
                            *page_delta = 1;
                        }
                        ui.label(
                            RichText::new(format!("第 {} / {} 页", self.filter.page, total_pages))
                                .color(TEXT_MUTED)
                                .size(12.5),
                        );
                        if ui
                            .add_enabled(self.filter.page > 1, egui::Button::new("< 上一页").small())
                            .clicked()
                        {
                            *page_delta = -1;
                        }
                    });
                });
            });
    }

    fn render_search(&mut self, ui: &mut egui::Ui) {
        if !self.stats.model_status.text_search_ready {
            card_frame(ui, |ui| {
                ui.label(RichText::new("中文自由搜图扩展包未安装").color(WARNING).size(16.0).strong());
                ui.add_space(6.0);
                ui.label(
                    RichText::new(format!(
                        "请将 text_pruned_int8.onnx（128 MB）与 pruned_tokenizer.json（2.7 MB）放入模型目录：\n{}",
                        self.paths.models_dir.display()
                    ))
                    .color(TEXT_MUTED),
                );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if primary_button(ui, "打开 models 目录").clicked() {
                        open_path_async(self.paths.models_dir.clone());
                    }
                    if ui.button("放好后点击重新检测").clicked() {
                        self.refresh_all();
                    }
                });
            });
            return;
        }

        card_frame(ui, |ui| {
            ui.label(RichText::new("离线中文 AI 语义搜图（纯 Rust 毫秒级检索，100% 本地无联网）").size(15.0).strong());
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let edit = ui.add(
                    egui::TextEdit::singleline(&mut self.search_query)
                        .desired_width(ui.available_width() - 120.0)
                        .hint_text("输入任意中文词，如：二次元动漫 / 熊猫头搞笑表情包 / 聊天记录截图 / 二维码"),
                );
                let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if (primary_button(ui, if self.search_running { "搜索中..." } else { "开始搜图" }).clicked()
                    || enter)
                    && !self.search_running
                {
                    self.start_search();
                }
            });

            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("快捷词：").color(TEXT_MUTED).size(12.0));
                for preset in [
                    "二次元动漫插画",
                    "搞笑熊猫头表情包",
                    "聊天记录软件截图",
                    "二维码文档表格",
                    "真实生活风景照片",
                    "游戏角色立绘海报",
                ] {
                    if ui.small_button(preset).clicked() {
                        self.search_query = preset.to_string();
                        self.start_search();
                    }
                }
            });

            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.label("相似度阈值：");
                ui.add(egui::Slider::new(&mut self.search_min_sim, 0.03..=0.25).fixed_decimals(2));
                ui.add_space(10.0);
                ui.checkbox(&mut self.search_sort_size, "按文件体积从大到小排");
                ui.add_space(10.0);
                ui.label("展示上限：");
                egui::ComboBox::from_id_salt("s_lim")
                    .selected_text(format!("{} 张", self.search_limit))
                    .width(72.0)
                    .show_ui(ui, |ui| {
                        for l in [60usize, 120, 240, 400] {
                            ui.selectable_value(&mut self.search_limit, l, format!("{l} 张"));
                        }
                    });
                ui.separator();
                render_gallery_zoom_controls(ui, &mut self.gallery_card_w);
            });
        });

        if self.preview_modal.is_none() {
            handle_ctrl_wheel_gallery_zoom(ui.ctx(), &mut self.gallery_card_w);
        }

        ui.add_space(10.0);

        if let Some(sr) = self.search_result.clone() {
            Frame::new()
                .fill(BG_CARD_ALT)
                .stroke(Stroke::new(1.0_f32, BORDER_COLOR))
                .corner_radius(CornerRadius::same(7))
                .inner_margin(Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(format!(
                                "“{}” 命中 {} 张（{}），展示前 {} 张 · 耗时 {:.1} ms",
                                sr.query,
                                sr.total_count,
                                fmt_bytes(sr.total_bytes),
                                sr.items.len(),
                                sr.elapsed_ms
                            ))
                            .strong(),
                        );
                        if ui.small_button("全选当前展示").clicked() {
                            for it in &sr.items {
                                self.search_selected.insert(it.id);
                            }
                        }
                        if ui.small_button("清空勾选").clicked() {
                            self.search_selected.clear();
                        }
                        let sel_n = self.search_selected.len();
                        if sel_n > 0 && !self.op_busy {
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new(format!("移入隔离区 ({sel_n} 张)"))
                                            .color(Color32::WHITE)
                                            .size(12.5),
                                    )
                                    .fill(Color32::from_rgb(217, 119, 6)),
                                )
                                .clicked()
                            {
                                let ids: Vec<i64> = self.search_selected.iter().copied().collect();
                                self.confirm_modal = Some(ConfirmModal {
                                    title: "确认移入安全隔离区".into(),
                                    body: format!(
                                        "即将把搜图选中的 {} 张图片安全移入隔离区，支持一键撤销。",
                                        ids.len()
                                    ),
                                    confirm_label: format!("确认移动 {} 张", ids.len()),
                                    danger: false,
                                    action: ConfirmAction::QuarantineIds {
                                        ids,
                                        reason: format!("search:{}", sr.query),
                                        include_dup_group: self.include_dup_group,
                                    },
                                });
                            }
                            if danger_button(ui, &format!("直接彻底删除 ({sel_n} 张)")).clicked() {
                                let ids: Vec<i64> = self.search_selected.iter().copied().collect();
                                self.confirm_modal = Some(ConfirmModal {
                                    title: "高危操作：跳过隔离区直接永久删除".into(),
                                    body: format!(
                                        "即将直接永久删除搜图选中的 {} 张图片（跳过隔离区，不可恢复）！",
                                        ids.len()
                                    ),
                                    confirm_label: format!("确认直接彻底删除 {} 张", ids.len()),
                                    danger: true,
                                    action: ConfirmAction::DirectDeleteIds {
                                        ids,
                                        include_dup_group: self.include_dup_group,
                                    },
                                });
                            }
                        }
                        if !sr.all_ids.is_empty() && !self.op_busy {
                            if ui
                                .small_button(format!("全部命中移入隔离区 ({} 张)", sr.all_ids.len()))
                                .clicked()
                            {
                                let ids = sr.all_ids.clone();
                                self.confirm_modal = Some(ConfirmModal {
                                    title: "确认把全部搜图命中移入隔离区".into(),
                                    body: format!(
                                        "即将把“{}”命中的全部 {} 张图片（{}）安全移入隔离区，支持一键撤销。",
                                        sr.query,
                                        ids.len(),
                                        fmt_bytes(sr.total_bytes)
                                    ),
                                    confirm_label: format!("确认全部移入 ({} 张)", ids.len()),
                                    danger: false,
                                    action: ConfirmAction::QuarantineIds {
                                        ids,
                                        reason: format!("search_all:{}", sr.query),
                                        include_dup_group: self.include_dup_group,
                                    },
                                });
                            }
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new(format!(
                                            "全部命中直接删除 ({} 张)",
                                            sr.all_ids.len()
                                        ))
                                        .color(Color32::WHITE)
                                        .size(12.0),
                                    )
                                    .fill(Color32::from_rgb(185, 28, 28)),
                                )
                                .clicked()
                            {
                                let ids = sr.all_ids.clone();
                                self.confirm_modal = Some(ConfirmModal {
                                    title: "高危操作：全部搜图命中直接永久删除".into(),
                                    body: format!(
                                        "即将跳过隔离区，直接永久删除“{}”命中的全部 {} 张图片（{}）！删除后不可恢复！",
                                        sr.query,
                                        ids.len(),
                                        fmt_bytes(sr.total_bytes)
                                    ),
                                    confirm_label: format!("确认直接彻底删除 {} 张（不可恢复）", ids.len()),
                                    danger: true,
                                    action: ConfirmAction::DirectDeleteIds {
                                        ids,
                                        include_dup_group: self.include_dup_group,
                                    },
                                });
                            }
                        }
                    });
                });

            ui.add_space(8.0);
            let mut preview_idx = None;
            ScrollArea::vertical()
                .id_salt("search_grid_scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    render_image_grid(
                        ui,
                        &sr.items,
                        &mut self.search_selected,
                        &mut self.thumbs,
                        self.gallery_card_w,
                        &mut preview_idx,
                    );
                });
            if let Some(idx) = preview_idx {
                self.open_preview(sr.items, idx);
            }
        }
    }

    fn render_dedup(&mut self, ui: &mut egui::Ui) {
        let mut tier_changed = false;
        card_frame(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                for (key, lbl) in [
                    ("exact", "L1 精确完全相同"),
                    ("strict_visual", "L2 严格同图（防换字）"),
                    ("similar_review", "L3 相似复核（仅人工）"),
                ] {
                    let active = self.dedup_tier == key;
                    let cnt = self.stats.dedup.get(key).map(|s| s.groups).unwrap_or(0);
                    let btn = egui::Button::new(format!("{lbl} ({cnt})")).fill(if active {
                        ACCENT
                    } else {
                        BG_CARD_ALT
                    });
                    if ui.add(btn).clicked() && !active {
                        self.dedup_tier = key.to_string();
                        self.dedup_page_num = 1;
                        tier_changed = true;
                    }
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let running = self.pipe_progress.read().unwrap().running;
                    if ui
                        .add_enabled(!running, egui::Button::new("仅运行三级去重（秒读已扫图库）"))
                        .clicked()
                    {
                        self.active_tab = ActiveTab::Scan;
                        self.start_scan(true);
                    }
                });
            });
            ui.add_space(8.0);

            let is_auto_safe = self.dedup_tier != "similar_review";
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(format!(
                        "共 {} 组待处理 · 同后缀安全可省 {}（总计 {}）",
                        self.dedup_data.total_groups,
                        fmt_bytes(self.dedup_data.same_ext_savable_bytes),
                        fmt_bytes(self.dedup_data.total_savable_bytes)
                    ))
                    .strong(),
                );
                if is_auto_safe {
                    ui.checkbox(&mut self.dedup_same_ext_only, "仅替换同后缀副本（防聊天软件裂图）");
                    if self.dedup_data.total_groups > 0 && !self.op_busy {
                        if primary_button(
                            ui,
                            &format!("一键硬链接合并本层全部 {} 组", self.dedup_data.total_groups),
                        )
                        .clicked()
                        {
                            self.confirm_modal = Some(ConfirmModal {
                                title: "确认整层无损硬链接合并".into(),
                                body: format!(
                                    "即将把当前层全部 {} 组重复图中较低画质的副本先移至隔离区备份，再在原路径创建指向最高画质原图的硬链接。\n可释放约 {}，且聊天记录不裂图、随时可一键撤销。",
                                    self.dedup_data.total_groups,
                                    fmt_bytes(if self.dedup_same_ext_only {
                                        self.dedup_data.same_ext_savable_bytes
                                    } else {
                                        self.dedup_data.total_savable_bytes
                                    })
                                ),
                                confirm_label: "确认开始硬链接合并".into(),
                                danger: false,
                                action: ConfirmAction::HardlinkAllTier {
                                    tier: self.dedup_tier.clone(),
                                    same_ext_only: self.dedup_same_ext_only,
                                },
                            });
                        }
                    }
                } else {
                    ui.label(
                        RichText::new("L3 相似图可能包含不同配字或连拍，请人工点击预览确认，不建议盲目自动合并。")
                            .color(WARNING),
                    );
                }
            });
        });

        if tier_changed {
            self.reload_dedup();
        }

        ui.add_space(10.0);

        let groups_snap = self.dedup_data.groups.clone();
        let total_pages = (((self.dedup_data.total_groups as usize) + self.dedup_page_size - 1)
            / self.dedup_page_size.max(1))
        .max(1);
        let mut page_delta: i32 = 0;

        ScrollArea::vertical()
            .id_salt("dedup_groups_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if groups_snap.is_empty() {
                    ui.add_space(40.0);
                    ui.centered_and_justified(|ui| {
                        ui.label(RichText::new("当前层级暂无待处理的重复图组。").color(TEXT_MUTED).size(15.0));
                    });
                } else {
                    for g in &groups_snap {
                        card_frame(ui, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(RichText::new(format!("组 #{}", g.id)).strong().color(ACCENT));
                                ui.label(format!("共 {} 张", g.member_count));
                                ui.label(
                                    RichText::new(format!(
                                        "同后缀可省 {} · 相似度 {:.3} · 4×4局部差 {:.3}",
                                        fmt_bytes(g.same_ext_savable_bytes),
                                        g.avg_sim,
                                        g.max_tile_diff
                                    ))
                                    .color(TEXT_MUTED)
                                    .size(12.5),
                                );
                                if g.has_cross_ext {
                                    badge_pill(ui, "含跨后缀", WARNING);
                                }
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if g.tier != "similar_review" && !self.op_busy {
                                        if ui.button("硬链接合并本组").clicked() {
                                            self.confirm_modal = Some(ConfirmModal {
                                                title: format!("合并重复组 #{}", g.id),
                                                body: format!(
                                                    "保留最高画质原图，将本组其余{}副本替换为硬链接（释放 {}），原文件备份至隔离区支持撤销。",
                                                    if self.dedup_same_ext_only { "同后缀" } else { "全部" },
                                                    fmt_bytes(if self.dedup_same_ext_only {
                                                        g.same_ext_savable_bytes
                                                    } else {
                                                        g.savable_bytes
                                                    })
                                                ),
                                                confirm_label: "确认合并本组".into(),
                                                danger: false,
                                                action: ConfirmAction::HardlinkGroups {
                                                    group_ids: vec![g.id],
                                                    same_ext_only: self.dedup_same_ext_only,
                                                },
                                            });
                                        }
                                    }
                                });
                            });
                            ui.add_space(8.0);
                            ScrollArea::horizontal()
                                .id_salt(format!("dup_m_{}", g.id))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        for (mi, m) in g.members.iter().enumerate() {
                                            let border = if m.is_keeper { SUCCESS } else { BORDER_COLOR };
                                            Frame::new()
                                                .fill(BG_CARD_ALT)
                                                .stroke(Stroke::new(if m.is_keeper { 2.0_f32 } else { 1.0_f32 }, border))
                                                .corner_radius(CornerRadius::same(7))
                                                .inner_margin(Margin::same(6))
                                                .show(ui, |ui| {
                                                    ui.vertical(|ui| {
                                                        ui.set_width(156.0);
                                                        ui.set_max_width(156.0);
                                                        let thumb_resp = draw_thumb_box(
                                                            ui,
                                                            m.id,
                                                            &m.path,
                                                            Vec2::new(156.0, 122.0),
                                                            &mut self.thumbs,
                                                        );
                                                        if thumb_resp.clicked() {
                                                            let preview_items: Vec<ImageItem> = g
                                                                .members
                                                                .iter()
                                                                .map(|mm| ImageItem {
                                                                    id: mm.id,
                                                                    path: mm.path.clone(),
                                                                    rel_path: mm.rel_path.clone(),
                                                                    ext: mm.ext.clone(),
                                                                    size_bytes: mm.size_bytes,
                                                                    width: mm.width,
                                                                    height: mm.height,
                                                                    is_animated: false,
                                                                    top_category: g.tier.clone(),
                                                                    category_label: if mm.is_keeper {
                                                                        "保留原图".into()
                                                                    } else {
                                                                        "重复副本".into()
                                                                    },
                                                                    category_color: if mm.is_keeper {
                                                                        "#10b981".into()
                                                                    } else {
                                                                        "#f59e0b".into()
                                                                    },
                                                                    top_score: mm.sim_to_keeper,
                                                                    search_sim: None,
                                                                })
                                                                .collect();
                                                            self.open_preview(preview_items, mi);
                                                        }
                                                        ui.add_space(5.0);
                                                        ui.horizontal(|ui| {
                                                            if m.is_keeper {
                                                                badge_pill(ui, "保留原图", SUCCESS);
                                                            } else if m.same_ext {
                                                                badge_pill(ui, "将被替换", WARNING);
                                                            } else {
                                                                badge_pill(ui, "跨后缀跳过", TEXT_MUTED);
                                                            }
                                                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                                                ui.label(
                                                                    RichText::new(m.ext.trim_start_matches('.').to_uppercase())
                                                                        .color(TEXT_MUTED)
                                                                        .size(11.0),
                                                                );
                                                            });
                                                        });
                                                        ui.label(
                                                            RichText::new(format!(
                                                                "{} · {}×{}",
                                                                fmt_bytes(m.size_bytes),
                                                                m.width,
                                                                m.height
                                                            ))
                                                            .size(11.5),
                                                        );
                                                        if !m.is_keeper && !self.op_busy && g.tier == "similar_review" {
                                                            if ui.small_button("单张移入隔离区").clicked() {
                                                                self.confirm_modal = Some(ConfirmModal {
                                                                    title: "移入隔离区".into(),
                                                                    body: format!("确认将 {} 移入安全隔离区？", m.rel_path),
                                                                    confirm_label: "确认移动".into(),
                                                                    danger: true,
                                                                    action: ConfirmAction::QuarantineIds {
                                                                        ids: vec![m.id],
                                                                        reason: "dedup_l3_manual".into(),
                                                                        include_dup_group: false,
                                                                    },
                                                                });
                                                            }
                                                        }
                                                    });
                                                });
                                            ui.add_space(6.0);
                                        }
                                    });
                                });
                        });
                        ui.add_space(10.0);
                    }
                }

                // Dedup pagination
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(self.dedup_page_num > 1, egui::Button::new("< 上一页"))
                        .clicked()
                    {
                        page_delta = -1;
                    }
                    ui.label(format!("第 {} / {} 页", self.dedup_page_num, total_pages));
                    if ui
                        .add_enabled(self.dedup_page_num < total_pages, egui::Button::new("下一页 >"))
                        .clicked()
                    {
                        page_delta = 1;
                    }
                });
            });

        if page_delta != 0 {
            let next_p = if page_delta < 0 {
                self.dedup_page_num.saturating_sub(1).max(1)
            } else {
                (self.dedup_page_num + 1).min(total_pages)
            };
            if next_p != self.dedup_page_num {
                self.dedup_page_num = next_p;
                self.reload_dedup();
            }
        }
    }

    fn render_quarantine(&mut self, ui: &mut egui::Ui) {
        ScrollArea::vertical().show(ui, |ui| {
            card_frame(ui, |ui| {
                ui.label(RichText::new("安全隔离区路径设置（建议放在与原图库同一盘符，实现瞬间原子移动）").size(15.0).strong());
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.quarantine_input)
                            .desired_width(ui.available_width() - 340.0),
                    );
                    if ui.button("选择目录...").clicked() {
                        if let Some(p) = rfd::FileDialog::new().pick_folder() {
                            self.quarantine_input = p.to_string_lossy().to_string();
                        }
                    }
                    if primary_button(ui, "保存并测试写入").clicked() {
                        let p = PathBuf::from(self.quarantine_input.trim());
                        match test_quarantine_writable(&p) {
                            Ok(msg) => {
                                if let Ok(conn) = open_db(&self.paths.db_path) {
                                    let _ = save_quarantine_dir(&conn, self.quarantine_input.trim());
                                }
                                self.refresh_all();
                                self.show_toast(ToastKind::Success, msg);
                            }
                            Err(e) => {
                                self.show_toast(ToastKind::Error, format!("目录不可写：{e}"));
                            }
                        }
                    }
                    if ui.button("在资源管理器打开").clicked() {
                        let p = PathBuf::from(&self.stats.quarantine_dir);
                        let _ = std::fs::create_dir_all(&p);
                        open_path_async(p);
                    }
                });
            });

            ui.add_space(14.0);

            // Turbo Parallel Purge Card (10,000-40,000 files/sec, bypasses slow Windows Explorer!)
            card_frame(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new("多线程极速清空隔离区（跳过 Windows 回收站，直删比资源管理器快 50~100 倍！）")
                                .size(15.0)
                                .strong(),
                        );
                        let disk_summary = if self.quarantine_scanning {
                            "正在统计隔离区当前磁盘占用...".to_string()
                        } else {
                            format!(
                                "当前隔离区磁盘实存：{} 个文件 · 共占用 {}（彻底删除后立即释放真实硬盘空间，不可恢复）",
                                self.quarantine_disk.file_count,
                                fmt_bytes(self.quarantine_disk.total_bytes)
                            )
                        };
                        ui.label(RichText::new(disk_summary).color(TEXT_MUTED).size(12.5));
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if !self.op_busy && self.quarantine_disk.file_count > 0 {
                            if danger_button(
                                ui,
                                &format!(
                                    "极速彻底清空隔离区（释放 {}）",
                                    fmt_bytes(self.quarantine_disk.total_bytes)
                                ),
                            )
                            .clicked()
                            {
                                self.confirm_modal = Some(ConfirmModal {
                                    title: "危险操作：确认彻底清空整个隔离区？".into(),
                                    body: format!(
                                        "即将使用多线程并行永久删除隔离区（{}）内的全部 {} 个文件（共 {}），跳过回收站、不可恢复！\n\n确认你已不再需要撤销这些图片后再继续。",
                                        self.stats.quarantine_dir,
                                        self.quarantine_disk.file_count,
                                        fmt_bytes(self.quarantine_disk.total_bytes)
                                    ),
                                    confirm_label: format!(
                                        "永久彻底删除 {} 个文件",
                                        self.quarantine_disk.file_count
                                    ),
                                    danger: true,
                                    action: ConfirmAction::PurgeAllQuarantine,
                                });
                            }
                        }
                        if ui.button("重新统计占用").clicked() {
                            self.spawn_quarantine_disk_scan();
                        }
                    });
                });
            });

            ui.add_space(14.0);

            card_frame(ui, |ui| {
                ui.label(RichText::new("操作批次历史 · 一键撤销 / 分批彻底删除").size(15.0).strong());
                ui.add_space(8.0);

                if self.operations.is_empty() {
                    ui.label(RichText::new("暂无清理或硬链接操作记录。").color(TEXT_MUTED));
                } else {
                    for op in self.operations.clone() {
                        let is_purged = op.active_count == 0 && op.purged_count > 0;
                        let is_reverted = op.active_count == 0 && !is_purged;
                        Frame::new()
                            .fill(BG_CARD_ALT)
                            .stroke(Stroke::new(1.0_f32, BORDER_COLOR))
                            .corner_radius(CornerRadius::same(7))
                            .inner_margin(Margin::symmetric(12, 8))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.horizontal_wrapped(|ui| {
                                    let (tag, col) = if op.action == "hardlink_replace" {
                                        ("硬链接替换", ACCENT)
                                    } else {
                                        ("移入隔离区", WARNING)
                                    };
                                    badge_pill(ui, tag, col);
                                    ui.label(RichText::new(&op.batch_id).monospace().strong());
                                    ui.label(
                                        RichText::new(format!(
                                            "{} · {} 个文件（待处理 {} 个 · {}）· 原因：{}",
                                            format_unix_ts(op.created_at),
                                            op.file_count,
                                            op.active_count,
                                            fmt_bytes(op.total_bytes),
                                            op.reason
                                        ))
                                        .color(TEXT_MUTED)
                                        .size(12.5),
                                    );
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if is_purged {
                                            badge_pill(ui, "已彻底清空", TEXT_MUTED);
                                        } else if is_reverted {
                                            badge_pill(ui, "已撤销还原", SUCCESS);
                                        } else if !self.op_busy {
                                            if danger_button(ui, "彻底删除本批").clicked() {
                                                self.confirm_modal = Some(ConfirmModal {
                                                    title: "确认彻底删除本批备份".into(),
                                                    body: format!(
                                                        "即将多线程永久删除批次 {} 内的 {} 个文件（释放 {}），跳过回收站、不可撤销！",
                                                        op.batch_id,
                                                        op.active_count,
                                                        fmt_bytes(op.total_bytes)
                                                    ),
                                                    confirm_label: "确认永久删除".into(),
                                                    danger: true,
                                                    action: ConfirmAction::PurgeBatch {
                                                        batch_id: op.batch_id.clone(),
                                                    },
                                                });
                                            }
                                            if ui.button("一键撤销本批").clicked() {
                                                self.confirm_modal = Some(ConfirmModal {
                                                    title: "确认一键撤销".into(),
                                                    body: format!(
                                                        "将把批次 {} 的 {} 个文件从隔离区完整恢复回原位置。",
                                                        op.batch_id, op.active_count
                                                    ),
                                                    confirm_label: "确认撤销恢复".into(),
                                                    danger: false,
                                                    action: ConfirmAction::UndoBatch {
                                                        batch_id: op.batch_id.clone(),
                                                    },
                                                });
                                            }
                                        }
                                    });
                                });
                            });
                        ui.add_space(6.0);
                    }
                }
            });
        });
    }

    fn render_confirm_modal(&mut self, ctx: &egui::Context) {
        let mut chosen: Option<ConfirmAction> = None;
        let mut close = false;

        if let Some(ref modal) = self.confirm_modal {
            egui::Window::new(&modal.title)
                .id(Id::new("picdiet_confirm_modal"))
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
                .default_width(440.0)
                .max_width(460.0)
                .show(ctx, |ui| {
                    ui.add_space(4.0);
                    ui.label(RichText::new(&modal.body).size(13.5));
                    ui.add_space(16.0);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let ok_btn = if modal.danger {
                            danger_button(ui, &modal.confirm_label)
                        } else {
                            primary_button(ui, &modal.confirm_label)
                        };
                        if ok_btn.clicked() {
                            chosen = Some(modal.action.clone());
                            close = true;
                        }
                        if ui.button("取消").clicked() {
                            close = true;
                        }
                    });
                });
        }

        if close {
            self.confirm_modal = None;
        }
        if let Some(act) = chosen {
            self.execute_confirm_action(act);
        }
    }

    fn render_preview_modal(&mut self, ctx: &egui::Context) {
        let mut close = false;
        let mut nav_delta: i32 = 0;
        let mut quick_quarantine: Option<(i64, String)> = None;
        let mut quick_direct_delete: Option<(i64, String)> = None;
        let mut zoom_action: Option<f32> = None; // Some(factor) multiply; special: -1.0 = fit, -2.0 = 1:1
        let mut toggle_pause = false;

        if self.preview_modal.is_some() && self.confirm_modal.is_none() {
            ctx.input(|i| {
                if i.key_pressed(egui::Key::Escape) {
                    close = true;
                } else if i.key_pressed(egui::Key::ArrowLeft) || i.key_pressed(egui::Key::A) {
                    nav_delta = -1;
                } else if i.key_pressed(egui::Key::ArrowRight) || i.key_pressed(egui::Key::D) {
                    nav_delta = 1;
                } else if i.key_pressed(egui::Key::Plus) || i.key_pressed(egui::Key::Equals) {
                    zoom_action = Some(1.25);
                } else if i.key_pressed(egui::Key::Minus) {
                    zoom_action = Some(0.8);
                } else if i.key_pressed(egui::Key::Num0) {
                    zoom_action = Some(-1.0); // Fit
                } else if i.key_pressed(egui::Key::Num1) {
                    zoom_action = Some(-2.0); // 1:1
                } else if i.key_pressed(egui::Key::Space) {
                    toggle_pause = true;
                } else if i.key_pressed(egui::Key::Delete) {
                    if let Some(ref pm) = self.preview_modal {
                        let it = &pm.items[pm.index];
                        quick_quarantine = Some((it.id, it.rel_path.clone()));
                    }
                }
            });
        }

        // Advance animated GIF timer cleanly
        if let Some(ref mut pm) = self.preview_modal {
            if pm.frames.len() > 1 && !pm.paused {
                let now = Instant::now();
                if now >= pm.next_frame_at {
                    pm.cur_frame = (pm.cur_frame + 1) % pm.frames.len();
                    let d = pm.frames[pm.cur_frame].1;
                    pm.next_frame_at = now + d;
                }
                let wait = pm.next_frame_at.saturating_duration_since(Instant::now());
                ctx.request_repaint_after(wait.max(Duration::from_millis(16)));
            }
        }

        let op_busy = self.op_busy;
        if let Some(ref mut pm) = self.preview_modal {
            let item = pm.items[pm.index].clone();
            let total_items = pm.items.len();
            let cur_idx = pm.index;
            let screen = ctx.screen_rect().size();
            let win_size = Vec2::new((screen.x * 0.88).min(1200.0), (screen.y * 0.88).min(820.0));

            egui::Window::new(format!("原图预览  ({} / {})", cur_idx + 1, total_items))
                .id(Id::new("picdiet_preview_modal"))
                .collapsible(false)
                .resizable(true)
                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
                .default_size(win_size)
                .show(ctx, |ui| {
                    // Row 1: Prominent Prev/Next + Zoom controls + Actions (always visible at top!)
                    ui.horizontal_wrapped(|ui| {
                        if ui
                            .add_enabled(cur_idx > 0, egui::Button::new("< 上一张 (←)"))
                            .clicked()
                        {
                            nav_delta = -1;
                        }
                        if ui
                            .add_enabled(cur_idx + 1 < total_items, egui::Button::new("下一张 (→) >"))
                            .clicked()
                        {
                            nav_delta = 1;
                        }
                        ui.separator();

                        if ui.small_button(" - ").on_hover_text("缩小 (-)").clicked() {
                            zoom_action = Some(0.8);
                        }
                        let zoom_lbl = match pm.explicit_zoom {
                            None => "适应".to_string(),
                            Some(z) => format!("{:.0}%", z * 100.0),
                        };
                        if ui.small_button(&zoom_lbl).on_hover_text("点击恢复适应窗口 (0)").clicked() {
                            zoom_action = Some(-1.0);
                        }
                        if ui.small_button(" + ").on_hover_text("放大 (+)").clicked() {
                            zoom_action = Some(1.25);
                        }
                        if ui.small_button("1:1").on_hover_text("原始像素大小 (1)").clicked() {
                            zoom_action = Some(-2.0);
                        }

                        if pm.frames.len() > 1 {
                            ui.separator();
                            let f_lbl = if pm.truncated {
                                format!("动图 {}/{}+", pm.cur_frame + 1, pm.frames.len())
                            } else {
                                format!("动图 {}/{}", pm.cur_frame + 1, pm.frames.len())
                            };
                            badge_pill(ui, &f_lbl, WARNING);
                            let p_lbl = if pm.paused { "继续(空格)" } else { "暂停(空格)" };
                            if ui.small_button(p_lbl).clicked() {
                                toggle_pause = true;
                            }
                        }

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.button("关闭 (Esc)").clicked() {
                                close = true;
                            }
                            if !op_busy && danger_button(ui, "直接彻底删除").clicked() {
                                quick_direct_delete = Some((item.id, item.rel_path.clone()));
                            }
                            if !op_busy
                                && ui
                                    .add(
                                        egui::Button::new(
                                            RichText::new("移入隔离区 (Del)").color(Color32::WHITE),
                                        )
                                        .fill(Color32::from_rgb(217, 119, 6)),
                                    )
                                    .clicked()
                            {
                                quick_quarantine = Some((item.id, item.rel_path.clone()));
                            }
                            if ui.button("定位文件").clicked() {
                                reveal_in_explorer_async(PathBuf::from(&item.path));
                            }
                            if ui.button("系统查看器").clicked() {
                                open_path_async(PathBuf::from(&item.path));
                            }
                        });
                    });

                    // Row 2: Compact metadata + gesture hint
                    ui.horizontal_wrapped(|ui| {
                        badge_pill(
                            ui,
                            short_cat_badge(&item.top_category),
                            parse_hex_color(&item.category_color),
                        );
                        ui.label(
                            RichText::new(format!(
                                "{} · {}×{} · {}",
                                fmt_bytes(item.size_bytes),
                                item.width,
                                item.height,
                                item.rel_path
                            ))
                            .size(12.0),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(
                                RichText::new("滚轮缩放 · 拖拽平移 · 双击放大/还原 · ←/→ 切图")
                                    .color(TEXT_MUTED)
                                    .size(11.0),
                            );
                        });
                    });
                    ui.separator();

                    // Interactive Clipped Zoom/Pan Canvas
                    let avail = Vec2::new(
                        ui.available_width().max(260.0),
                        (ui.available_height() - 4.0).max(240.0),
                    );
                    let (canvas_rect, resp) = ui.allocate_exact_size(avail, Sense::click_and_drag());
                    let painter = ui.painter().with_clip_rect(canvas_rect);
                    painter.rect_filled(canvas_rect, CornerRadius::same(6), Color32::from_rgb(8, 12, 22));

                    if let Some((ref tex, _)) = pm.frames.get(pm.cur_frame) {
                        let ts = tex.size_vec2();
                        // Fit scale nicely fills viewport (even upscaling small GIFs up to 2.0x!)
                        let fit_scale = (avail.x / ts.x.max(1.0))
                            .min(avail.y / ts.y.max(1.0))
                            .min(2.0);

                        // Apply button/keyboard zoom action
                        if let Some(za) = zoom_action.take() {
                            if za == -1.0 {
                                pm.explicit_zoom = None;
                                pm.pan = Vec2::ZERO;
                            } else if za == -2.0 {
                                pm.explicit_zoom = Some(1.0);
                                pm.pan = Vec2::ZERO;
                            } else {
                                let cur = pm.explicit_zoom.unwrap_or(fit_scale);
                                pm.explicit_zoom = Some((cur * za).clamp(0.15, 8.0));
                            }
                        }

                        // Mouse wheel zoom directly over canvas!
                        if resp.hovered() {
                            let scroll_y = ctx.input(|i| i.smooth_scroll_delta.y);
                            if scroll_y.abs() > 0.5 {
                                let factor = if scroll_y > 0.0 { 1.16 } else { 1.0 / 1.16 };
                                let cur = pm.explicit_zoom.unwrap_or(fit_scale);
                                let next = (cur * factor).clamp(0.15, 8.0);
                                pm.explicit_zoom = Some(next);
                            }
                        }

                        // Double-click toggles Fit <-> 2x zoomed!
                        if resp.double_clicked() {
                            if pm.explicit_zoom.is_none() {
                                pm.explicit_zoom = Some((fit_scale * 2.0).max(1.5).min(4.0));
                            } else {
                                pm.explicit_zoom = None;
                                pm.pan = Vec2::ZERO;
                            }
                        }

                        // Drag to pan when zoomed in
                        if resp.dragged() {
                            pm.pan += resp.drag_delta();
                        }

                        let eff_scale = pm.explicit_zoom.unwrap_or(fit_scale);
                        let draw_size = ts * eff_scale;
                        let max_pan_x = ((draw_size.x - avail.x) * 0.5).max(0.0);
                        let max_pan_y = ((draw_size.y - avail.y) * 0.5).max(0.0);
                        pm.pan.x = pm.pan.x.clamp(-max_pan_x, max_pan_x);
                        pm.pan.y = pm.pan.y.clamp(-max_pan_y, max_pan_y);

                        let img_rect =
                            egui::Rect::from_center_size(canvas_rect.center() + pm.pan, draw_size);
                        painter.image(
                            tex.id(),
                            img_rect,
                            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                            Color32::WHITE,
                        );
                    } else if pm.loading {
                        painter.text(
                            canvas_rect.center(),
                            egui::Align2::CENTER_CENTER,
                            "正在解码高清原图 / 动图帧...",
                            egui::FontId::proportional(15.0),
                            TEXT_MUTED,
                        );
                    } else {
                        painter.text(
                            canvas_rect.center(),
                            egui::Align2::CENTER_CENTER,
                            "无法解码该图片文件",
                            egui::FontId::proportional(15.0),
                            DANGER,
                        );
                    }

                    // Semi-transparent left/right edge overlay nav arrows (clickable, conflict-free with canvas drag!)
                    let arrow_sz = Vec2::new(46.0, 76.0);
                    let hover_pos = resp.hover_pos();
                    let click_pos = if resp.clicked() {
                        ctx.input(|i| i.pointer.interact_pos())
                    } else {
                        None
                    };
                    if cur_idx > 0 {
                        let left_rect = egui::Rect::from_center_size(
                            egui::pos2(canvas_rect.min.x + 32.0, canvas_rect.center().y),
                            arrow_sz,
                        );
                        let is_hov = hover_pos.map(|p| left_rect.contains(p)).unwrap_or(false);
                        let bg = if is_hov {
                            Color32::from_rgba_unmultiplied(99, 102, 241, 210)
                        } else {
                            Color32::from_rgba_unmultiplied(15, 23, 42, 145)
                        };
                        painter.rect_filled(left_rect, CornerRadius::same(8), bg);
                        painter.text(
                            left_rect.center(),
                            egui::Align2::CENTER_CENTER,
                            "<",
                            egui::FontId::proportional(28.0),
                            Color32::WHITE,
                        );
                        if click_pos.map(|p| left_rect.contains(p)).unwrap_or(false) {
                            nav_delta = -1;
                        }
                    }
                    if cur_idx + 1 < total_items {
                        let right_rect = egui::Rect::from_center_size(
                            egui::pos2(canvas_rect.max.x - 32.0, canvas_rect.center().y),
                            arrow_sz,
                        );
                        let is_hov = hover_pos.map(|p| right_rect.contains(p)).unwrap_or(false);
                        let bg = if is_hov {
                            Color32::from_rgba_unmultiplied(99, 102, 241, 210)
                        } else {
                            Color32::from_rgba_unmultiplied(15, 23, 42, 145)
                        };
                        painter.rect_filled(right_rect, CornerRadius::same(8), bg);
                        painter.text(
                            right_rect.center(),
                            egui::Align2::CENTER_CENTER,
                            ">",
                            egui::FontId::proportional(28.0),
                            Color32::WHITE,
                        );
                        if click_pos.map(|p| right_rect.contains(p)).unwrap_or(false) {
                            nav_delta = 1;
                        }
                    }
                });
        }

        if toggle_pause {
            if let Some(ref mut pm) = self.preview_modal {
                pm.paused = !pm.paused;
                if !pm.paused {
                    pm.next_frame_at = Instant::now();
                }
            }
        }

        if let Some((qid, rel)) = quick_quarantine {
            close = true;
            self.confirm_modal = Some(ConfirmModal {
                title: "确认移入隔离区".into(),
                body: format!("确认将 {rel} 移入安全隔离区？"),
                confirm_label: "确认移动".into(),
                danger: false,
                action: ConfirmAction::QuarantineIds {
                    ids: vec![qid],
                    reason: "preview_single".into(),
                    include_dup_group: self.include_dup_group,
                },
            });
        } else if let Some((did, rel)) = quick_direct_delete {
            close = true;
            self.confirm_modal = Some(ConfirmModal {
                title: "高危操作：跳过隔离区直接永久删除".into(),
                body: format!("确认跳过隔离区直接永久删除 {rel}？删除后无法恢复！"),
                confirm_label: "确认直接彻底删除".into(),
                danger: true,
                action: ConfirmAction::DirectDeleteIds {
                    ids: vec![did],
                    include_dup_group: self.include_dup_group,
                },
            });
        }

        if close {
            self.preview_modal = None;
        } else if nav_delta != 0 {
            let next_load = if let Some(ref mut pm) = self.preview_modal {
                let new_idx = if nav_delta < 0 {
                    pm.index.saturating_sub(1)
                } else {
                    (pm.index + 1).min(pm.items.len() - 1)
                };
                if new_idx != pm.index {
                    pm.index = new_idx;
                    pm.loaded_id = pm.items[new_idx].id;
                    pm.loading = true;
                    pm.frames.clear();
                    pm.cur_frame = 0;
                    pm.paused = false;
                    pm.truncated = false;
                    pm.explicit_zoom = None;
                    pm.pan = Vec2::ZERO;
                    Some((pm.items[new_idx].id, pm.items[new_idx].path.clone()))
                } else {
                    None
                }
            } else {
                None
            };
            if let Some((id, path)) = next_load {
                self.spawn_preview_decode(id, path);
            }
        }
    }

    fn render_drag_overlay(&self, ctx: &egui::Context) {
        let hovering = ctx.input(|i| !i.raw.hovered_files.is_empty());
        if !hovering {
            return;
        }
        let painter = ctx.layer_painter(egui::LayerId::new(
            egui::Order::Foreground,
            Id::new("drag_drop_overlay"),
        ));
        let rect = ctx.screen_rect();
        painter.rect_filled(rect, 0.0, Color32::from_rgba_unmultiplied(15, 23, 42, 195));
        painter.rect_stroke(
            rect.shrink(24.0),
            CornerRadius::same(14),
            Stroke::new(3.0_f32, ACCENT),
            egui::StrokeKind::Inside,
        );
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            "松开鼠标，立即将文件夹载入 PicDiet 扫描分析",
            egui::FontId::proportional(22.0),
            Color32::WHITE,
        );
    }
}

// ---------- Reusable Native UI Components ----------

fn card_frame<R>(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui) -> R) -> R {
    Frame::new()
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0_f32, BORDER_COLOR))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::same(14))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            add_contents(ui)
        })
        .inner
}

fn kpi_card(ui: &mut egui::Ui, title: &str, value: &str, sub: &str, accent: Color32) {
    card_frame(ui, |ui| {
        ui.label(RichText::new(title).color(TEXT_MUTED).size(12.5));
        ui.add_space(4.0);
        ui.label(RichText::new(value).color(accent).strong().size(22.0));
        ui.add_space(2.0);
        ui.label(RichText::new(sub).color(TEXT_MUTED).size(11.5));
    });
}

fn badge_pill(ui: &mut egui::Ui, text: &str, color: Color32) {
    Frame::new()
        .fill(Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 36))
        .stroke(Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 120)))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(7, 2))
        .show(ui, |ui| {
            ui.label(RichText::new(text).color(color).size(11.0).strong());
        });
}

fn stat_chip(ui: &mut egui::Ui, k: &str, v: &str) {
    Frame::new()
        .fill(BG_CARD_ALT)
        .stroke(Stroke::new(1.0_f32, BORDER_COLOR))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::symmetric(8, 4))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(format!("{k}:")).color(TEXT_MUTED).size(12.0));
                ui.label(RichText::new(v).strong().size(12.0));
            });
        });
}

fn primary_button(ui: &mut egui::Ui, label: &str) -> egui::Response {
    ui.add(
        egui::Button::new(RichText::new(label).color(Color32::WHITE).strong())
            .fill(ACCENT)
            .corner_radius(CornerRadius::same(6)),
    )
}

fn danger_button(ui: &mut egui::Ui, label: &str) -> egui::Response {
    ui.add(
        egui::Button::new(RichText::new(label).color(Color32::WHITE).strong())
            .fill(DANGER)
            .corner_radius(CornerRadius::same(6)),
    )
}

fn draw_progress_bar(ui: &mut egui::Ui, ratio: f32, color: Color32, height: f32) -> egui::Response {
    let width = ui.available_width().max(40.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same((height / 2.0) as u8), Color32::from_rgb(15, 23, 42));
    if ratio > 0.001 {
        let mut fill_rect = rect;
        fill_rect.max.x = rect.min.x + rect.width() * ratio.clamp(0.0, 1.0);
        p.rect_filled(fill_rect, CornerRadius::same((height / 2.0) as u8), color);
    }
    resp
}

fn draw_thumb_box(
    ui: &mut egui::Ui,
    id: i64,
    path: &str,
    box_size: Vec2,
    thumbs: &mut ThumbManager,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(box_size, Sense::click());
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(6), Color32::from_rgb(12, 18, 32));

    if let Some(tex) = thumbs.get_or_request(id, path) {
        let ts = tex.size_vec2();
        let scale = (box_size.x / ts.x.max(1.0)).min(box_size.y / ts.y.max(1.0));
        let draw_size = ts * scale;
        let img_rect = egui::Rect::from_center_size(rect.center(), draw_size);
        painter.image(
            tex.id(),
            img_rect,
            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
            Color32::WHITE,
        );
    } else {
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            "加载中...",
            egui::FontId::proportional(11.5),
            TEXT_MUTED,
        );
    }

    if resp.hovered() {
        painter.rect_stroke(
            rect,
            CornerRadius::same(6),
            Stroke::new(1.5_f32, ACCENT),
            egui::StrokeKind::Inside,
        );
    }
    resp
}

fn short_cat_badge(key: &str) -> &'static str {
    match key {
        "anime" => "动漫",
        "meme" => "表情包",
        "screenshot" => "截图",
        "document" => "文档",
        "photo" => "照片",
        "artwork_3d" => "3D立绘",
        _ => "未分类",
    }
}

fn render_gallery_zoom_controls(ui: &mut egui::Ui, card_w: &mut f32) {
    ui.label("视图大小：");
    for (lbl, target_w) in [
        ("紧凑", 160.0_f32),
        ("标准", 220.0_f32),
        ("大图", 320.0_f32),
        ("超大(2-3列)", 430.0_f32),
    ] {
        let active = (*card_w - target_w).abs() < 32.0;
        let btn = egui::Button::new(RichText::new(lbl).size(11.5))
            .fill(if active { ACCENT } else { BG_CARD_ALT })
            .small();
        if ui.add(btn).clicked() {
            *card_w = target_w;
        }
    }
    ui.add(
        egui::Slider::new(card_w, 150.0..=540.0)
            .show_value(false)
            .step_by(10.0),
    )
    .on_hover_text("拖动或按住 Ctrl + 鼠标滚轮自由缩放卡片大小（支持一行 2~7 张）");
}

fn handle_ctrl_wheel_gallery_zoom(ctx: &egui::Context, card_w: &mut f32) {
    let delta = ctx.input(|i| {
        if i.modifiers.ctrl {
            let zd = i.zoom_delta();
            if (zd - 1.0).abs() > 0.001 {
                Some(zd)
            } else if i.raw_scroll_delta.y.abs() > 0.5 {
                Some(if i.raw_scroll_delta.y > 0.0 { 1.12 } else { 1.0 / 1.12 })
            } else {
                None
            }
        } else {
            None
        }
    });
    if let Some(mult) = delta {
        *card_w = (*card_w * mult).clamp(150.0, 540.0);
    }
}

fn render_image_grid(
    ui: &mut egui::Ui,
    items: &[ImageItem],
    selected: &mut HashSet<i64>,
    thumbs: &mut ThumbManager,
    target_card_w: f32,
    preview_idx: &mut Option<usize>,
) {
    let avail_w = (ui.available_width() - 8.0).max(220.0);
    let min_card_w = target_card_w.clamp(150.0, 540.0);
    let gap = 10.0;
    let cols = ((avail_w + gap) / (min_card_w + gap)).floor().max(1.0) as usize;
    let card_outer_w = (avail_w - gap * (cols.saturating_sub(1) as f32)) / (cols as f32);
    let inner_w = (card_outer_w - 18.0).max(130.0);
    let thumb_h = (inner_w * 0.78).clamp(118.0, 410.0);

    for (row_idx, chunk) in items.chunks(cols).enumerate() {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            for (ci, item) in chunk.iter().enumerate() {
                let global_idx = row_idx * cols + ci;
                let is_sel = selected.contains(&item.id);
                let fill = if is_sel {
                    Color32::from_rgb(46, 26, 38)
                } else {
                    BG_CARD
                };
                let border = if is_sel {
                    Stroke::new(2.0_f32, DANGER)
                } else {
                    Stroke::new(1.0_f32, BORDER_COLOR)
                };

                Frame::new()
                    .fill(fill)
                    .stroke(border)
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::same(8))
                    .show(ui, |ui| {
                        // CRITICAL: explicit vertical layout inside horizontal row so thumb & metadata stack vertically!
                        ui.vertical(|ui| {
                            ui.set_width(inner_w);
                            ui.set_max_width(inner_w);
                            let resp = draw_thumb_box(
                                ui,
                                item.id,
                                &item.path,
                                Vec2::new(inner_w, thumb_h),
                                thumbs,
                            );
                            if resp.clicked() {
                                *preview_idx = Some(global_idx);
                            }

                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                ui.set_width(inner_w);
                                let mut checked = is_sel;
                                if ui.checkbox(&mut checked, "").changed() {
                                    if checked {
                                        selected.insert(item.id);
                                    } else {
                                        selected.remove(&item.id);
                                    }
                                }
                                badge_pill(
                                    ui,
                                    short_cat_badge(&item.top_category),
                                    parse_hex_color(&item.category_color),
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    ui.label(
                                        RichText::new(fmt_bytes(item.size_bytes))
                                            .strong()
                                            .size(12.0),
                                    );
                                });
                            });

                            ui.add_space(2.0);
                            ui.horizontal(|ui| {
                                ui.set_width(inner_w);
                                let meta = if let Some(sim) = item.search_sim {
                                    format!(
                                        "{} · 匹配{:.2} · {}×{}",
                                        item.ext.trim_start_matches('.').to_uppercase(),
                                        sim,
                                        item.width,
                                        item.height
                                    )
                                } else {
                                    format!(
                                        "{} · {}×{} · {:.0}%",
                                        item.ext.trim_start_matches('.').to_uppercase(),
                                        item.width,
                                        item.height,
                                        item.top_score * 100.0
                                    )
                                };
                                ui.label(RichText::new(meta).color(TEXT_MUTED).size(11.0));
                                if item.is_animated {
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        badge_pill(ui, "动图", WARNING);
                                    });
                                }
                            });
                        });
                    });
            }
        });
        ui.add_space(gap);
    }
}
