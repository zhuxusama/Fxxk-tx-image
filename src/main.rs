mod ai;
mod config;
mod db;
mod dedup;
mod ops;
mod scanner;
mod server;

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
    about = "PicDiet — Ultra-lightweight local AI image cleaner & lossless hardlink deduplicator"
)]
struct Cli {
    /// Listen host
    #[arg(long, default_value = "127.0.0.1")]
    host: String,

    /// Listen port
    #[arg(long, default_value_t = 8765)]
    port: u16,

    /// Do not open web browser automatically on startup
    #[arg(long)]
    no_open: bool,

    /// Optional CLI-only scan mode (scans target dir and exits without starting server)
    #[arg(long)]
    scan: Option<PathBuf>,

    /// Limit images when running --scan
    #[arg(long)]
    limit: Option<usize>,

    /// Batch size for ONNX vision inference
    #[arg(long, default_value_t = 64)]
    batch_size: usize,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let paths = AppPaths::discover();
    let mstatus = probe_model_status(&paths);

    println!("================================================================");
    println!("  PicDiet v{} — Native Rust + ONNX Runtime Local Image Cleaner", env!("CARGO_PKG_VERSION"));
    println!("  App Dir   : {}", paths.app_dir.display());
    println!("  Database  : {}", paths.db_path.display());
    println!(
        "  Vision AI : {}",
        if mstatus.vision_ready {
            format!("{} ({})", mstatus.vision_model, mstatus.vision_backend)
        } else {
            "Zero-Model Mode (drop student_fp16.onnx into models/ to enable AI)".into()
        }
    );
    println!(
        "  TextSearch: {}",
        if mstatus.text_search_ready {
            format!("{} (Chinese/English offline search ready)", mstatus.text_model)
        } else {
            "Not installed (optional plugin: text_pruned_int8.onnx)".into()
        }
    );
    println!("================================================================");

    if let Some(target_dir) = cli.scan {
        let prog = Arc::new(RwLock::new(PipelineProgress::default()));
        let stop = Arc::new(AtomicBool::new(false));
        run_scan_pipeline(
            &paths,
            &target_dir,
            cli.limit,
            cli.batch_size,
            true,
            false,
            prog,
            stop,
        )?;
        return Ok(());
    }

    let state = Arc::new(server::AppState::new(paths)?);
    let app = server::build_router(state);
    let addr = format!("{}:{}", cli.host, cli.port);
    let url = format!("http://{addr}");
    println!("  Web UI    : {url}");
    println!("  Press Ctrl+C to exit.\n");

    let listener = tokio::net::TcpListener::bind(&addr).await?;
    if !cli.no_open {
        let open_url = url.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(600)).await;
            let _ = open::that(&open_url);
        });
    }

    axum::serve(listener, app).await?;
    Ok(())
}
