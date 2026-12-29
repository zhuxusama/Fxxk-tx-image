use anyhow::{anyhow, Result};
#[cfg(target_os = "windows")]
use ort::execution_providers::directml::PerformancePreference;
#[cfg(target_os = "windows")]
use ort::execution_providers::DirectMLExecutionProvider;
use ort::session::builder::GraphOptimizationLevel;
use ort::session::Session;
use ort::value::Tensor;
use serde::Serialize;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use tokenizers::Tokenizer;

use crate::config::{AppPaths, CATEGORIES, EMB_DIM, IMG_SIZE};

static ORT_INIT: OnceLock<Result<String, String>> = OnceLock::new();

#[derive(Debug, Clone, Serialize)]
pub struct ModelStatus {
    pub ort_loaded: bool,
    pub ort_path: String,
    pub vision_ready: bool,
    pub vision_model: String,
    pub vision_backend: String,
    pub text_search_ready: bool,
    pub text_model: String,
}

fn default_ort_dylib_name() -> &'static str {
    #[cfg(target_os = "windows")]
    {
        "onnxruntime.dll"
    }
    #[cfg(target_os = "macos")]
    {
        "libonnxruntime.dylib"
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        "libonnxruntime.so"
    }
}

fn find_ort_dylib(paths: &AppPaths) -> Option<PathBuf> {
    let name = default_ort_dylib_name();
    let candidates = [
        paths.app_dir.join(name),
        paths.models_dir.join(name),
        PathBuf::from(name),
    ];
    candidates.into_iter().find(|p| p.exists())
}

pub fn ensure_ort_initialized(paths: &AppPaths) -> Result<String> {
    let res = ORT_INIT.get_or_init(|| {
        if let Some(dylib) = find_ort_dylib(paths) {
            match ort::init_from(&dylib) {
                Ok(builder) => {
                    builder.commit();
                    Ok(dylib.to_string_lossy().to_string())
                }
                Err(e) => Err(format!("ort::init_from({}) failed: {e}", dylib.display())),
            }
        } else {
            let name = default_ort_dylib_name();
            match ort::init_from(name) {
                Ok(builder) => {
                    builder.commit();
                    Ok(format!("{name} (PATH)"))
                }
                Err(e) => Err(format!("onnxruntime dynamic library not found: {e}")),
            }
        }
    });
    match res {
        Ok(s) => Ok(s.clone()),
        Err(e) => Err(anyhow!("{e}")),
    }
}

pub struct VisionEngine {
    session: Mutex<Session>,
    pub model_name: String,
    pub backend_name: String,
}

impl VisionEngine {
    pub fn try_load(paths: &AppPaths) -> Result<Self> {
        ensure_ort_initialized(paths)?;

        let fp16 = paths.models_dir.join("student_fp16.onnx");
        let int8 = paths.models_dir.join("student_int8.onnx");
        let fp32 = paths.models_dir.join("student_fp32.onnx");

        // Try DirectML GPU first on Windows with FP16 (912+ img/s, 98.28% accuracy) -> fallback to CPU INT8 (350+ img/s)
        #[cfg(target_os = "windows")]
        {
            use ort::execution_providers::ExecutionProvider;
            let dml_ep = DirectMLExecutionProvider::default();
            if dml_ep.is_available().unwrap_or(false) {
                let dml_candidates = [&fp16, &fp32, &int8];
                for cand in dml_candidates {
                    if !cand.exists() {
                        continue;
                    }
                    if let Ok(builder) = Session::builder() {
                        if let Ok(mut b) = builder
                            .with_optimization_level(GraphOptimizationLevel::Level3)
                            .and_then(|b| b.with_memory_pattern(false))
                            .and_then(|b| b.with_parallel_execution(false))
                            .and_then(|b| {
                                b.with_execution_providers([DirectMLExecutionProvider::default()
                                    .with_performance_preference(
                                        PerformancePreference::HighPerformance,
                                    )
                                    .build()])
                            })
                        {
                            if let Ok(sess) = b.commit_from_file(cand) {
                                return Ok(Self {
                                    session: Mutex::new(sess),
                                    model_name: cand
                                        .file_name()
                                        .unwrap_or_default()
                                        .to_string_lossy()
                                        .to_string(),
                                    backend_name: "DirectML 高性能 GPU".to_string(),
                                });
                            }
                        }
                    }
                }
            }
        }

        // Pure CPU fallback: prefer INT8 (4 MB, 350+ img/s)
        let cpu_candidates = [&int8, &fp32, &fp16];
        for cand in cpu_candidates {
            if !cand.exists() {
                continue;
            }
            let sess = Session::builder()
                .map_err(|e| anyhow!("{e}"))?
                .with_optimization_level(GraphOptimizationLevel::Level3)
                .map_err(|e| anyhow!("{e}"))?
                .with_intra_threads(num_cpus())
                .map_err(|e| anyhow!("{e}"))?
                .commit_from_file(cand)
                .map_err(|e| anyhow!("Failed to load {}: {e}", cand.display()))?;
            return Ok(Self {
                session: Mutex::new(sess),
                model_name: cand
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string(),
                backend_name: "CPU".to_string(),
            });
        }

        Err(anyhow!(
            "No vision model found in {} (expected student_fp16.onnx or student_int8.onnx)",
            paths.models_dir.display()
        ))
    }

    /// Run batch inference padded to a fixed batch size so DirectML never recompiles shaders
    /// when a batch has corrupt images or is the final partial chunk.
    pub fn infer_batch_padded(
        &self,
        valid_count: usize,
        fixed_batch: usize,
        mut nchw_f32: Vec<f32>,
    ) -> Result<Vec<(String, f32, String, Vec<f32>)>> {
        if valid_count == 0 {
            return Ok(Vec::new());
        }
        let eff_batch = fixed_batch.max(valid_count);
        let one_len = 3usize * (IMG_SIZE as usize) * (IMG_SIZE as usize);
        let target_len = eff_batch * one_len;
        if nchw_f32.len() < target_len {
            nchw_f32.resize(target_len, 0.0f32);
        }

        let input_tensor = Tensor::from_array((
            [eff_batch, 3usize, IMG_SIZE as usize, IMG_SIZE as usize],
            nchw_f32,
        ))?;

        let mut sess = self.session.lock().map_err(|_| anyhow!("session lock poisoned"))?;
        let outputs = sess.run(ort::inputs!["pixel_values" => input_tensor])?;

        let (_l_shape, logits_slice) = outputs["logits"].try_extract_tensor::<f32>()?;
        let (_e_shape, emb_slice) = outputs["embedding"].try_extract_tensor::<f32>()?;

        let n_cls = CATEGORIES.len();
        let mut results = Vec::with_capacity(valid_count);

        for i in 0..valid_count {
            let l_row = &logits_slice[i * n_cls..(i + 1) * n_cls];
            let max_l = l_row.iter().copied().fold(f32::NEG_INFINITY, f32::max);
            let mut probs = vec![0.0f32; n_cls];
            let mut sum_e = 0.0f32;
            for (j, &v) in l_row.iter().enumerate() {
                let e = (v - max_l).exp();
                probs[j] = e;
                sum_e += e;
            }
            let mut best_idx = 0usize;
            let mut best_p = -1.0f32;
            let mut map = serde_json::Map::with_capacity(n_cls);
            for (j, p) in probs.iter_mut().enumerate() {
                *p /= sum_e.max(1e-6);
                if *p > best_p {
                    best_p = *p;
                    best_idx = j;
                }
                let rounded = (*p * 10000.0).round() / 10000.0;
                map.insert(CATEGORIES[j].key.to_string(), serde_json::json!(rounded));
            }

            let e_row = &emb_slice[i * EMB_DIM..(i + 1) * EMB_DIM];
            let norm = e_row.iter().map(|v| v * v).sum::<f32>().sqrt().max(1e-6);
            let norm_vec: Vec<f32> = e_row.iter().map(|v| v / norm).collect();

            results.push((
                CATEGORIES[best_idx].key.to_string(),
                best_p,
                serde_json::Value::Object(map).to_string(),
                norm_vec,
            ));
        }

        Ok(results)
    }
}

pub struct TextSearchEngine {
    session: Mutex<Session>,
    tokenizer: Tokenizer,
}

impl TextSearchEngine {
    pub fn try_load(paths: &AppPaths) -> Result<Self> {
        ensure_ort_initialized(paths)?;
        let model_path = paths.models_dir.join("text_pruned_int8.onnx");
        let tok_path = paths.models_dir.join("pruned_tokenizer.json");
        if !model_path.exists() || !tok_path.exists() {
            return Err(anyhow!(
                "中文搜图扩展包未安装：请将 text_pruned_int8.onnx 与 pruned_tokenizer.json 放入 {}",
                paths.models_dir.display()
            ));
        }

        let tokenizer = Tokenizer::from_file(&tok_path)
            .map_err(|e| anyhow!("Failed to load tokenizer {}: {e}", tok_path.display()))?;
        let sess = Session::builder()
            .map_err(|e| anyhow!("{e}"))?
            .with_optimization_level(GraphOptimizationLevel::Level3)
            .map_err(|e| anyhow!("{e}"))?
            .with_intra_threads(4)
            .map_err(|e| anyhow!("{e}"))?
            .commit_from_file(&model_path)
            .map_err(|e| anyhow!("Failed to load {}: {e}", model_path.display()))?;

        Ok(Self {
            session: Mutex::new(sess),
            tokenizer,
        })
    }

    pub fn encode_query(&self, text: &str) -> Result<Vec<f32>> {
        let lower = text.trim().to_lowercase();
        let enc = self
            .tokenizer
            .encode(lower, false)
            .map_err(|e| anyhow!("Tokenizer encode failed: {e}"))?;

        let mut ids: Vec<i64> = enc.get_ids().iter().take(63).map(|&id| id as i64).collect();
        ids.push(1); // SigLIP2 Gemma EOS=1
        while ids.len() < 64 {
            ids.push(0); // PAD=0
        }

        let input_tensor = Tensor::from_array(([1usize, 64usize], ids))?;
        let mut sess = self.session.lock().map_err(|_| anyhow!("text session lock poisoned"))?;
        let outputs = sess.run(ort::inputs!["input_ids" => input_tensor])?;
        let (_shape, vec_slice) = outputs["text_embeds"].try_extract_tensor::<f32>()?;
        let norm = vec_slice.iter().map(|v| v * v).sum::<f32>().sqrt().max(1e-6);
        Ok(vec_slice.iter().map(|v| v / norm).collect())
    }
}

pub fn probe_model_status(paths: &AppPaths) -> ModelStatus {
    let ort_res = ensure_ort_initialized(paths);
    let (ort_loaded, ort_path) = match ort_res {
        Ok(p) => (true, p),
        Err(e) => (false, e.to_string()),
    };

    let v_model = ["student_fp16.onnx", "student_int8.onnx", "student_fp32.onnx"]
        .into_iter()
        .find(|m| paths.models_dir.join(m).exists())
        .unwrap_or("")
        .to_string();

    let text_ready = ort_loaded
        && paths.models_dir.join("text_pruned_int8.onnx").exists()
        && paths.models_dir.join("pruned_tokenizer.json").exists();

    ModelStatus {
        ort_loaded,
        ort_path,
        vision_ready: ort_loaded && !v_model.is_empty(),
        vision_model: v_model,
        vision_backend: if ort_loaded {
            "DirectML GPU / CPU".to_string()
        } else {
            "零模型模式".to_string()
        },
        text_search_ready: text_ready,
        text_model: if text_ready {
            "text_pruned_int8.onnx".to_string()
        } else {
            String::new()
        },
    }
}

fn num_cpus() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .min(12)
}
