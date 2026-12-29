use eframe::egui::{self, ColorImage, TextureHandle, TextureOptions};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use crate::scanner::{encode_jpeg_thumb, open_image_by_content, thumb_cache_path, to_white_rgb};

const MAX_CACHED_TEXTURES: usize = 360;
const WORKER_THREADS: usize = 4;

struct ThumbJob {
    id: i64,
    path: String,
    high_priority: bool,
}

struct LoadedThumb {
    id: i64,
    image: Option<ColorImage>,
}

struct JobQueue {
    high: VecDeque<(i64, String)>,
    low: VecDeque<(i64, String)>,
    closed: bool,
}

pub struct ThumbManager {
    queue: Arc<(Mutex<JobQueue>, Condvar)>,
    rx: Receiver<LoadedThumb>,
    textures: HashMap<i64, Option<TextureHandle>>,
    lru_order: VecDeque<i64>,
    in_flight: HashSet<i64>,
    ctx_holder: Arc<Mutex<Option<egui::Context>>>,
}

impl ThumbManager {
    pub fn new(thumb_dir: PathBuf) -> Self {
        let queue = Arc::new((
            Mutex::new(JobQueue {
                high: VecDeque::new(),
                low: VecDeque::new(),
                closed: false,
            }),
            Condvar::new(),
        ));
        let (tx, rx): (Sender<LoadedThumb>, Receiver<LoadedThumb>) = mpsc::channel();
        let ctx_holder: Arc<Mutex<Option<egui::Context>>> = Arc::new(Mutex::new(None));

        for _ in 0..WORKER_THREADS {
            let q = Arc::clone(&queue);
            let tx_c = tx.clone();
            let tdir = thumb_dir.clone();
            let ctx_c = Arc::clone(&ctx_holder);

            std::thread::spawn(move || loop {
                let job = {
                    let (lock, cvar) = &*q;
                    let mut guard = lock.lock().unwrap();
                    while guard.high.is_empty() && guard.low.is_empty() && !guard.closed {
                        guard = cvar.wait(guard).unwrap();
                    }
                    if guard.closed {
                        break;
                    }
                    if let Some((id, path)) = guard.high.pop_front() {
                        ThumbJob { id, path, high_priority: true }
                    } else if let Some((id, path)) = guard.low.pop_front() {
                        ThumbJob { id, path, high_priority: false }
                    } else {
                        continue;
                    }
                };

                let _ = job.high_priority;
                let color_img = decode_thumb_color_image(&tdir, job.id, &job.path);
                let _ = tx_c.send(LoadedThumb {
                    id: job.id,
                    image: color_img,
                });
                if let Some(ref ctx) = *ctx_c.lock().unwrap() {
                    ctx.request_repaint();
                }
            });
        }

        Self {
            queue,
            rx,
            textures: HashMap::new(),
            lru_order: VecDeque::new(),
            in_flight: HashSet::new(),
            ctx_holder,
        }
    }

    pub fn poll_uploads(&mut self, ctx: &egui::Context) {
        if self.ctx_holder.lock().unwrap().is_none() {
            *self.ctx_holder.lock().unwrap() = Some(ctx.clone());
        }
        // Upload up to 16 decoded thumbnails per frame to keep 60+ FPS silky smooth
        let mut uploaded = 0;
        while uploaded < 16 {
            match self.rx.try_recv() {
                Ok(item) => {
                    self.in_flight.remove(&item.id);
                    let handle = item.image.map(|ci| {
                        ctx.load_texture(
                            format!("thumb_{}", item.id),
                            ci,
                            TextureOptions::LINEAR,
                        )
                    });
                    self.insert_cache(item.id, handle);
                    uploaded += 1;
                }
                Err(_) => break,
            }
        }
        if uploaded >= 16 {
            ctx.request_repaint();
        }
    }

    fn insert_cache(&mut self, id: i64, handle: Option<TextureHandle>) {
        if !self.textures.contains_key(&id) {
            self.lru_order.push_back(id);
        }
        self.textures.insert(id, handle);
        while self.lru_order.len() > MAX_CACHED_TEXTURES {
            if let Some(old_id) = self.lru_order.pop_front() {
                self.textures.remove(&old_id);
            }
        }
    }

    /// Returns cached TextureHandle if ready; otherwise queues a high-priority async load.
    pub fn get_or_request(&mut self, id: i64, path: &str) -> Option<&TextureHandle> {
        if self.textures.contains_key(&id) {
            return self.textures.get(&id).and_then(|o| o.as_ref());
        }
        if self.in_flight.insert(id) {
            let (lock, cvar) = &*self.queue;
            let mut guard = lock.lock().unwrap();
            guard.high.push_back((id, path.to_string()));
            cvar.notify_one();
        }
        None
    }

    /// Background prewarm for next-page thumbnails (low priority).
    pub fn prewarm_low(&mut self, pairs: &[(i64, String)]) {
        let (lock, cvar) = &*self.queue;
        let mut guard = lock.lock().unwrap();
        // Clear stale low-priority backlog when switching pages & free their in_flight markers
        while let Some((old_id, _)) = guard.low.pop_front() {
            self.in_flight.remove(&old_id);
        }
        let mut added = 0;
        for (id, path) in pairs {
            if !self.textures.contains_key(id) && self.in_flight.insert(*id) {
                guard.low.push_back((*id, path.clone()));
                added += 1;
            }
        }
        if added > 0 {
            cvar.notify_all();
        }
    }
}

impl Drop for ThumbManager {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.queue;
        if let Ok(mut guard) = lock.lock() {
            guard.closed = true;
            cvar.notify_all();
        }
    }
}

fn decode_thumb_color_image(thumb_dir: &Path, image_id: i64, src_path: &str) -> Option<ColorImage> {
    let cf = thumb_cache_path(thumb_dir, image_id);
    if let Ok(bytes) = std::fs::read(&cf) {
        if let Ok(im) = image::load_from_memory(&bytes) {
            let rgba = im.to_rgba8();
            let size = [rgba.width() as usize, rgba.height() as usize];
            return Some(ColorImage::from_rgba_unmultiplied(size, rgba.as_raw()));
        }
    }

    let im = open_image_by_content(src_path)?;
    // Cache at 512px max side so thumbnails stay razor-sharp even in giant 2-3 column gallery mode!
    let rgb = to_white_rgb(&im, Some(512));
    if let Some(jpeg) = encode_jpeg_thumb(&rgb, 512, 80) {
        if let Some(parent) = cf.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(&cf, &jpeg);
    }
    let size = [rgb.width() as usize, rgb.height() as usize];
    Some(ColorImage::from_rgb(size, rgb.as_raw()))
}

pub enum PreviewDecoded {
    Static(ColorImage),
    Animated {
        frames: Vec<(ColorImage, Duration)>,
        truncated: bool,
    },
}

/// Decode preview for the native lightbox:
/// - Animated GIFs: decodes up to 120 frames (<= 720px) with exact frame delays so GIFs animate smoothly!
/// - Static images: decodes up to 1600px crisp preview.
pub fn decode_preview_frames(path: &str) -> Option<PreviewDecoded> {
    // Sniff first 6 bytes for GIF87a / GIF89a (handles QQ files even if extension is odd)
    let is_gif = std::fs::File::open(path)
        .ok()
        .and_then(|mut f| {
            use std::io::Read;
            let mut hdr = [0u8; 6];
            f.read_exact(&mut hdr).ok()?;
            Some(&hdr == b"GIF87a" || &hdr == b"GIF89a")
        })
        .unwrap_or(false);

    if is_gif {
        if let Ok(file) = std::fs::File::open(path) {
            let reader = std::io::BufReader::new(file);
            if let Ok(dec) = image::codecs::gif::GifDecoder::new(reader) {
                use image::AnimationDecoder;
                let mut frames_out: Vec<(ColorImage, Duration)> = Vec::new();
                let mut truncated = false;
                const MAX_GIF_FRAMES: usize = 120;

                for frame_res in dec.into_frames() {
                    let Ok(frame) = frame_res else { break };
                    if frames_out.len() >= MAX_GIF_FRAMES {
                        truncated = true;
                        break;
                    }
                    let (num, den) = frame.delay().numer_denom_ms();
                    let raw_ms = if den == 0 { 100 } else { (num / den).max(20) };
                    let delay = Duration::from_millis((raw_ms as u64).clamp(20, 2000));
                    let dyn_img = image::DynamicImage::ImageRgba8(frame.into_buffer());
                    let rgb = to_white_rgb(&dyn_img, Some(720));
                    let size = [rgb.width() as usize, rgb.height() as usize];
                    frames_out.push((ColorImage::from_rgb(size, rgb.as_raw()), delay));
                }

                if frames_out.len() > 1 {
                    return Some(PreviewDecoded::Animated {
                        frames: frames_out,
                        truncated,
                    });
                } else if let Some((first, _)) = frames_out.into_iter().next() {
                    return Some(PreviewDecoded::Static(first));
                }
            }
        }
    }

    let im = open_image_by_content(path)?;
    let rgb = to_white_rgb(&im, Some(2400));
    let size = [rgb.width() as usize, rgb.height() as usize];
    Some(PreviewDecoded::Static(ColorImage::from_rgb(size, rgb.as_raw())))
}
