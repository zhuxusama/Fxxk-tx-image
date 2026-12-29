#![cfg_attr(
    all(not(debug_assertions), not(test), target_os = "windows"),
    windows_subsystem = "windows"
)]

mod ai;
mod config;
mod db;
mod dedup;
mod gui;
mod ops;
mod queries;
mod scanner;
mod thumbs;

use clap::Parser;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};

use crate::ai::probe_model_status;
use crate::config::AppPaths;
use crate::scanner::{run_scan_pipeline, PipelineProgress};

#[derive(Parser, Debug)]
#[command(
    name = "picdiet",
    version,
    about = "PicDiet — Pure-Rust native GUI local AI image cleaner & lossless hardlink deduplicator"
)]
struct Cli {
    /// Optional headless CLI scan mode (scans target dir and exits without opening GUI window)
    #[arg(long)]
    scan: Option<PathBuf>,

    /// Optional headless CLI standalone Stage-3 deduplication mode (runs on existing SQLite DB and exits)
    #[arg(long, default_value_t = false)]
    dedup: bool,

    /// Limit images when running --scan
    #[arg(long)]
    limit: Option<usize>,

    /// Batch size for ONNX vision inference
    #[arg(long, default_value_t = 128)]
    batch_size: usize,

    /// Optional minimum file size in KB to scan (e.g. 200 or 500 to skip tiny stickers)
    #[arg(long, default_value_t = 0)]
    min_kb: u64,
}

#[cfg(target_os = "windows")]
fn attach_parent_console_if_cli() {
    if std::env::args().len() > 1 {
        #[link(name = "kernel32")]
        extern "system" {
            fn AttachConsole(dwProcessId: u32) -> i32;
        }
        unsafe {
            AttachConsole(0xFFFF_FFFF); // ATTACH_PARENT_PROCESS
        }
    }
}

fn main() -> anyhow::Result<()> {
    #[cfg(target_os = "windows")]
    attach_parent_console_if_cli();

    let cli = Cli::parse();
    let paths = AppPaths::discover();

    if cli.dedup {
        println!("================================================================");
        println!(
            "  PicDiet v{} — Stage 3 Turbo Deduplication (CLI Mode)",
            env!("CARGO_PKG_VERSION")
        );
        println!("  Database  : {}", paths.db_path.display());
        println!("================================================================");
        let mut conn = db::open_db(&paths.db_path)?;
        let stop = AtomicBool::new(false);
        let summary = dedup::run_deduplication_with_progress(&mut conn, None, Some(&stop), 0.0, 100.0)?;
        println!(
            "DONE: L1 exact={} ({:.2} MB) | L2 strict={} (same_ext={:.2} MB, total={:.2} MB) | L3 similar={} ({:.2} MB) | elapsed={:.2}s",
            summary.exact_groups,
            summary.exact_savable_mb,
            summary.strict_groups,
            summary.strict_same_ext_savable_mb,
            summary.strict_savable_mb,
            summary.similar_groups,
            summary.similar_savable_mb,
            summary.elapsed_sec
        );
        return Ok(());
    }

    if let Some(target_dir) = cli.scan {
        let mstatus = probe_model_status(&paths);
        println!("================================================================");
        println!(
            "  PicDiet v{} — Pure-Rust Native AI Image Cleaner (CLI Mode)",
            env!("CARGO_PKG_VERSION")
        );
        println!("  App Dir   : {}", paths.app_dir.display());
        println!("  Database  : {}", paths.db_path.display());
        println!(
            "  Vision AI : {}",
            if mstatus.vision_ready {
                format!("{} ({})", mstatus.vision_model, mstatus.vision_backend)
            } else {
                "Zero-Model Mode".into()
            }
        );
        println!(
            "  TextSearch: {}",
            if mstatus.text_search_ready {
                format!("{} (ready)", mstatus.text_model)
            } else {
                "Not installed".into()
            }
        );
        println!("================================================================");

        let prog = Arc::new(RwLock::new(PipelineProgress::default()));
        let stop = Arc::new(AtomicBool::new(false));
        run_scan_pipeline(
            &paths,
            &target_dir,
            cli.limit,
            cli.batch_size,
            cli.min_kb,
            true,
            false,
            prog,
            stop,
        )?;
        return Ok(());
    }

    gui::run_native_app(paths)
}
