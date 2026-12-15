//! 离线翻译引擎：OPUS-MT / NLLB-200 本地模型（ONNX Runtime 推理，完全离线免费）
//! - OPUS-MT：Helsinki-NLP 双语对模型（Xenova ONNX 镜像，int8 量化，每个语言对约30-80MB）
//!   解码：beam search（束宽4）+ merged 解码器 KV cache；decoder_start=<pad>，终止=</s>
//! - NLLB-200：单模型覆盖200语言（Xenova 蒸馏版约600MB），decoder_start=</s> +
//!   强制首 token=目标语言码、源前缀语言码；解码走非 merged 解码器逐步全量前向
//!   （merged 版 KV cache 与 Marian 导出细节存在差异会退化输出，故不使用）
//! - 分发：按需自动下载（hf-mirror.com 优先，huggingface.co 兜底），存 exe 同目录 models/mt/
//! - 路由：OPUS-MT 中↔英专门模型直达，其余语言对经英语中转；NLLB 任意语言对直达
//! - 长文本：超 500 token 自动按句切分打包，逐块翻译后拼接（不丢内容）

use crate::engines::TranslationEngine;
use ort::session::builder::GraphOptimizationLevel;
use ort::session::Session;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use tauri::Emitter;
use std::str::FromStr;
use tokenizers::Tokenizer;

/// 全局 AppHandle（main.rs setup 注入），用于向前端推送下载/加载进度；
/// 测试环境未注入时静默跳过
pub static APP_HANDLE: OnceLock<tauri::AppHandle> = OnceLock::new();

/// 模型下载源：镜像优先（中国大陆可达），官方站兜底
const HF_BASES: [&str; 2] = ["https://hf-mirror.com", "https://huggingface.co"];
const MAX_SRC_TOKENS: usize = 500; // Marian 位置编码上限 512，留余量
const MAX_NEW_TOKENS: usize = 256;
/// 重复抑制：n=2 禁止一切相邻二元组重复（OPUS-MT 小模型复读倾向强，
/// 紧邻重复几乎无合法场景；代价是牺牲"谢谢/慢慢"类叠词，可接受）+ token概率衰减
const NO_REPEAT_NGRAM: usize = 2;
const REPETITION_PENALTY: f32 = 1.2;
/// 紧邻重复（A A）重罚：小模型"park park/貓貓貓"复读的主因；软禁保留"谢谢"类叠词
const ADJACENT_REPEAT_PENALTY: f32 = 4.0;
/// beam search：束宽（HF 对 Marian 类模型的推荐值；批量化实现，速度损失小）
const NUM_BEAMS: usize = 4;
/// 下载进度事件节流：每 8MB 最多推送一次
const DOWNLOAD_EMIT_STEP: u64 = 8 * 1024 * 1024;

fn emit_status(msg: &str) {
    if let Some(h) = APP_HANDLE.get() {
        let _ = h.emit("offline-mt-status", msg.to_string());
    }
}

// ============ 语言与模型目录 ============

fn lang_name(code: &str) -> &str {
    match code {
        "zh" => "中文",
        "en" => "英语",
        "ja" => "日语",
        "ko" => "韩语",
        "ru" => "俄语",
        "fr" => "法语",
        "de" => "德语",
        "es" => "西语",
        "pt" => "葡语",
        _ => code,
    }
}

/// 脚本启发式语言检测（auto 时的离线替代方案）：
/// 谚文→韩、假名→日、汉字→中、西里尔→俄、其余→英
pub fn detect_lang(text: &str) -> &'static str {
    for c in text.chars() {
        let u = c as u32;
        if (0xAC00..=0xD7AF).contains(&u) || (0x1100..=0x11FF).contains(&u) {
            return "ko";
        }
        if (0x3040..=0x309F).contains(&u) || (0x30A0..=0x30FF).contains(&u) {
            return "ja";
        }
        if (0x4E00..=0x9FFF).contains(&u) || (0x3400..=0x4DBF).contains(&u) {
            return "zh";
        }
        if (0x0400..=0x04FF).contains(&u) {
            return "ru";
        }
    }
    "en"
}

/// 直达模型目录：语言对 → HuggingFace 仓库（Xenova ONNX 镜像，int8 量化）
fn pair_repo(from: &str, to: &str) -> Option<&'static str> {
    match (from, to) {
        ("zh", "en") => Some("Xenova/opus-mt-zh-en"),
        ("en", "zh") => Some("Xenova/opus-mt-en-zh"),
        ("ja", "en") => Some("Xenova/opus-mt-ja-en"),
        ("en", "ja") => Some("Xenova/opus-mt-en-ja"),
        ("ko", "en") => Some("Xenova/opus-mt-ko-en"),
        ("en", "ko") => Some("Xenova/opus-mt-en-ko"),
        ("ru", "en") => Some("Xenova/opus-mt-ru-en"),
        ("en", "ru") => Some("Xenova/opus-mt-en-ru"),
        ("fr", "en") => Some("Xenova/opus-mt-fr-en"),
        ("en", "fr") => Some("Xenova/opus-mt-en-fr"),
        ("de", "en") => Some("Xenova/opus-mt-de-en"),
        ("en", "de") => Some("Xenova/opus-mt-en-de"),
        ("es", "en") => Some("Xenova/opus-mt-es-en"),
        ("en", "es") => Some("Xenova/opus-mt-en-es"),
        ("pt", "en") => Some("Xenova/opus-mt-pt-en"),
        ("en", "pt") => Some("Xenova/opus-mt-en-pt"),
        _ => None,
    }
}

/// 翻译路由：返回需要依次执行的 (源,目标) 语言跳。
/// 有直达模型用直达；无直达且两端均含英语可达时经英语中转。
pub fn route(from: &str, to: &str) -> Vec<(&'static str, &'static str)> {
    if from == to {
        return vec![];
    }
    if let Some(_) = pair_repo(from, to) {
        return vec![(boxed_pair(from), boxed_pair(to))];
    }
    if from != "en" && to != "en" {
        if pair_repo(from, "en").is_some() && pair_repo("en", to).is_some() {
            return vec![(boxed_pair(from), "en"), ("en", boxed_pair(to))];
        }
    }
    vec![]
}

const NLLB_REPO: &str = "Xenova/nllb-200-distilled-600M";
const NLLB_MAX_NEW_TOKENS: usize = 128; // 600M CPU 解码较慢，控制上限

/// 长文本分块：单块 token 上限（源前缀/后缀语言 token 占约2个，留余量）
const CHUNK_TOKENS: usize = 400;
/// 无标点超长句硬切的字符窗口（token/字符比最坏约0.8，600字符 < 500 token 上限）
const HARD_SLICE_CHARS: usize = 600;

/// NLLB-200 语言代码映射（内部码 → BCP-47 风格 NLLB 码）
fn nllb_lang(code: &str) -> &'static str {
    match code {
        "zh" => "zho_Hans",
        "en" => "eng_Latn",
        "ja" => "jpn_Jpan",
        "ko" => "kor_Hang",
        "ru" => "rus_Cyrl",
        "fr" => "fra_Latn",
        "de" => "deu_Latn",
        "es" => "spa_Latn",
        "pt" => "por_Latn",
        _ => "eng_Latn",
    }
}

/// 确保 NLLB-200 模型就绪（tokenizer + encoder + merged 解码器）。
/// 精度由 settings.nllb_variant 决定：int8（量化版，约 850MB）/ q4（4bit，约 600MB）。
/// merged 解码器带 KV cache，取代了 v0.4.19 及之前"逐步全量重解码"的慢路径。
pub async fn ensure_nllb_model() -> Result<PathBuf, String> {
    let dir = models_root().join(NLLB_REPO.replace('/', "_"));
    let q4 = crate::system::load_settings().nllb_variant == "q4";
    let enc_name = if q4 {
        "encoder_model_q4.onnx"
    } else {
        "encoder_model_quantized.onnx"
    };
    let dec_name = if q4 {
        "decoder_model_merged_q4.onnx"
    } else {
        "decoder_model_merged_quantized.onnx"
    };
    let files: Vec<(String, PathBuf)> = vec![
        ("tokenizer.json".to_string(), dir.join("tokenizer.json")),
        (format!("onnx/{enc_name}"), dir.join(enc_name)),
        (format!("onnx/{dec_name}"), dir.join(dec_name)),
    ];
    let mut need_download = false;
    for (_, dest) in &files {
        if !(dest.exists() && std::fs::metadata(dest).map(|m| m.len() > 0).unwrap_or(false)) {
            need_download = true;
            break;
        }
    }
    if need_download {
        emit_status("首次使用 NLLB-200：准备模型文件（约600MB，请耐心等待）…");
    }
    for (src, dest) in &files {
        let exists =
            dest.exists() && std::fs::metadata(dest).map(|m| m.len() > 0).unwrap_or(false);
        if !exists {
            download_file(NLLB_REPO, src, dest).await?;
        }
    }
    Ok(dir)
}

fn boxed_pair(s: &str) -> &'static str {
    match s {
        "zh" => "zh",
        "en" => "en",
        "ja" => "ja",
        "ko" => "ko",
        "ru" => "ru",
        "fr" => "fr",
        "de" => "de",
        "es" => "es",
        "pt" => "pt",
        _ => "en",
    }
}

// ============ 模型下载 ============

/// 模型根目录：exe 同目录 models/mt/（可用环境变量 SMART_TRANSLATOR_MODELS_DIR 覆盖，测试用）
fn models_root() -> PathBuf {
    if let Ok(dir) = std::env::var("SMART_TRANSLATOR_MODELS_DIR") {
        return PathBuf::from(dir);
    }
    let exe = std::env::current_exe().unwrap_or_default();
    exe.parent()
        .map(|p| p.join("models").join("mt"))
        .unwrap_or_else(|| PathBuf::from("models/mt"))
}

async fn download_file(repo: &str, file: &str, dest: &PathBuf) -> Result<(), String> {
    if dest.exists() && std::fs::metadata(dest).map(|m| m.len() > 0).unwrap_or(false) {
        return Ok(());
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建模型目录失败: {e}"))?;
    }
    let tmp = dest.with_extension("downloading");

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(600))
        .build()
        .map_err(|e| format!("HTTP客户端创建失败: {e}"))?;

    let mut last_err = String::new();
    for base in HF_BASES {
        let url = format!("{base}/{repo}/resolve/main/{file}");
        let resp = match client.get(&url).send().await {
            Ok(r) if r.status().is_success() => r,
            Ok(r) => {
                last_err = format!("{url} -> HTTP {}", r.status());
                continue;
            }
            Err(e) => {
                last_err = format!("{url} -> {e}");
                continue;
            }
        };

        let total = resp.content_length().unwrap_or(0);
        let mut stream = resp;
        let mut out = match std::fs::File::create(&tmp) {
            Ok(f) => f,
            Err(e) => return Err(format!("创建临时文件失败: {e}")),
        };
        let mut received: u64 = 0;
        let mut next_emit = DOWNLOAD_EMIT_STEP;
        loop {
            match stream.chunk().await {
                Ok(Some(chunk)) => {
                    use std::io::Write;
                    if let Err(e) = out.write_all(&chunk) {
                        return Err(format!("写入模型文件失败: {e}"));
                    }
                    received += chunk.len() as u64;
                    if total > 0 && received >= next_emit {
                        next_emit = received + DOWNLOAD_EMIT_STEP;
                        let pct = (received as f64 / total as f64 * 100.0) as u32;
                        emit_status(&format!(
                            "正在下载模型 {}%（{}MB/{}MB）",
                            pct,
                            received / 1024 / 1024,
                            total / 1024 / 1024
                        ));
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    last_err = format!("{url} -> 传输中断: {e}");
                    break;
                }
            }
        }
        // 完整接收才算成功
        if total == 0 || received >= total {
            if let Err(e) = std::fs::rename(&tmp, dest) {
                return Err(format!("模型文件落盘失败: {e}"));
            }
            return Ok(());
        }
    }
    Err(format!("模型下载失败（多源均不可达）: {last_err}"))
}

/// 确保某语言对模型就绪（已存在则跳过；不存在则逐文件下载）
pub async fn ensure_pair_models(from: &str, to: &str) -> Result<PathBuf, String> {
    let repo = pair_repo(from, to).ok_or_else(|| {
        format!(
            "离线翻译暂不支持 {}→{}（无对应本地模型）",
            lang_name(from),
            lang_name(to)
        )
    })?;
    let dir = models_root().join(repo.replace('/', "_"));
    let files = [
        ("tokenizer.json", dir.join("tokenizer.json")),
        (
            "onnx/encoder_model_quantized.onnx",
            dir.join("encoder_model_quantized.onnx"),
        ),
        (
            "onnx/decoder_model_merged_quantized.onnx",
            dir.join("decoder_model_merged_quantized.onnx"),
        ),
    ];
    for (src, dest) in files {
        let exists = dest.exists() && std::fs::metadata(&dest).map(|m| m.len() > 0).unwrap_or(false);
        if !exists {
            emit_status(&format!(
                "首次使用离线翻译（{}→{}）：准备模型文件…",
                lang_name(from),
                lang_name(to)
            ));
            download_file(repo, src, &dest).await?;
        }
    }
    Ok(dir)
}

// ============ 模型加载与推理 ============

/// 单语言对：分词器 + 编码/解码会话（懒加载，进程级缓存）
/// 解码器 IO 字段对两种家族复用：OPUS-MT(merged) 带 KV cache 相关字段；
/// NLLB(非merged) 仅用 ids/mask/hidden/logits，cache_flag_in/past_io 为空
struct MtPair {
    tokenizer: Tokenizer,
    encoder: Session,
    decoder: Session,
    enc_in_ids: String,
    enc_in_mask: String,
    enc_out: String,
    dec_in_ids: String,
    dec_in_mask: String,
    dec_in_hidden: String,
    dec_out: String,
    /// KV cache（decoder_model_merged）：use_cache_branch 开关输入
    cache_flag_in: String,
    /// (past输入名, present输出名)，按层排序一一对应
    past_io: Vec<(String, String)>,
    pad_id: u32, // Marian decoder 起始 token
    eos_id: u32,
    kind: ModelKind,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ModelKind {
    /// Helsinki OPUS-MT 双语对模型（decoder_start=<pad>）
    OpusMt,
    /// NLLB-200（decoder_start=</s>，强制首 token=目标语言码，源前缀=源语言码）
    Nllb200,
}

static PAIRS: Mutex<Option<HashMap<String, Arc<Mutex<MtPair>>>>> = Mutex::new(None);

fn find_input(names: &[String], contains: &str) -> Result<String, String> {
    names
        .iter()
        .find(|n| n.contains(contains))
        .cloned()
        .ok_or_else(|| format!("模型缺少输入 {contains}（实际输入: {names:?}）"))
}

/// 加载语言对模型（分词器 + 两个 ONNX 会话），IO名按会话元数据 introspect
/// 加载分词器。Xenova 镜像的 tokenizer.json 中 Precompiled normalizer 的
/// charsmap 可能为 null（transformers.js 不需要），Rust tokenizers 无法反序列化——
/// 预处理剥掉该 normalizer（其作用仅是 NFC 规范化，对翻译结果无实质影响）
fn load_tokenizer(path: &PathBuf) -> Result<Tokenizer, String> {
    let raw = std::fs::read_to_string(path).map_err(|e| format!("读取tokenizer失败: {e}"))?;
    let mut v: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| format!("tokenizer.json解析失败: {e}"))?;
    if v["normalizer"]["type"] == "Precompiled"
        && v["normalizer"]["precompiled_charsmap"].is_null()
    {
        v["normalizer"] = serde_json::Value::Null;
    }
    Tokenizer::from_str(&v.to_string()).map_err(|e| format!("分词器加载失败: {e}"))
}

fn load_pair(dir: &PathBuf, kind: ModelKind) -> Result<Arc<Mutex<MtPair>>, String> {
    let tokenizer = load_tokenizer(&dir.join("tokenizer.json"))?;
    let pad_id = tokenizer
        .token_to_id("<pad>")
        .ok_or("分词器缺少 <pad>（无法确定解码起始符）")?;
    let eos_id = tokenizer
        .token_to_id("</s>")
        .ok_or("分词器缺少 </s>（无法确定终止符）")?;

    let build = |path: &PathBuf| -> Result<Session, String> {
        Session::builder()
            .map_err(|e| format!("ORT会话构建失败: {e}"))?
            .with_optimization_level(GraphOptimizationLevel::Level3)
            .map_err(|e| format!("ORT优化配置失败: {e}"))?
            .with_intra_threads(4)
            .map_err(|e| format!("ORT线程配置失败: {e}"))?
            .commit_from_file(path)
            .map_err(|e| format!("ORT模型加载失败（{}）: {e}", path.display()))
    };
    // 精度变体只作用于 NLLB（仓库里有 q4 导出；OPUS-MT 只有 int8）
    let q4 = kind == ModelKind::Nllb200
        && crate::system::load_settings().nllb_variant == "q4";
    // 按"优先级候选列表"取第一个存在的文件：q4 → merged int8 → 非 merged(int8)，
    // 任何一级缺失都能自动降级，不会因为换了精度设置就直接报错。
    let pick = |cands: &[&str]| -> std::path::PathBuf {
        cands
            .iter()
            .map(|n| dir.join(n))
            .find(|p| p.exists())
            .unwrap_or_else(|| dir.join(cands[0]))
    };
    let encoder_file = if q4 {
        pick(&["encoder_model_q4.onnx", "encoder_model_quantized.onnx"])
    } else {
        pick(&["encoder_model_quantized.onnx"])
    };
    let encoder = build(&encoder_file)?;
    // 两种模型都优先用 merged 解码器（KV cache）：每步只喂最新 token，
    // 取代原先 NLLB 的"逐步全量重解码"（O(n²)，实测 6 句 44.8s → 23.7s）。
    let decoder_path = match kind {
        ModelKind::OpusMt => pick(&["decoder_model_merged_quantized.onnx"]),
        ModelKind::Nllb200 => {
            if q4 {
                pick(&[
                    "decoder_model_merged_q4.onnx",
                    "decoder_model_merged_quantized.onnx",
                    "decoder_model_quantized.onnx",
                ])
            } else {
                pick(&[
                    "decoder_model_merged_quantized.onnx",
                    "decoder_model_quantized.onnx",
                ])
            }
        }
    };
    let decoder = build(&decoder_path)?;

    let enc_inputs: Vec<String> = encoder.inputs().iter().map(|i| i.name().to_string()).collect();
    let enc_outputs: Vec<String> = encoder.outputs().iter().map(|o| o.name().to_string()).collect();
    let dec_inputs: Vec<String> = decoder.inputs().iter().map(|i| i.name().to_string()).collect();
    let dec_outputs: Vec<String> = decoder.outputs().iter().map(|o| o.name().to_string()).collect();

    // KV cache 必需输入：use_cache_branch 开关 + past_key_values.N.*（与 present.N.* 成对）。
    // 仅 OPUS-MT(merged) 需要；NLLB(非merged) 无 past 输入，直接全量前向
    // KV cache 能力完全由模型 I/O 决定（不按模型家族硬编码）：
    // 有 use_cache_branch 输入 = merged 解码器（present.* 与 past_key_values.* 成对）；
    // 没有 = 非 merged，退回逐步全量前向。OPUS-MT 与 NLLB 共用同一套推导。
    let (cache_flag_in, past_io) = match find_input(&dec_inputs, "use_cache_branch") {
        Ok(cache_flag_in) => {
            let mut past_in: Vec<String> = dec_inputs
                .iter()
                .filter(|n| n.starts_with("past_key_values"))
                .cloned()
                .collect();
            past_in.sort();
            let mut past_io: Vec<(String, String)> = Vec::with_capacity(past_in.len());
            for n in past_in {
                let suffix = &n["past_key_values.".len()..];
                let out = format!("present.{suffix}");
                if !dec_outputs.contains(&out) {
                    return Err(format!("解码器缺少 past 对应输出 {out}（模型格式异常）"));
                }
                past_io.push((n, out));
            }
            if past_io.is_empty() {
                return Err(
                    "解码器声明了 use_cache_branch 但没有 past_key_values 输入（模型异常）"
                        .to_string(),
                );
            }
            (cache_flag_in, past_io)
        }
        Err(_) => (String::new(), Vec::new()),
    };
    // logits 输出 = 非 present 输出的第一个
    let dec_out_name = dec_outputs
        .iter()
        .find(|o| !o.starts_with("present"))
        .cloned()
        .ok_or("解码器没有 logits 输出（模型文件异常）")?;

    Ok(Arc::new(Mutex::new(MtPair {
        tokenizer,
        encoder,
        decoder,
        enc_in_ids: find_input(&enc_inputs, "input_ids")?,
        enc_in_mask: find_input(&enc_inputs, "mask")?,
        enc_out: enc_outputs
            .first()
            .cloned()
            .ok_or("编码器没有输出（模型文件异常）")?,
        // Xenova 导出的解码器自回归输入名为 input_ids（非 decoder_input_ids）
        dec_in_ids: find_input(&dec_inputs, "input_ids")?,
        // 非 merged 解码器可能同时有 attention_mask 与 encoder_attention_mask，
        // cross-attention 必须喂后者：优先匹配带 encoder 的 mask
        dec_in_mask: if kind == ModelKind::Nllb200 {
            dec_inputs
                .iter()
                .find(|n| n.contains("encoder") && n.contains("mask"))
                .or_else(|| dec_inputs.iter().find(|n| n.contains("mask")))
                .cloned()
                .ok_or("解码器缺少 attention mask 输入（模型文件异常）")?
        } else {
            find_input(&dec_inputs, "mask")?
        },
        dec_in_hidden: find_input(&dec_inputs, "hidden_states")?,
        dec_out: dec_out_name,
        cache_flag_in,
        past_io,
        pad_id,
        eos_id,
        kind,
    })))
}

/// 取（必要时加载）语言对模型。锁内完成加载以避免并发重复加载。
fn get_pair_cached(key: &str, dir: &PathBuf, kind: ModelKind) -> Result<Arc<Mutex<MtPair>>, String> {
    let mut guard = PAIRS
        .lock()
        .map_err(|_| "离线模型缓存锁不可用".to_string())?;
    let map = guard.get_or_insert_with(HashMap::new);
    if let Some(p) = map.get(key) {
        return Ok(p.clone());
    }
    let pair = load_pair(dir, kind)?;
    map.insert(key.to_string(), pair.clone());
    Ok(pair)
}

/// 编码器前向：返回 last_hidden_state 扁平 f32（[1, L, D]）
fn run_encoder(
    pair: &mut MtPair,
    ids: &[i64],
    attn: &[i64],
) -> Result<(Vec<f32>, usize, usize), String> {
    let l = ids.len();
    let enc_ids = ort::value::Tensor::from_array((vec![1usize, l], ids.to_vec()))
        .map_err(|e| e.to_string())?;
    let enc_attn = ort::value::Tensor::from_array((vec![1usize, l], attn.to_vec()))
        .map_err(|e| e.to_string())?;
    let outputs = pair
        .encoder
        .run(ort::inputs![
            pair.enc_in_ids.as_str() => enc_ids,
            pair.enc_in_mask.as_str() => enc_attn,
        ])
        .map_err(|e| format!("编码器推理失败: {e}"))?;
    let (shape, data) = outputs[pair.enc_out.as_str()]
        .try_extract_tensor::<f32>()
        .map_err(|e| format!("编码器输出提取失败: {e}"))?;
    let total: usize = shape.iter().map(|&d| d as usize).product();
    let d = *shape.last().unwrap_or(&512) as usize;
    Ok((data[..total].to_vec(), l, d))
}

/// 自注意力 KV cache（跨步携带，免全量重解码）：
/// shapes/data 按 past_io 顺序一一对应，data 为扁平行主序
struct PastTensors {
    shapes: Vec<Vec<usize>>,
    data: Vec<Vec<f32>>,
}

impl PastTensors {
    /// 按 beam 重组：新第 r 束继承父束 parents[r] 的缓存（束被选择/淘汰时调用）
    fn reordered(&self, parents: &[usize]) -> PastTensors {
        let mut shapes = Vec::with_capacity(self.shapes.len());
        let mut data = Vec::with_capacity(self.data.len());
        for (shape, tensor) in self.shapes.iter().zip(&self.data) {
            let b = shape[0].max(1);
            let row: usize = shape.iter().product::<usize>() / b;
            let mut nd = Vec::with_capacity(parents.len() * row);
            for &p in parents {
                nd.extend_from_slice(&tensor[p * row..(p + 1) * row]);
            }
            let mut nshape = shape.clone();
            nshape[0] = parents.len();
            shapes.push(nshape);
            data.push(nd);
        }
        PastTensors { shapes, data }
    }
}

/// 从会话元数据读 past 输入的静态形状构造零长度缓存（首步喂给 merged 模型的空 past）。
/// 动态维（-1）：第0维=批大小，其余（自注意力序列长度）=0；读不到元数据时退回 Marian 标准 8头×64维
fn zero_past(pair: &MtPair, b: usize) -> PastTensors {
    let mut shapes = Vec::with_capacity(pair.past_io.len());
    let mut data = Vec::with_capacity(pair.past_io.len());
    for (in_name, _) in &pair.past_io {
        let meta: Vec<i64> = pair
            .decoder
            .inputs()
            .iter()
            .find(|o| o.name() == in_name)
            .and_then(|o| match o.dtype() {
                ort::value::ValueType::Tensor { shape, .. } => {
                    Some(shape.iter().map(|&d| d).collect::<Vec<i64>>())
                }
                _ => None,
            })
            .unwrap_or_else(|| vec![-1, 8, -1, 64]);
        // optimum/Xenova merged 导出的 self-attn past 固定布局 [batch, heads, seq, head_dim]
        // （实测元数据 [-1, 8, 1, 64]，seq 动态维声明为字面1）：首维=当前批大小，seq 置0，其余保留
        let shape: Vec<usize> = meta
            .iter()
            .enumerate()
            .map(|(i, &d)| {
                if i == 0 {
                    b
                } else if i == 2 {
                    0
                } else {
                    d.max(1) as usize
                }
            })
            .collect();
        let total: usize = shape.iter().product();
        shapes.push(shape);
        data.push(vec![0.0; total]);
    }
    PastTensors { shapes, data }
}

/// 解码器前向（缓存模式）：只喂各束最新 token + 上一步 past，返回各束 logits [V] 与新 past
fn run_decoder_cached(
    pair: &mut MtPair,
    dec_last: &[i64],
    dec_past: PastTensors,
    enc_past: &PastTensors,
    enc_hidden: &[f32],
    enc_len: usize,
    enc_dim: usize,
    attn: &[i64],
) -> Result<(Vec<Vec<f32>>, PastTensors, PastTensors), String> {
    let b = dec_last.len();
    let dec_in = ort::value::Tensor::from_array((vec![b, 1usize], dec_last.to_vec()))
        .map_err(|e| e.to_string())?;
    let mut hidden = Vec::with_capacity(b * enc_len * enc_dim);
    let mut attn_b = Vec::with_capacity(b * enc_len);
    for _ in 0..b {
        hidden.extend_from_slice(enc_hidden);
        attn_b.extend_from_slice(attn);
    }
    let dec_hidden = ort::value::Tensor::from_array((vec![b, enc_len, enc_dim], hidden))
        .map_err(|e| e.to_string())?;
    let dec_attn = ort::value::Tensor::from_array((vec![b, enc_len], attn_b))
        .map_err(|e| e.to_string())?;
    let flag = ort::value::Tensor::from_array((vec![1usize], vec![true])).map_err(|e| e.to_string())?;

    let mut inputs: Vec<(&str, ort::session::SessionInputValue)> = Vec::new();
    inputs.push((pair.dec_in_ids.as_str(), dec_in.into()));
    inputs.push((pair.dec_in_mask.as_str(), dec_attn.into()));
    inputs.push((pair.dec_in_hidden.as_str(), dec_hidden.into()));
    inputs.push((pair.cache_flag_in.as_str(), flag.into()));
    // past_io 顺序含 decoder/encoder 混排；按名字路由到对应组取数
    let mut dec_i = 0usize;
    let mut enc_i = 0usize;
    for (in_name, _) in pair.past_io.iter() {
        let is_enc = in_name.contains(".encoder.");
        let src_past = if is_enc { &enc_past } else { &dec_past };
        let i = if is_enc { enc_i } else { dec_i };
        let t = ort::value::Tensor::from_array((src_past.shapes[i].clone(), src_past.data[i].clone()))
            .map_err(|e| e.to_string())?;
        inputs.push((in_name.as_str(), t.into()));
        if is_enc { enc_i += 1; } else { dec_i += 1; }
    }
    // outputs 借用 session：先把只读元数据取出，避免与 &mut pair 冲突
    let dec_out = pair.dec_out.clone();
    let past_io = pair.past_io.clone();
    let outputs = pair
        .decoder
        .run(inputs)
        .map_err(|e| format!("解码器推理失败: {e}"))?;
    read_logits_and_past(&dec_out, &past_io, &outputs, b)
}

/// 解码器前向（首步）：use_cache_branch=false 走全量分支（仅1个起始token），拿到首份past
fn run_decoder_first(
    pair: &mut MtPair,
    dec_ids: &[Vec<i64>],
    enc_hidden: &[f32],
    enc_len: usize,
    enc_dim: usize,
    attn: &[i64],
) -> Result<(Vec<Vec<f32>>, PastTensors, PastTensors), String> {
    let b = dec_ids.len();
    let flat: Vec<i64> = dec_ids.concat();
    let mut hidden = Vec::with_capacity(b * enc_len * enc_dim);
    let mut attn_b = Vec::with_capacity(b * enc_len);
    for _ in 0..b {
        hidden.extend_from_slice(enc_hidden);
        attn_b.extend_from_slice(attn);
    }
    let dec_in =
        ort::value::Tensor::from_array((vec![b, dec_ids[0].len()], flat)).map_err(|e| e.to_string())?;
    let dec_hidden = ort::value::Tensor::from_array((vec![b, enc_len, enc_dim], hidden))
        .map_err(|e| e.to_string())?;
    let dec_attn = ort::value::Tensor::from_array((vec![b, enc_len], attn_b))
        .map_err(|e| e.to_string())?;
    let flag = ort::value::Tensor::from_array((vec![1usize], vec![false])).map_err(|e| e.to_string())?;

    let mut inputs: Vec<(&str, ort::session::SessionInputValue)> = Vec::new();
    inputs.push((pair.dec_in_ids.as_str(), dec_in.into()));
    inputs.push((pair.dec_in_mask.as_str(), dec_attn.into()));
    inputs.push((pair.dec_in_hidden.as_str(), dec_hidden.into()));
    inputs.push((pair.cache_flag_in.as_str(), flag.into()));
    // outputs 借用 session：先把只读元数据取出，避免与 &mut pair 冲突
    let dec_out = pair.dec_out.clone();
    let past_io = pair.past_io.clone();
    let zero = zero_past(pair, b);
    for (i, (in_name, _)) in past_io.iter().enumerate() {
        let t = ort::value::Tensor::from_array((zero.shapes[i].clone(), zero.data[i].clone()))
            .map_err(|e| e.to_string())?;
        inputs.push((in_name.as_str(), t.into()));
    }
    let outputs = pair
        .decoder
        .run(inputs)
        .map_err(|e| format!("解码器推理失败: {e}"))?;
    read_logits_and_past(&dec_out, &past_io, &outputs, b)
}

/// 从输出提取各束最后一步 logits 与 present KV cache
fn read_logits_and_past(
    dec_out: &str,
    past_io: &[(String, String)],
    outputs: &ort::session::SessionOutputs,
    b: usize,
) -> Result<(Vec<Vec<f32>>, PastTensors, PastTensors), String> {
    let (shape, data) = outputs[dec_out]
        .try_extract_tensor::<f32>()
        .map_err(|e| format!("解码器输出提取失败: {e}"))?;
    let v = *shape.last().ok_or("logits维度异常")? as usize;
    // [B, t, V]：各束最后一步
    let steps = shape.iter().map(|&d| d as usize).product::<usize>() / v / b.max(1);
    let mut logits = Vec::with_capacity(b);
    for bi in 0..b {
        let start = (bi * steps + (steps - 1)) * v;
        logits.push(data[start..start + v].to_vec());
    }
    // 拆两组：decoder.*（自注意力，每步增长）与 encoder.*（cross-attention KV，
    // 仅首步输出有效；true分支的encoder present是空张量，需沿用首步值恒定回喂）
    let mut dec = (Vec::new(), Vec::new());
    let mut enc = (Vec::new(), Vec::new());
    for (_, out_name) in past_io {
        let (pshape, pdata) = outputs[out_name.as_str()]
            .try_extract_tensor::<f32>()
            .map_err(|e| format!("past输出提取失败({out_name}): {e}"))?;
        let shape: Vec<usize> = pshape.iter().map(|&d| d as usize).collect();
        let data = pdata.to_vec();
        let target = if out_name.contains(".encoder.") { &mut enc } else { &mut dec };
        target.0.push(shape);
        target.1.push(data);
    }
    Ok((
        logits,
        PastTensors { shapes: dec.0, data: dec.1 },
        PastTensors { shapes: enc.0, data: enc.1 },
    ))
}

/// 解码器前向（非 merged，无 KV cache）：每步喂各束完整已生成序列，
/// 返回各束最后一步 logits [V]。beam 内各束每步等长（各+1 token），无需 padding
fn run_decoder_full(
    pair: &mut MtPair,
    dec_ids: &[Vec<i64>],
    enc_hidden: &[f32],
    enc_len: usize,
    enc_dim: usize,
    attn: &[i64],
) -> Result<Vec<Vec<f32>>, String> {
    let b = dec_ids.len();
    let t = dec_ids[0].len();
    let flat: Vec<i64> = dec_ids.concat();
    let mut hidden = Vec::with_capacity(b * enc_len * enc_dim);
    let mut attn_b = Vec::with_capacity(b * enc_len);
    for _ in 0..b {
        hidden.extend_from_slice(enc_hidden);
        attn_b.extend_from_slice(attn);
    }
    let dec_in =
        ort::value::Tensor::from_array((vec![b, t], flat)).map_err(|e| e.to_string())?;
    let dec_hidden = ort::value::Tensor::from_array((vec![b, enc_len, enc_dim], hidden))
        .map_err(|e| e.to_string())?;
    let dec_attn = ort::value::Tensor::from_array((vec![b, enc_len], attn_b))
        .map_err(|e| e.to_string())?;

    let dec_out = pair.dec_out.clone();
    let outputs = pair
        .decoder
        .run(ort::inputs![
            pair.dec_in_ids.as_str() => dec_in,
            pair.dec_in_mask.as_str() => dec_attn,
            pair.dec_in_hidden.as_str() => dec_hidden,
        ])
        .map_err(|e| format!("解码器推理失败: {e}"))?;
    let (shape, data) = outputs[dec_out.as_str()]
        .try_extract_tensor::<f32>()
        .map_err(|e| format!("解码器输出提取失败: {e}"))?;
    let v = *shape.last().ok_or("logits维度异常")? as usize;
    // [B, t, V]：各束最后一步
    let steps = shape.iter().map(|&d| d as usize).product::<usize>() / v / b.max(1);
    let mut logits = Vec::with_capacity(b);
    for bi in 0..b {
        let start = (bi * steps + (steps - 1)) * v;
        logits.push(data[start..start + v].to_vec());
    }
    Ok(logits)
}

/// 繁→简转换：OPUS-MT en→zh 语料偏繁体，目标语言为中文时统一转简体。
/// 用 Windows 系统自带 LCMapString（全字表、零维护）；非 Windows 平台原样返回
#[cfg(target_os = "windows")]
fn to_simplified(text: &str) -> String {
    use windows::Win32::Globalization::{LCMapStringW, LCMAP_SIMPLIFIED_CHINESE};
    if text.is_empty() {
        return text.to_string();
    }
    let src_wide: Vec<u16> = text.encode_utf16().collect();
    const ZH_CN: u32 = 0x0804; // zh-CN
    unsafe {
        // 第一次调用取目标长度
        let len = LCMapStringW(ZH_CN, LCMAP_SIMPLIFIED_CHINESE, &src_wide, None, 0);
        if len <= 0 {
            return text.to_string();
        }
        let mut dest = vec![0u16; len as usize];
        let written = LCMapStringW(
            ZH_CN,
            LCMAP_SIMPLIFIED_CHINESE,
            &src_wide,
            Some(windows::core::PWSTR(dest.as_mut_ptr())),
            len,
        );
        if written <= 0 {
            return text.to_string();
        }
        dest.truncate(written as usize);
        String::from_utf16_lossy(&dest)
    }
}

#[cfg(not(target_os = "windows"))]
fn to_simplified(text: &str) -> String {
    text.to_string()
}

/// 重复抑制（transformers 标准手段）：
/// 1) no_repeat_ngram_size：历史中出现过同前缀 n-gram 时禁选其尾token（掐断死循环）
/// 2) repetition_penalty：全部已生成token的logit衰减（CTRL论文式，压轻度复读）
fn suppress_repetition(logits: &mut [f32], generated: &[i64]) {
    if let Some(&last) = generated.last() {
        if last >= 0 {
            let u = last as usize;
            if u < logits.len() {
                logits[u] -= ADJACENT_REPEAT_PENALTY;
            }
        }
    }
    let n = NO_REPEAT_NGRAM;
    if generated.len() >= n {
        let m = n - 1;
        let prefix = &generated[generated.len() - m..];
        for i in 0..=(generated.len() - n) {
            if &generated[i..i + m] == prefix {
                let ban = generated[i + m] as usize;
                if ban < logits.len() {
                    logits[ban] = f32::NEG_INFINITY;
                }
            }
        }
    }
    for &t in generated {
        let u = if t >= 0 { t as usize } else { continue };
        if u < logits.len() {
            if logits[u] > 0.0 {
                logits[u] -= REPETITION_PENALTY;
            } else {
                logits[u] *= REPETITION_PENALTY;
            }
        }
    }
}

/// beam search 解码（束宽 NUM_BEAMS，批量化前向）：
/// 得分=对数概率之和/长度（平均对数概率），EOS 即入完成池，活跃束凑不满/达步数上限时结束
fn beam_decode(
    pair: &mut MtPair,
    text: &str,
    start_tokens: &[i64],
    src_prefix: Option<u32>,
    max_new_tokens: usize,
) -> Result<String, String> {
    if text.trim().is_empty() {
        return Ok(String::new());
    }
    let enc = pair
        .tokenizer
        .encode(text, false)
        .map_err(|e| format!("分词失败: {e}"))?;
    let mut ids: Vec<i64> = enc.get_ids().iter().map(|&i| i as i64).collect();
    // NLLB：encode(add_special_tokens=false) 不应用模板，需显式构造
    // [源语言码, 正文..., </s>]（此前误假设模板自动插入语言码，导致源首词被
    // 替换成语言码且序列缺终止符，编码器输入残缺而输出退化）
    if let Some(prefix) = src_prefix {
        ids.truncate(MAX_SRC_TOKENS.saturating_sub(2));
        let mut with_lang = Vec::with_capacity(ids.len() + 2);
        with_lang.push(prefix as i64);
        with_lang.extend(ids);
        with_lang.push(pair.eos_id as i64);
        ids = with_lang;
    } else {
        ids.truncate(MAX_SRC_TOKENS);
    }
    let attn: Vec<i64> = vec![1; ids.len()];

    // 输出长度上限按源长度自适应：正常翻译不会超过源 token 的约 3 倍。
    // 小模型遇到难以翻译的输入时可能不吐 EOS，一路生成到步数上限
    // （实测 "Mini Map and Mini Map test" → 149 字 / 6.9 秒的胡言乱语），
    // 按源长度截断既压住失控输出，也顺带把这类输入的耗时降下来。
    let src_len = ids.len().max(1);
    let max_new = max_new_tokens.min((src_len * 3 + 16).max(24));

    let (hidden, enc_len, enc_dim) = run_encoder(pair, &ids, &attn)?;

    struct Hypo {
        tokens: Vec<i64>, // 含起始 <pad>
        logprob: f32,
    }
    let mut beams = vec![Hypo { tokens: start_tokens.to_vec(), logprob: 0.0 }];
    let mut completed: Vec<Hypo> = Vec::new();
    // 自注意力缓存（每步更新）+ cross-attention缓存（首步取值后恒定，仅随束复制）
    let mut dec_past: Option<PastTensors> = None;
    let mut enc_past: Option<PastTensors> = None;

    for _step in 0..max_new {
        if beams.is_empty() {
            break;
        }
        // NLLB：非 merged 解码器逐步全量前向（无缓存，绕开其 merged 导出的 KV cache 问题）；
        // OPUS-MT：首步走全量分支（仅起始token）取回有效 cross-attention KV，
        // 之后只喂各束最新token + 上步缓存（encoder 输出为空，忽略）
        // 有 KV cache（merged 解码器）走增量路径；否则逐步全量重解码兜底
        let logits_batch = if pair.past_io.is_empty() {
            let dec_ids: Vec<Vec<i64>> = beams.iter().map(|b| b.tokens.clone()).collect();
            run_decoder_full(pair, &dec_ids, &hidden, enc_len, enc_dim, &attn)?
        } else {
            let is_first = dec_past.is_none();
            let logits = if is_first {
                let dec_ids: Vec<Vec<i64>> = beams.iter().map(|b| b.tokens.clone()).collect();
                let (l, nd, ne) =
                    run_decoder_first(pair, &dec_ids, &hidden, enc_len, enc_dim, &attn)?;
                enc_past = Some(ne);
                dec_past = Some(nd);
                l
            } else {
                let dp = dec_past
                    .take()
                    .ok_or_else(|| "解码缓存状态异常".to_string())?;
                let ep = enc_past
                    .as_ref()
                    .ok_or_else(|| "解码缓存状态异常".to_string())?;
                let last: Vec<i64> = beams.iter().map(|b| *b.tokens.last().unwrap()).collect();
                let (l, nd, _ne_empty) =
                    run_decoder_cached(pair, &last, dp, ep, &hidden, enc_len, enc_dim, &attn)?;
                dec_past = Some(nd);
                l
            };
            logits
        };

        // 每束 log_softmax 后取局部 top-K，再合并全局排序
        let k = (NUM_BEAMS * 2).min(logits_batch[0].len());
        struct Cand {
            parent: usize,
            token: u32,
            score: f32,
        }
        let mut cands: Vec<Cand> = Vec::new();
        for (bi, (beam, logits)) in beams.iter().zip(&logits_batch).enumerate() {
            let mut logits = logits.clone();
            suppress_repetition(&mut logits, &beam.tokens);
            let maxl = logits.iter().cloned().fold(f32::NEG_INFINITY, f32::max);
            let sum: f32 = logits.iter().map(|&l| (l - maxl).exp()).sum();
            let log_norm = maxl + sum.ln();
            let mut idx: Vec<u32> = (0..logits.len() as u32).collect();
            idx.sort_unstable_by(|&a, &b| {
                logits[b as usize]
                    .partial_cmp(&logits[a as usize])
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            for t in idx.into_iter().take(k) {
                cands.push(Cand {
                    parent: bi,
                    token: t,
                    score: beam.logprob + (logits[t as usize] - log_norm),
                });
            }
        }
        cands.sort_unstable_by(|a, b| {
            b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal)
        });

        let mut next_beams: Vec<Hypo> = Vec::new();
        let mut parents: Vec<usize> = Vec::new();
        for c in cands {
            if next_beams.len() >= NUM_BEAMS {
                break;
            }
            let mut tokens = beams[c.parent].tokens.clone();
            tokens.push(c.token as i64);
            if c.token == pair.eos_id {
                completed.push(Hypo { tokens, logprob: c.score });
            } else {
                parents.push(c.parent);
                next_beams.push(Hypo { tokens, logprob: c.score });
            }
        }
        // 缓存按"谁被保留"重排；encoder 组仅按父束复制（内容恒定），供下一步使用。
        // NLLB 全量前向无缓存，跳过
        if !pair.past_io.is_empty() {
            dec_past = Some(dec_past.take().ok_or("解码缓存状态异常")?.reordered(&parents));
            enc_past = Some(enc_past.take().ok_or("解码缓存状态异常")?.reordered(&parents));
        }
        beams = next_beams;
        if completed.len() >= NUM_BEAMS {
            break;
        }
    }
    // 优先采用 EOS 正常结束的假设：未结束的束都是被长度上限截断的
    // （小模型失控时它们的平均对数概率反而可能更高，会把整段胡言乱语选出来）。
    // 只有当没有任何束吐出 EOS 时才退回完整候选池，保持原行为不退化。
    let mut pool: Vec<Hypo> = if !completed.is_empty() {
        std::mem::take(&mut completed)
    } else {
        beams
    };
    if pool.is_empty() {
        return Err("解码失败：无候选".to_string());
    }
    // GNMT 长度惩罚（(5+len)/6）：兼顾防短句偏好与防长输出偏好
    let score = |h: &Hypo| {
        let len = (h.tokens.len() - 1).max(1) as f32;
        h.logprob / ((5.0 + len) / 6.0)
    };
    pool.sort_unstable_by(|a, b| {
        score(b).partial_cmp(&score(a)).unwrap_or(std::cmp::Ordering::Equal)
    });
    let best = &pool[0];
    let out_ids: Vec<u32> = best.tokens[1..].iter().map(|&t| t as u32).collect();
    pair.tokenizer
        .decode(&out_ids, true)
        .map_err(|e| format!("反分词失败: {e}"))
}

fn count_tokens(pair: &MtPair, text: &str) -> usize {
    pair.tokenizer
        .encode(text, false)
        .map(|e| e.get_ids().len())
        .unwrap_or(usize::MAX)
}

/// 取 s 的前 take_chars 个字符，返回字节索引（保证 char boundary）
fn char_slice_idx(s: &str, take_chars: usize) -> usize {
    s.char_indices()
        .nth(take_chars)
        .map(|(i, _)| i)
        .unwrap_or(s.len())
}

/// 长文本按句切分打包：整段 ≤ MAX_SRC_TOKENS 时原样返回单块；
/// 超出则按句子边界切句（标点保留在句尾），按 token 数打包为 ≤ CHUNK_TOKENS 的块；
/// 无标点超长单句按字符窗口硬切兜底（每片 ≤ MAX_SRC_TOKENS）
fn split_text_chunks(pair: &MtPair, text: &str) -> Vec<String> {
    if count_tokens(pair, text) <= MAX_SRC_TOKENS {
        return vec![text.to_string()];
    }
    // 切句：遇终止标点/换行即断
    let mut sentences: Vec<String> = Vec::new();
    let mut cur = String::new();
    for ch in text.chars() {
        cur.push(ch);
        if matches!(ch, '\n' | '。' | '！' | '？' | '!' | '?' | '；' | ';' | '…') {
            sentences.push(std::mem::take(&mut cur));
        }
    }
    if !cur.trim().is_empty() {
        sentences.push(cur);
    }

    let mut chunks: Vec<String> = Vec::new();
    let mut buf = String::new();
    let mut buf_n = 0usize;
    for s in sentences {
        let sn = count_tokens(pair, &s);
        if sn > CHUNK_TOKENS {
            // 单句超限：先落盘当前块，再按字符窗口硬切成 ≤MAX_SRC_TOKENS 的片
            if !buf.is_empty() {
                chunks.push(std::mem::take(&mut buf));
                buf_n = 0;
            }
            let mut rest = s.as_str();
            while count_tokens(pair, rest) > MAX_SRC_TOKENS {
                let total_chars = rest.chars().count();
                let mut take = total_chars.min(HARD_SLICE_CHARS);
                // 中文约每字1 token，窗口可能仍超限：逐级减半直到合法（take≥1 保证推进）
                while take > 1 && count_tokens(pair, &rest[..char_slice_idx(rest, take)]) > MAX_SRC_TOKENS
                {
                    take /= 2;
                }
                let cut = char_slice_idx(rest, take);
                chunks.push(rest[..cut].to_string());
                rest = &rest[cut..];
            }
            if !rest.is_empty() {
                buf = rest.to_string();
                buf_n = count_tokens(pair, rest);
            }
        } else if buf_n + sn > CHUNK_TOKENS && !buf.is_empty() {
            chunks.push(std::mem::take(&mut buf));
            buf = s;
            buf_n = sn;
        } else {
            buf.push_str(&s);
            buf_n += sn;
        }
    }
    if !buf.trim().is_empty() {
        chunks.push(buf);
    }
    if chunks.is_empty() {
        chunks.push(text.to_string());
    }
    chunks
}

/// 按语言跳依次翻译（模型必须已就绪；纯CPU推理在阻塞线程执行）
fn translate_blocking(
    model: &str,
    hops: &[(&'static str, &'static str)],
    text: &str,
) -> Result<String, String> {
    let is_nllb = model == "nllb-200";
    let mut cur = text.to_string();
    for (f, t) in hops {
        let (dir, key, kind) = if is_nllb {
            (
                models_root().join(NLLB_REPO.replace('/', "_")),
                NLLB_REPO.to_string(),
                ModelKind::Nllb200,
            )
        } else {
            let repo = pair_repo(f, t).ok_or("无对应本地模型")?;
            (
                models_root().join(repo.replace('/', "_")),
                repo.to_string(),
                ModelKind::OpusMt,
            )
        };
        let pair = get_pair_cached(&key, &dir, kind)?;
        let mut p = pair.lock().map_err(|_| "模型会话锁不可用".to_string())?;

        // 解码起始与源前缀按模型家族区分：
        // OPUS-MT：decoder_start=<pad>；NLLB：decoder_start=</s>，首个强制 token=目标语言码，
        // 源序列首 token=源语言码
        let (start_tokens, src_prefix, max_new) = match p.kind {
            ModelKind::Nllb200 => {
                let tgt = p
                    .tokenizer
                    .token_to_id(nllb_lang(t))
                    .ok_or_else(|| format!("分词器缺少语言码 {}", nllb_lang(t)))?;
                (
                    vec![p.eos_id as i64, tgt as i64],
                    p.tokenizer.token_to_id(nllb_lang(f)).map(|x| x as u32),
                    NLLB_MAX_NEW_TOKENS,
                )
            }
            ModelKind::OpusMt => (vec![p.pad_id as i64], None, MAX_NEW_TOKENS),
        };

        // 长文本按句分块，逐块翻译后拼接（目标为英语时块间补空格）
        let chunks = split_text_chunks(&p, &cur);
        let joiner = if *t == "en" { " " } else { "" };
        let mut outs: Vec<String> = Vec::with_capacity(chunks.len());
        for ch in &chunks {
            outs.push(beam_decode(&mut p, ch, &start_tokens, src_prefix, max_new)?);
        }
        cur = outs.join(joiner);
    }
    // OPUS-MT en→zh 语料偏繁体：目标为中文时统一转简体（Windows 系统级转换）
    if hops.last().map(|(_, t)| *t) == Some("zh") {
        cur = to_simplified(&cur);
    }
    Ok(cur)
}

// ============ 模型管理 ============

/// 已安装模型信息（设置页模型管理列表）
#[derive(Debug, Clone, serde::Serialize)]
pub struct OfflineModelInfo {
    /// HuggingFace 仓库名（删除接口参数），如 "Xenova/opus-mt-ja-en"
    pub repo: String,
    /// 展示名：语言方向或 NLLB
    pub label: String,
    /// "opus-mt" | "nllb-200"
    pub model: String,
    /// 目录占用字节数
    pub size_bytes: u64,
    /// 三件套（tokenizer+encoder+decoder）是否齐全（下载中断会有残缺目录）
    pub complete: bool,
}

fn decoder_file_name(kind: ModelKind) -> &'static str {
    match kind {
        ModelKind::OpusMt => "decoder_model_merged_quantized.onnx",
        ModelKind::Nllb200 => "decoder_model_quantized.onnx",
    }
}

fn dir_size(path: &std::path::Path) -> u64 {
    let mut total = 0u64;
    if let Ok(entries) = std::fs::read_dir(path) {
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                total += dir_size(&p);
            } else if let Ok(m) = std::fs::metadata(&p) {
                total += m.len();
            }
        }
    }
    total
}

/// 扫描模型根目录，列出已安装的模型（NLLB + OPUS-MT 语言对）
pub fn list_installed_models() -> Vec<OfflineModelInfo> {
    let mut out = Vec::new();
    let entries = match std::fs::read_dir(models_root()) {
        Ok(e) => e,
        Err(_) => return out,
    };
    for e in entries.flatten() {
        let path = e.path();
        if !path.is_dir() {
            continue;
        }
        let dir_name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let (repo, model) = if dir_name == NLLB_REPO.replace('/', "_") {
            (NLLB_REPO.to_string(), "nllb-200")
        } else if let Some(pair) = dir_name.strip_prefix("Xenova_opus-mt-") {
            (format!("Xenova/opus-mt-{pair}"), "opus-mt")
        } else {
            continue; // 非模型目录（下载临时残留等）
        };
        let kind = if model == "nllb-200" {
            ModelKind::Nllb200
        } else {
            ModelKind::OpusMt
        };
        let files = [
            path.join("tokenizer.json"),
            path.join("encoder_model_quantized.onnx"),
            path.join(decoder_file_name(kind)),
        ];
        let complete = files.iter().all(|f| {
            f.exists() && std::fs::metadata(f).map(|m| m.len() > 0).unwrap_or(false)
        });
        let label = if model == "nllb-200" {
            "NLLB-200（200种语言单模型）".to_string()
        } else {
            let pair = repo.rsplit('-').take(2).collect::<Vec<_>>();
            let (t, f) = (pair[0], pair[1]); // rsplit 逆序：[en, ja] → ja→en
            format!("{} → {}", lang_name(f), lang_name(t))
        };
        out.push(OfflineModelInfo {
            repo,
            label,
            model: model.to_string(),
            size_bytes: dir_size(&path),
            complete,
        });
    }
    out.sort_by(|a, b| a.repo.cmp(&b.repo));
    out
}

/// 进程内模型缓存移除（释放 ONNX 会话的文件句柄；在途 Arc 引用由最后持有者释放）
fn evict_cached_pair(key: &str) {
    if let Ok(mut guard) = PAIRS.lock() {
        if let Some(map) = guard.as_mut() {
            map.remove(key);
        }
    }
}

/// 删除已安装模型（目录整体删除，含下载中断残留）。Windows 上若翻译进行中
/// 会话仍持句柄，删除会失败——先驱逐缓存再删，失败时提示稍后重试
pub fn delete_installed_model(repo: &str) -> Result<(), String> {
    evict_cached_pair(repo);
    let dir = models_root().join(repo.replace('/', "_"));
    if !dir.exists() {
        return Ok(());
    }
    std::fs::remove_dir_all(&dir)
        .map_err(|e| format!("删除失败（模型可能正被翻译任务占用，请稍后重试）: {e}"))
}

/// 当前方向所需模型是否已下载齐全（预热只加载已就绪模型，绝不触发下载——
/// 首次使用仍走翻译时的按需下载提示流程）
fn models_ready_for(model: &str, hops: &[(&str, &str)]) -> bool {
    let check = |dir: PathBuf, kind: ModelKind| {
        [
            dir.join("tokenizer.json"),
            dir.join("encoder_model_quantized.onnx"),
            dir.join(decoder_file_name(kind)),
        ]
        .iter()
        .all(|f| f.exists() && std::fs::metadata(f).map(|m| m.len() > 0).unwrap_or(false))
    };
    if model == "nllb-200" {
        return check(models_root().join(NLLB_REPO.replace('/', "_")), ModelKind::Nllb200);
    }
    hops.iter().all(|(f, t)| {
        pair_repo(f, t)
            .map(|repo| check(models_root().join(repo.replace('/', "_")), ModelKind::OpusMt))
            .unwrap_or(false)
    })
}

/// 是否需要启动预热。
/// 判据：离线翻译已启用 **且** 它是"当前翻译源"。
/// 反例（为什么加这条）：当前翻译源是百度翻译时，离线只是兜底，
/// 却仍会在启动时把 NLLB-200 的 870MB 权重常驻内存（实测 idle RSS 1.5GB）。
/// 这类场景改为首次真正用到离线时懒加载，代价只有那一次 1-3 秒加载。
fn should_warmup(settings: &crate::system::AppSettings) -> bool {
    settings.offline_engine != "disabled" && settings.current_engine == "离线翻译"
}

/// 启动预热：把当前默认方向已下载的模型会话提前加载进进程缓存
/// （OPUS-MT 会话加载 1-3 秒，懒加载时首次框选翻译明显卡顿）。
/// 由 main.rs 启动后台线程延迟调用；失败静默，不影响正常使用
pub async fn warmup() {
    let settings = crate::system::load_settings();
    if !should_warmup(&settings) {
        return;
    }
    let model = settings.offline_model.clone();
    let direction = settings.default_translation_direction.clone();
    let (from, to) = direction
        .split_once("->")
        .map(|(f, t)| (f.to_string(), t.to_string()))
        .unwrap_or_else(|| ("en".to_string(), "zh".to_string()));
    let from = if from == "auto" { "en".to_string() } else { from };

    let hops: Vec<(&'static str, &'static str)> = if model == "nllb-200" {
        vec![(boxed_pair(&from), boxed_pair(&to))]
    } else {
        route(&from, &to)
    };
    if hops.is_empty() || !models_ready_for(&model, &hops) {
        return; // 未下载/方向不支持：保持懒加载语义
    }

    let started = std::time::Instant::now();
    let result: Result<usize, String> = (|| {
        if model == "nllb-200" {
            let dir = models_root().join(NLLB_REPO.replace('/', "_"));
            get_pair_cached(NLLB_REPO, &dir, ModelKind::Nllb200)?;
            return Ok(1);
        }
        let mut n = 0;
        for (f, t) in &hops {
            let repo = pair_repo(f, t).ok_or("无对应本地模型")?;
            let dir = models_root().join(repo.replace('/', "_"));
            get_pair_cached(repo, &dir, ModelKind::OpusMt)?;
            n += 1;
        }
        Ok(n)
    })();
    match result {
        Ok(n) => eprintln!(
            "[warmup] 离线模型预热完成（{n}个会话，{:?}）",
            started.elapsed()
        ),
        Err(e) => eprintln!("[warmup] 离线模型预热跳过: {e}"),
    }
}

// ============ 引擎实现 ============

pub struct OfflineMtEngine {
    /// 离线模型选择（settings.offline_model）："opus-mt" | "nllb-200"
    model: String,
}

impl OfflineMtEngine {
    pub fn new() -> Self {
        Self { model: "opus-mt".to_string() }
    }
    pub fn with_model(model: &str) -> Self {
        Self { model: model.to_string() }
    }
}

impl Default for OfflineMtEngine {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl TranslationEngine for OfflineMtEngine {
    fn name(&self) -> &str {
        "离线翻译"
    }

    fn engine_type(&self) -> crate::engines::EngineType {
        crate::engines::EngineType::Offline
    }

    /// 无需密钥；启用与否由 settings.offline_engine 在 build_manager 层控制
    fn is_configured(&self) -> bool {
        true
    }

    async fn translate(&self, text: &str, from: &str, to: &str) -> Result<String, String> {
        if text.trim().is_empty() {
            return Ok(String::new());
        }
        let from = if from == "auto" {
            detect_lang(text)
        } else {
            from
        };
        // 源语言与目标相同：无需翻译，直接原文返回（避免"暂不支持 x→x"误报）
        if from == to {
            return Ok(text.to_string());
        }
        // NLLB-200：单一模型直达任意语言对；OPUS-MT：中英直达+其余经英中转
        let is_nllb = self.model == "nllb-200";
        let hops: Vec<(&'static str, &'static str)> = if is_nllb {
            vec![(boxed_pair(from), boxed_pair(to))]
        } else {
            route(from, to)
        };
        if hops.is_empty() {
            return Err(format!(
                "离线翻译暂不支持 {}→{}（无对应本地模型）",
                lang_name(from),
                lang_name(to)
            ));
        }

        // 下载是异步IO：在阻塞推理前完成
        if is_nllb {
            ensure_nllb_model().await?;
        } else {
            for (f, t) in &hops {
                ensure_pair_models(f, t).await?;
            }
        }

        let model = self.model.clone();
        let text = text.to_string();
        tauri::async_runtime::spawn_blocking(move || translate_blocking(&model, &hops, &text))
            .await
            .map_err(|e| format!("离线翻译任务执行失败: {e}"))?
    }
}

// ============ 测试 ============

#[cfg(test)]
mod tests {
    use super::*;

    /// 回归：只有"当前翻译源 = 离线翻译"时才预热。
    /// 否则当前翻译源是百度翻译这类在线引擎时，NLLB-200 的 870MB 权重会白白常驻
    /// （实测 idle RSS 从 ~600MB 涨到 1.5GB）。
    #[test]
    fn regression_warmup_only_when_offline_is_current_engine() {
        let mut s = crate::system::AppSettings::default();
        s.offline_engine = "marian".to_string();
        s.current_engine = "百度翻译".to_string();
        assert!(!should_warmup(&s), "在线引擎为主时不应预热离线模型");
        s.current_engine = "离线翻译".to_string();
        assert!(should_warmup(&s), "离线为当前翻译源时必须预热");
        s.current_engine = "离线翻译".to_string();
        s.offline_engine = "disabled".to_string();
        assert!(!should_warmup(&s), "离线被禁用时不预热");
    }

    #[test]
    fn test_detect_lang() {
        assert_eq!(detect_lang("Hello, world!"), "en");
        assert_eq!(detect_lang("你好，世界"), "zh");
        assert_eq!(detect_lang("こんにちは世界"), "ja");
        assert_eq!(detect_lang("안녕하세요"), "ko");
        assert_eq!(detect_lang("Привет мир"), "ru");
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn test_to_simplified() {
        assert_eq!(to_simplified("這是一個測試"), "这是一个测试");
        assert_eq!(to_simplified("我喜歡貓"), "我喜欢猫");
        // 简体/标点原样保留
        assert_eq!(to_simplified("你好，世界！hello"), "你好，世界！hello");
    }

    #[test]
    fn test_route() {
        // 直达
        assert_eq!(route("en", "zh"), vec![("en", "zh")]);
        assert_eq!(route("zh", "en"), vec![("zh", "en")]);
        // 经英语中转
        assert_eq!(route("ja", "zh"), vec![("ja", "en"), ("en", "zh")]);
        assert_eq!(route("zh", "ja"), vec![("zh", "en"), ("en", "ja")]);
        assert_eq!(route("fr", "de"), vec![("fr", "en"), ("en", "de")]);
        // 同语言/不支持
        assert!(route("zh", "zh").is_empty());
        assert!(route("xx", "yy").is_empty());
    }

    #[test]
    fn test_char_slice_idx() {
        let s = "你好世界hello";
        // 返回值必须落在 char boundary 上
        assert_eq!(&s[..char_slice_idx(s, 1)], "你");
        assert_eq!(&s[..char_slice_idx(s, 4)], "你好世界");
        assert_eq!(&s[..char_slice_idx(s, 6)], "你好世界he");
        // 超过字符数/空串：取整段
        assert_eq!(char_slice_idx(s, 100), s.len());
        assert_eq!(char_slice_idx("", 5), 0);
    }

    /// 端到端：真实下载 en→zh 模型（约100MB，首次运行耗时几分钟）并翻译
    #[tokio::test]
    #[ignore]
    async fn test_offline_mt_en2zh() {
        std::env::set_var("SMART_TRANSLATOR_MODELS_DIR", "../../../../models/mt");
        let engine = OfflineMtEngine::new();
        let t0 = std::time::Instant::now();
        let out = engine.translate("Hello world, this is a test.", "en", "zh").await.unwrap();
        let t1 = std::time::Instant::now();
        println!("[offline-mt] en→zh 首次(含加载) {:?}: {out}", t0.elapsed());
        let out2 = engine.translate("The weather is nice today.", "en", "zh").await.unwrap();
        println!("[offline-mt] en→zh 纯推理 {:?}: {out2}", t1.elapsed());
        assert!(out2.chars().any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c)));
        assert!(out.chars().any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c)));
    }

    /// 诊断：复现"短输入触发失控长输出"（用户反馈：Mini Map and Mini Map test
    /// 被离线 en→zh 译成一百多字的胡言乱语）。需真实模型：
    /// set SMART_TRANSLATOR_MODELS_DIR=<models\mt> 后
    /// cargo test --release -- --ignored diag_offline_mt_degenerate_input --nocapture
    #[tokio::test]
    #[ignore]
    async fn diag_offline_mt_degenerate_input() {
        for model in ["opus-mt", "nllb-200"] {
            diag_one_model(model).await;
        }
    }

    async fn diag_one_model(model: &str) {
        println!("===== 模型: {model} =====");
        let engine = OfflineMtEngine::with_model(model);
        for s in [
            "Mini Map and Mini Map test",
            "Mini Map test",
            "Hello world, this is a test.",
            "The weather is nice today.",
            "One or more mods caused the game to crash on launch.",
            "Please disable some mods and restart the game to see if it works.",
        ] {
            let t0 = std::time::Instant::now();
            match engine.translate(s, "en", "zh").await {
                Ok(out) => println!(
                    "[diag] {s:?}\n   -> {} 字 ({:?}): {out}",
                    out.chars().count(),
                    t0.elapsed()
                ),
                Err(e) => println!("[diag] {s:?} -> ERR {e}"),
            }
        }
    }

    /// 端到端：zh→en（复用已下载缓存）
    #[tokio::test]
    #[ignore]
    async fn test_offline_mt_zh2en() {
        std::env::set_var("SMART_TRANSLATOR_MODELS_DIR", "../../../../models/mt");
        let engine = OfflineMtEngine::new();
        let out = engine.translate("今天天气真好，我们去公园散步吧。", "zh", "en").await.unwrap();
        println!("[offline-mt] zh→en: {out}");
        assert!(out.to_lowercase().contains("weather") || out.to_lowercase().contains("park"));
    }

    /// 端到端：ja→zh 经英语中转（验证 pivot 与 ja-en 模型下载）
    #[tokio::test]
    #[ignore]
    async fn test_offline_mt_ja2zh_pivot() {
        std::env::set_var("SMART_TRANSLATOR_MODELS_DIR", "../../../../models/mt");
        let engine = OfflineMtEngine::new();
        let out = engine.translate("私は猫が好きです。", "ja", "zh").await.unwrap();
        println!("[offline-mt] ja→zh (pivot): {out}");
        assert!(out.chars().any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c)));
    }

    /// 端到端：长文本按句分块翻译（>500 token 自动切块拼接，不截断丢内容）
    #[tokio::test]
    #[ignore]
    async fn test_offline_mt_long_text() {
        std::env::set_var("SMART_TRANSLATOR_MODELS_DIR", "../../../../models/mt");
        let engine = OfflineMtEngine::new();
        // 80 句 ≈ 550+ token，超过 MAX_SRC_TOKENS(500)，应分块翻译
        let text = "The weather is nice today. ".repeat(80);
        let out = engine.translate(&text, "en", "zh").await.unwrap();
        println!("[offline-mt] long text output len(chars)={}", out.chars().count());
        // 若仍按旧逻辑截断为单块，输出长度会远小于此
        assert!(out.chars().count() > 300);
    }

    /// 诊断：NLLB 非 merged 解码器 introspect + 单 beam 贪心逐步预测
    #[tokio::test]
    #[ignore]
    async fn test_nllb_debug_greedy() {
        std::env::set_var("SMART_TRANSLATOR_MODELS_DIR", "../../../../models/mt");
        ensure_nllb_model().await.unwrap();
        let dir = models_root().join(NLLB_REPO.replace('/', "_"));
        let pair = get_pair_cached(NLLB_REPO, &dir, ModelKind::Nllb200).unwrap();
        let mut p = pair.lock().unwrap();
        let names: Vec<String> = p.decoder.inputs().iter().map(|i| i.name().to_string()).collect();
        println!("decoder inputs: {names:?}");
        let out_names: Vec<String> = p.decoder.outputs().iter().map(|o| o.name().to_string()).collect();
        println!("decoder outputs: {out_names:?}");
        println!("pad_id={} eos_id={}", p.pad_id, p.eos_id);

        let tgt = p.tokenizer.token_to_id("zho_Hans").unwrap();
        let src = p.tokenizer.token_to_id("eng_Latn").unwrap();
        let text = "The weather is nice today.";
        let enc = p.tokenizer.encode(text, false).unwrap();
        let raw: Vec<i64> = enc.get_ids().iter().map(|&i| i as i64).collect();
        println!("raw encode 首4 = {:?} (无模板,首token是正文)", &raw[..4.min(raw.len())]);
        // 与 beam_decode 一致：显式构造 [源语言码, 正文..., </s>]
        let mut ids = vec![src as i64];
        ids.extend(raw);
        ids.push(p.eos_id as i64);
        let attn = vec![1i64; ids.len()];
        let (hidden, l, d) = run_encoder(&mut p, &ids, &attn).unwrap();
        let mut dec = vec![p.eos_id as i64, tgt as i64];
        for step in 0..12 {
            let logits = run_decoder_full(&mut p, &[dec.clone()], &hidden, l, d, &attn).unwrap();
            let lv = &logits[0];
            let mut idx: Vec<u32> = (0..lv.len() as u32).collect();
            idx.sort_unstable_by(|a, b| {
                lv[*b as usize].partial_cmp(&lv[*a as usize]).unwrap()
            });
            let tops: Vec<String> = idx
                .iter()
                .take(3)
                .map(|&t| {
                    format!(
                        "{}({})",
                        p.tokenizer.id_to_token(t).unwrap_or_default(),
                        lv[t as usize]
                    )
                })
                .collect();
            println!("step {step}: top3 = {tops:?}");
            dec.push(idx[0] as i64);
            if idx[0] == p.eos_id {
                break;
            }
        }
        let out_ids: Vec<u32> = dec[2..].iter().map(|&t| t as u32).collect();
        println!("greedy: {:?}", p.tokenizer.decode(&out_ids, true));
    }

    /// 端到端：NLLB-200 非 merged 解码器（验证退化修复后的真实翻译质量）
    #[tokio::test]
    #[ignore]
    async fn test_offline_mt_nllb_sentence() {
        std::env::set_var("SMART_TRANSLATOR_MODELS_DIR", "../../../../models/mt");
        let engine = OfflineMtEngine::with_model("nllb-200");
        let out = engine
            .translate("The weather is nice today.", "en", "zh")
            .await
            .unwrap();
        println!("[offline-mt] nllb en→zh: {out}");
        // 修复前该句第4步起退化为英文循环；修复后应输出纯中文短句
        let han = out.chars().filter(|c| ('\u{4E00}'..='\u{9FFF}').contains(c)).count();
        assert!(han >= 3, "NLLB 输出退化（无足够中文字符）: {out}");
        assert!(!out.contains("The weather"), "NLLB 输出回退英文原文: {out}");
        // 反向：zh→en（验证源语言码 zho_Hans 前缀的显式构造）
        let out2 = engine.translate("今天天气很好。", "zh", "en").await.unwrap();
        println!("[offline-mt] nllb zh→en: {out2}");
        let lower = out2.to_lowercase();
        assert!(
            lower.contains("weather") || lower.contains("nice") || lower.contains("good"),
            "NLLB zh→en 输出异常: {out2}"
        );
    }
}
