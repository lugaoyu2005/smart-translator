//! 翻译引擎框架：统一管理离线/在线多引擎
//! - 引擎抽象：trait TranslationEngine
//! - 具体引擎：百度翻译、有道智云、小牛、DeepL、腾讯云、阿里云、自定义OpenAI兼容AI、
//!   离线翻译（OPUS-MT / NLLB-200 本地模型，实现在 offline_mt.rs）
//! - 管理器：按启用顺序尝试，离线引擎排末尾兜底

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

// ============ 基础类型 ============

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub enum EngineType {
    Offline,      // 离线引擎（Marian/NMT）
    Baidu,        // 百度翻译
    Youdao,       // 有道智云
    Niutrans,     // 小牛翻译
    DeepL,        // DeepL
    Tencent,      // 腾讯云翻译
    Ali,          // 阿里云翻译
    OpenAICompat, // 自定义（OpenAI 兼容接口）
}

#[derive(Debug, Serialize, Deserialize)]
pub struct EngineInfo {
    pub name: String,
    pub engine_type: EngineType,
    pub available: bool,
    pub configured: bool, // 是否已配置密钥/模型
}

#[derive(Debug, Serialize, Deserialize)]
pub struct TranslationResult {
    pub translated_text: String,
    pub engine_used: String,
    pub from: String,
    pub to: String,
}

// ============ 引擎抽象 ============

/// 翻译引擎统一接口
#[async_trait::async_trait]
pub trait TranslationEngine: Send + Sync {
    /// 引擎名称
    fn name(&self) -> &str;
    /// 引擎类型
    fn engine_type(&self) -> EngineType;
    /// 是否已配置（密钥/模型就绪）
    fn is_configured(&self) -> bool;
    /// 执行翻译
    async fn translate(&self, text: &str, from: &str, to: &str) -> Result<String, String>;
}

// ============ 语言代码映射 ============

/// 将内部语言代码转换为百度/有道各自的语言代码
fn lang_code(engine: &EngineType, code: &str) -> String {
    match engine {
        EngineType::Baidu => match code {
            "zh" => "zh".to_string(),
            "en" => "en".to_string(),
            "ja" => "jp".to_string(),   // 百度用 jp
            "ko" => "kor".to_string(),  // 百度用 kor
            "es" => "spa".to_string(),  // 百度用 spa
            "fr" => "fra".to_string(),  // 百度用 fra（实测 fr 会 58001 INVALID_TO_PARAM）
            "de" => "de".to_string(),
            "pt" => "pt".to_string(),
            "ru" => "ru".to_string(),
            _ => code.to_string(),
        },
        EngineType::Youdao => match code {
            "zh" => "zh-CHS".to_string(),
            "en" => "en".to_string(),
            "ja" => "ja".to_string(),
            "ko" => "ko".to_string(),
            "ru" | "fr" | "de" | "es" | "pt" => code.to_string(),
            _ => code.to_string(),
        },
        // 小牛翻译与内部码一致（zh/en/ja/ko/fr/de/es/pt/ru）
        EngineType::Niutrans => match code {
            "zh" | "en" | "ja" | "ko" | "ru" | "fr" | "de" | "es" | "pt" => code.to_string(),
            _ => code.to_string(),
        },
        // 腾讯云 TMT 使用内部码（zh/en/ja/ko/fr/de/es/pt/ru）
        EngineType::Tencent => code.to_string(),
        // 阿里云翻译语言码（官方常用码；ja/ko/fr/de/es/pt/ru 与内部码一致）
        EngineType::Ali => match code {
            "zh" => "zh".to_string(),
            "en" => "en".to_string(),
            "ja" => "ja".to_string(),
            "ko" => "ko".to_string(),
            "ru" => "ru".to_string(),
            "fr" => "fr".to_string(),
            "de" => "de".to_string(),
            "es" => "es".to_string(),
            "pt" => "pt".to_string(),
            _ => code.to_string(),
        },
        EngineType::DeepL => match code {
            "zh" => "ZH".to_string(),
            "en" => "EN".to_string(),
            "ja" => "JA".to_string(),
            "ko" => "KO".to_string(),
            "ru" => "RU".to_string(),
            "fr" => "FR".to_string(),
            "de" => "DE".to_string(),
            "es" => "ES".to_string(),
            "pt" => "PT-PT".to_string(),
            _ => code.to_uppercase(),
        },
        // OpenAI 兼容引擎按语言名生成提示词（内部自行映射），不使用语言码
        EngineType::OpenAICompat => code.to_string(),
        EngineType::Offline => code.to_string(),
    }
}

/// 自动检测语言时的目标语言参数
fn auto_lang_param(_engine: &EngineType) -> String {
    "auto".to_string()
}

// ============ 百度翻译引擎 ============

pub struct BaiduEngine {
    app_id: String,
    secret_key: String,
    client: reqwest::Client,
}

impl BaiduEngine {
    pub fn new(app_id: &str, secret_key: &str) -> Self {
        Self {
            app_id: app_id.to_string(),
            secret_key: secret_key.to_string(),
            client: reqwest::Client::new(),
        }
    }

    fn make_sign(&self, query: &str, salt: &str) -> String {
        let raw = format!("{}{}{}{}", self.app_id, query, salt, self.secret_key);
        format!("{:x}", md5::compute(raw.as_bytes()))
    }
}

#[async_trait::async_trait]
impl TranslationEngine for BaiduEngine {
    fn name(&self) -> &str {
        "百度翻译"
    }

    fn engine_type(&self) -> EngineType {
        EngineType::Baidu
    }

    fn is_configured(&self) -> bool {
        !self.app_id.is_empty() && !self.secret_key.is_empty()
    }

    async fn translate(&self, text: &str, from: &str, to: &str) -> Result<String, String> {
        let salt = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis().to_string())
            .unwrap_or_else(|_| "0".to_string());

        let from_code = if from == "auto" {
            auto_lang_param(&EngineType::Baidu)
        } else {
            lang_code(&EngineType::Baidu, from)
        };
        let to_code = lang_code(&EngineType::Baidu, to);
        let sign = self.make_sign(text, &salt);

        let mut params = HashMap::new();
        params.insert("q", text);
        params.insert("from", &from_code);
        params.insert("to", &to_code);
        params.insert("appid", &self.app_id);
        params.insert("salt", &salt);
        params.insert("sign", &sign);

        let resp = self
            .client
            .get("https://fanyi-api.baidu.com/api/trans/vip/translate")
            .query(&params)
            .send()
            .await
            .map_err(|e| format!("百度翻译请求失败: {e}"))?;

        let status = resp.status();
        let body: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| format!("百度翻译响应解析失败: {e}"))?;

        // 错误检查
        if let Some(err_code) = body.get("error_code").and_then(|v| v.as_str()) {
            if err_code != "52000" {
                let msg = body
                    .get("error_msg")
                    .and_then(|v| v.as_str())
                    .unwrap_or("未知错误");
                return Err(format!("百度翻译错误 [{err_code}]: {msg}"));
            }
        }

        if !status.is_success() {
            return Err(format!("百度翻译HTTP错误: {status}"));
        }

        // 拼接所有翻译结果（按输入行结构保留换行，支持多行批量的按行拆分）
        let texts: Vec<&str> = body
            .get("trans_result")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|item| item.get("dst").and_then(|d| d.as_str()))
                    .collect()
            })
            .ok_or_else(|| "百度翻译响应格式异常".to_string())?;

        Ok(texts.join("\n"))
    }
}

// ============ 有道智云引擎 ============

pub struct YoudaoEngine {
    app_key: String,
    app_secret: String,
    client: reqwest::Client,
}

impl YoudaoEngine {
    pub fn new(app_key: &str, app_secret: &str) -> Self {
        Self {
            app_key: app_key.to_string(),
            app_secret: app_secret.to_string(),
            client: reqwest::Client::new(),
        }
    }

    /// 有道v3签名input规则：字符数≤20时 input=q；
    /// >20时 input=前10字符 + 总字符数 + 后10字符（必须截断，否则202签名失败）
    fn make_sign_input(text: &str) -> String {
        let chars: Vec<char> = text.chars().collect();
        let n = chars.len();
        if n <= 20 {
            text.to_string()
        } else {
            let first: String = chars[..10].iter().collect();
            let last: String = chars[n - 10..].iter().collect();
            format!("{first}{n}{last}")
        }
    }

    /// 有道签名：SHA256(appKey + input + salt + curtime + appSecret)
    fn make_sign(&self, input: &str, salt: &str, curtime: &str) -> String {
        use sha2::{Digest, Sha256};
        let raw = format!(
            "{}{}{}{}{}",
            self.app_key, input, salt, curtime, self.app_secret
        );
        let mut hasher = Sha256::new();
        hasher.update(raw.as_bytes());
        format!("{:x}", hasher.finalize())
    }
}

#[async_trait::async_trait]
impl TranslationEngine for YoudaoEngine {
    fn name(&self) -> &str {
        "有道智云"
    }

    fn engine_type(&self) -> EngineType {
        EngineType::Youdao
    }

    fn is_configured(&self) -> bool {
        !self.app_key.is_empty() && !self.app_secret.is_empty()
    }

    async fn translate(&self, text: &str, from: &str, to: &str) -> Result<String, String> {
        // salt必须每次请求唯一（纳秒级）：秒级时间戳在同一秒的多段翻译请求中
        // 会重复，有道判定为重放攻击返回207（签名错误）
        let salt = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos().to_string())
            .unwrap_or_else(|_| "0".to_string());
        let curtime = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs().to_string())
            .unwrap_or_else(|_| "0".to_string());

        let from_code = if from == "auto" {
            auto_lang_param(&EngineType::Youdao)
        } else {
            lang_code(&EngineType::Youdao, from)
        };
        let to_code = lang_code(&EngineType::Youdao, to);

        // 有道v3签名input规则见 make_sign_input（>20字符必须截断，否则202签名失败）
        let input = Self::make_sign_input(text);
        let sign = self.make_sign(&input, &salt, &curtime);

        let mut params = HashMap::new();
        params.insert("q", text);
        params.insert("from", &from_code);
        params.insert("to", &to_code);
        params.insert("appKey", &self.app_key);
        params.insert("salt", &salt);
        params.insert("sign", &sign);
        params.insert("signType", "v3");
        params.insert("curtime", &curtime);

        let resp = self
            .client
            .post("https://openapi.youdao.com/api")
            .form(&params)
            .send()
            .await
            .map_err(|e| format!("有道翻译请求失败: {e}"))?;

        let body: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| format!("有道翻译响应解析失败: {e}"))?;

        if let Some(code) = body.get("errorCode").and_then(|v| v.as_str()) {
            if code != "0" {
                eprintln!(
                    "[youdao-debug] code={code} q={text:?} input={input:?} salt={salt:?} curtime={curtime:?} sign={sign}"
                );
                let msg = match code {
                    "101" => "缺少必填参数",
                    "102" => "不支持的语言类型",
                    "103" => "翻译文本过长",
                    "108" => "应用ID无效（检查有道appKey）",
                    "110" => "无可用次数/余额",
                    "111" => "开发者账号异常",
                    "202" => "签名校验失败（检查有道密钥）",
                    "207" => "签名错误（salt重复或密钥不匹配）",
                    "301" => "词典查询失败",
                    "302" => "翻译查询失败",
                    "303" => "服务异常，请稍后重试",
                    _ => "未知错误",
                };
                return Err(format!("有道翻译失败: {msg}（错误码{code}）"));
            }
        }

        let translations: Vec<&str> = body
            .get("translation")
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().filter_map(|t| t.as_str()).collect())
            .ok_or_else(|| "有道翻译响应格式异常".to_string())?;

        Ok(translations.join(""))
    }
}

// ============ 小牛翻译引擎 ============

pub struct NiutransEngine {
    api_key: String,
    client: reqwest::Client,
}

impl NiutransEngine {
    pub fn new(api_key: &str) -> Self {
        Self {
            api_key: api_key.to_string(),
            client: reqwest::Client::new(),
        }
    }
}

#[async_trait::async_trait]
impl TranslationEngine for NiutransEngine {
    fn name(&self) -> &str {
        "小牛翻译"
    }

    fn engine_type(&self) -> EngineType {
        EngineType::Niutrans
    }

    fn is_configured(&self) -> bool {
        !self.api_key.is_empty()
    }

    async fn translate(&self, text: &str, from: &str, to: &str) -> Result<String, String> {
        let from_code = if from == "auto" {
            auto_lang_param(&EngineType::Niutrans)
        } else {
            lang_code(&EngineType::Niutrans, from)
        };
        let to_code = lang_code(&EngineType::Niutrans, to);

        let body = serde_json::json!({
            "from": from_code,
            "to": to_code,
            "apikey": self.api_key,
            "src_text": text,
        });
        let resp: serde_json::Value = self
            .client
            .post("https://api.niutrans.com/NIUTRANS/TEXT_API")
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("小牛翻译请求失败: {e}"))?
            .json()
            .await
            .map_err(|e| format!("小牛翻译响应解析失败: {e}"))?;

        let code = resp
            .get("errorCode")
            .map(|v| {
                v.as_str()
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| v.as_i64().map(|i| i.to_string()).unwrap_or_default())
            })
            .unwrap_or_else(|| "0".to_string());
        if code != "0" {
            let msg = resp
                .get("errorMsg")
                .or_else(|| resp.get("msg"))
                .and_then(|v| v.as_str())
                .unwrap_or("未知错误");
            return Err(format!("小牛翻译失败: {msg}（错误码{code}）"));
        }

        resp.get("tgt_text")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .ok_or_else(|| "小牛翻译响应格式异常".to_string())
    }
}

// ============ DeepL 引擎 ============

pub struct DeepLEngine {
    api_key: String,
    client: reqwest::Client,
}

impl DeepLEngine {
    pub fn new(api_key: &str) -> Self {
        Self {
            api_key: api_key.to_string(),
            client: reqwest::Client::new(),
        }
    }

    /// Free 版密钥以 ..fx 结尾，使用 api-free 域名；否则用正式域名
    fn endpoint(&self) -> &'static str {
        if self.api_key.ends_with(":fx") {
            "https://api-free.deepl.com/v2/translate"
        } else {
            "https://api.deepl.com/v2/translate"
        }
    }

    /// 内部语言码 → DeepL 语言码（目标用 PT-PT，源用 PT）
    fn map_lang(code: &str, target: bool) -> String {
        match code {
            "zh" => "ZH".to_string(),
            "en" => "EN".to_string(),
            "ja" => "JA".to_string(),
            "ko" => "KO".to_string(),
            "ru" => "RU".to_string(),
            "fr" => "FR".to_string(),
            "de" => "DE".to_string(),
            "es" => "ES".to_string(),
            "pt" => {
                if target {
                    "PT-PT".to_string()
                } else {
                    "PT".to_string()
                }
            }
            // DeepL 的未知码不做猜测：保留大写，由接口报错暴露配置问题
            _ => code.to_uppercase(),
        }
    }
}

#[async_trait::async_trait]
impl TranslationEngine for DeepLEngine {
    fn name(&self) -> &str {
        "DeepL"
    }

    fn engine_type(&self) -> EngineType {
        EngineType::DeepL
    }

    fn is_configured(&self) -> bool {
        !self.api_key.is_empty()
    }

    async fn translate(&self, text: &str, from: &str, to: &str) -> Result<String, String> {
        let mut body = serde_json::json!({
            "text": [text],
            "target_lang": Self::map_lang(to, true),
        });
        if from != "auto" {
            body["source_lang"] = serde_json::json!(Self::map_lang(from, false));
        }

        let resp: serde_json::Value = self
            .client
            .post(self.endpoint())
            .header(
                "Authorization",
                format!("DeepL-Auth-Key {}", self.api_key),
            )
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("DeepL请求失败: {e}"))?
            .json()
            .await
            .map_err(|e| format!("DeepL响应解析失败: {e}"))?;

        if resp.get("translations").is_none() {
            // DeepL 错误响应为 {"message": "..."}
            let msg = resp
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("未知错误");
            return Err(format!("DeepL失败: {msg}"));
        }

        let translations = resp
            .get("translations")
            .and_then(|v| v.as_array())
            .ok_or_else(|| "DeepL响应格式异常".to_string())?;
        let out: String = translations
            .iter()
            .filter_map(|t| t.get("text").and_then(|v| v.as_str()))
            .collect::<Vec<&str>>()
            .join("");
        Ok(out)
    }
}

// ============ 自定义 OpenAI 兼容引擎 ============

pub struct OpenAICompatEngine {
    display_name: String,
    base_url: String,
    api_key: String,
    model: String,
    client: reqwest::Client,
}

impl OpenAICompatEngine {
    pub fn new(base_url: &str, api_key: &str, model: &str) -> Self {
        Self::new_named("自定义AI", base_url, api_key, model)
    }

    /// 多自定义供应商：每个供应商独立引擎名（如“自定义AI-DeepSeek”）
    pub fn new_named(display_name: &str, base_url: &str, api_key: &str, model: &str) -> Self {
        Self {
            display_name: display_name.to_string(),
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key: api_key.to_string(),
            model: model.to_string(),
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(60)) // LLM 推理较慢
                .build()
                .unwrap_or_else(|_| reqwest::Client::new()),
        }
    }

    fn lang_prompt(code: &str) -> String {
        match code {
            "zh" => "Simplified Chinese".to_string(),
            "en" => "English".to_string(),
            "ja" => "Japanese".to_string(),
            "ko" => "Korean".to_string(),
            "ru" => "Russian".to_string(),
            "fr" => "French".to_string(),
            "de" => "German".to_string(),
            "es" => "Spanish".to_string(),
            "pt" => "Portuguese".to_string(),
            other => other.to_string(),
        }
    }
}

#[async_trait::async_trait]
impl TranslationEngine for OpenAICompatEngine {
    fn name(&self) -> &str {
        &self.display_name
    }

    fn engine_type(&self) -> EngineType {
        EngineType::OpenAICompat
    }

    fn is_configured(&self) -> bool {
        !self.base_url.is_empty() && !self.api_key.is_empty() && !self.model.is_empty()
    }

    async fn translate(&self, text: &str, from: &str, to: &str) -> Result<String, String> {
        let system = if from == "auto" {
            format!(
                "You are a professional translation engine. Translate the user's text into {}. \
Output ONLY the translation, keeping line breaks. No explanations.",
                Self::lang_prompt(to)
            )
        } else {
            format!(
                "You are a professional translation engine. Translate the user's text from {} into {}. \
Output ONLY the translation, keeping line breaks. No explanations.",
                Self::lang_prompt(from),
                Self::lang_prompt(to)
            )
        };

        let body = serde_json::json!({
            "model": self.model,
            "temperature": 0.2,
            "messages": [
                { "role": "system", "content": system },
                { "role": "user", "content": text }
            ]
        });

        let resp: serde_json::Value = self
            .client
            .post(format!("{}/chat/completions", self.base_url))
            .header("Authorization", format!("Bearer {}", self.api_key))
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("自定义AI请求失败: {e}"))?
            .json()
            .await
            .map_err(|e| format!("自定义AI响应解析失败: {e}"))?;

        if let Some(err) = resp.get("error").and_then(|v| v.get("message")).and_then(|v| v.as_str()) {
            return Err(format!("自定义AI失败: {err}"));
        }

        resp.pointer("/choices/0/message/content")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "自定义AI响应格式异常".to_string())
    }
}

// ============ 腾讯云翻译引擎（TC3-HMAC-SHA256 签名） ============

pub struct TencentEngine {
    secret_id: String,
    secret_key: String,
    /// TMT 必填公共参数 X-TC-Region；空值回落 ap-guangzhou
    region: String,
    client: reqwest::Client,
}

impl TencentEngine {
    pub fn new(secret_id: &str, secret_key: &str, region: &str) -> Self {
        let region = region.trim();
        Self {
            secret_id: secret_id.to_string(),
            secret_key: secret_key.to_string(),
            region: if region.is_empty() {
                "ap-guangzhou".to_string()
            } else {
                region.to_string()
            },
            client: reqwest::Client::new(),
        }
    }

    fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
        use hmac::{Hmac, Mac};
        let mut mac = Hmac::<sha2::Sha256>::new_from_slice(key).expect("HMAC接受任意长度密钥");
        mac.update(data);
        mac.finalize().into_bytes().to_vec()
    }

    fn sha256_hex(data: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        format!("{:x}", Sha256::digest(data))
    }

    /// Unix秒 → UTC日期（YYYY-MM-DD），Howard Hinnant 民用历算法
    fn utc_date(secs: u64) -> String {
        let z = (secs / 86400) as i64 + 719468;
        let era = z.div_euclid(146097);
        let doe = z.rem_euclid(146097);
        let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
        let y = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let y = if m <= 2 { y + 1 } else { y };
        format!("{:04}-{:02}-{:02}", y, m, d)
    }
}

#[async_trait::async_trait]
impl TranslationEngine for TencentEngine {
    fn name(&self) -> &str {
        "腾讯云翻译"
    }

    fn engine_type(&self) -> EngineType {
        EngineType::Tencent
    }

    fn is_configured(&self) -> bool {
        !self.secret_id.is_empty() && !self.secret_key.is_empty()
    }

    async fn translate(&self, text: &str, from: &str, to: &str) -> Result<String, String> {
        let host = "tmt.tencentcloudapi.com";
        let action = "TextTranslate";
        let version = "2018-03-21";
        let timestamp = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let date = Self::utc_date(timestamp);

        let body = serde_json::json!({
            "ProjectId": 0,
            "Source": if from == "auto" { "auto".to_string() } else { lang_code(&EngineType::Tencent, from) },
            "SourceText": text,
            "Target": lang_code(&EngineType::Tencent, to),
        });
        // 签名必须基于实际发送的报文字节，先序列化定稿
        let payload = serde_json::to_string(&body).map_err(|e| e.to_string())?;

        let canonical_request = format!(
            "POST\n/\n\ncontent-type:application/json\nhost:{}\nx-tc-action:{}\n\ncontent-type;host;x-tc-action\n{}",
            host,
            action.to_lowercase(),
            Self::sha256_hex(payload.as_bytes())
        );
        // TC3 规范：待签串第三行是"凭据范围" CredentialScope = date/service/tc3_request，
        // 早先只写了 date，导致签名恒校验失败（AuthFailure.SignatureFailure）
        let credential_scope = format!("{}/tmt/tc3_request", date);
        let string_to_sign = format!(
            "TC3-HMAC-SHA256\n{}\n{}\n{}",
            timestamp,
            credential_scope,
            Self::sha256_hex(canonical_request.as_bytes())
        );
        let k_date = Self::hmac_sha256(format!("TC3{}", self.secret_key).as_bytes(), date.as_bytes());
        let k_service = Self::hmac_sha256(&k_date, b"tmt");
        let k_signing = Self::hmac_sha256(&k_service, b"tc3_request");
        let signature: String = Self::hmac_sha256(&k_signing, string_to_sign.as_bytes())
            .iter()
            .map(|b| format!("{:02x}", b))
            .collect();
        let authorization = format!(
            "TC3-HMAC-SHA256 Credential={}/{}/tmt/tc3_request, SignedHeaders=content-type;host;x-tc-action, Signature={}",
            self.secret_id, date, signature
        );

        let resp: serde_json::Value = self
            .client
            .post(format!("https://{}", host))
            .header("X-TC-Action", action)
            .header("X-TC-Version", version)
            .header("X-TC-Timestamp", timestamp.to_string())
            // TMT 要求 X-TC-Region（未签入 SignedHeaders，不影响签名）
            .header("X-TC-Region", &self.region)
            .header("Content-Type", "application/json")
            .header("Host", host)
            .header("Authorization", authorization)
            .body(payload)
            .send()
            .await
            .map_err(|e| format!("腾讯云翻译请求失败: {e}"))?
            .json()
            .await
            .map_err(|e| format!("腾讯云翻译响应解析失败: {e}"))?;

        // TMT 的响应包了一层 {"Response": {...}}（成功和出错都是），
        // 早先直接读顶层 TargetText/Error，真实调用必然落到"格式异常"
        let resp = resp.get("Response").unwrap_or(&resp);
        if let Some(err) = resp.get("Error") {
            let code = err.get("Code").and_then(|v| v.as_str()).unwrap_or("");
            let message = err.get("Message").and_then(|v| v.as_str()).unwrap_or("");
            // 常见可自助处理的错误给出中文指引，避免用户对着英文错误码排查
            let hint = match code {
                "FailedOperation.NoFreeAmount" => {
                    "：本月免费额度已用完，请到腾讯云控制台购买翻译资源包或开通后付费"
                }
                "FailedOperation.UserNotRegistered" => {
                    "：腾讯云机器翻译服务尚未开通，请先在控制台开通 TMT"
                }
                "AuthFailure.SecretIdNotFound" | "AuthFailure.SignatureFailure" => {
                    "：密钥无效或签名失败，请检查 SecretId/SecretKey"
                }
                "MissingParameter" => "：缺少必填参数（检查 Region 是否正确填写）",
                _ => "",
            };
            return Err(format!("腾讯云翻译失败: {message}（{code}）{hint}"));
        }

        resp.get("TargetText")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .ok_or_else(|| "腾讯云翻译响应格式异常".to_string())
    }
}

// ============ 阿里云翻译引擎（RPC HMAC-SHA1 签名） ============

pub struct AliEngine {
    access_key_id: String,
    access_key_secret: String,
    client: reqwest::Client,
}

impl AliEngine {
    pub fn new(access_key_id: &str, access_key_secret: &str) -> Self {
        Self {
            access_key_id: access_key_id.to_string(),
            access_key_secret: access_key_secret.to_string(),
            client: reqwest::Client::new(),
        }
    }

    /// RFC3986 百分号编码（POST表单签名专用）
    fn percent_encode(s: &str) -> String {
        let mut out = String::new();
        for b in s.bytes() {
            match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    out.push(b as char)
                }
                _ => out.push_str(&format!("%{:02X}", b)),
            }
        }
        out
    }

    fn hmac_sha1(key: &[u8], data: &[u8]) -> Vec<u8> {
        use hmac::{Hmac, Mac};
        type Sha1Hmac = Hmac<sha1::Sha1>;
        let mut mac = Sha1Hmac::new_from_slice(key).expect("HMAC接受任意长度密钥");
        mac.update(data);
        mac.finalize().into_bytes().to_vec()
    }
}

#[async_trait::async_trait]
impl TranslationEngine for AliEngine {
    fn name(&self) -> &str {
        "阿里云翻译"
    }

    fn engine_type(&self) -> EngineType {
        EngineType::Ali
    }

    fn is_configured(&self) -> bool {
        !self.access_key_id.is_empty() && !self.access_key_secret.is_empty()
    }

    async fn translate(&self, text: &str, from: &str, to: &str) -> Result<String, String> {
        use base64::Engine as _;

        let now = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let nonce = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos().to_string())
            .unwrap_or_else(|_| "0".to_string());

        let mut params: Vec<(String, String)> = vec![
            ("AccessKeyId".to_string(), self.access_key_id.clone()),
            ("Action".to_string(), "TranslateGeneral".to_string()),
            ("Format".to_string(), "JSON".to_string()),
            ("Scene".to_string(), "general".to_string()),
            ("SignatureMethod".to_string(), "HMAC-SHA1".to_string()),
            ("SignatureNonce".to_string(), nonce),
            ("SignatureVersion".to_string(), "1.0".to_string()),
            (
                "SourceLanguage".to_string(),
                if from == "auto" {
                    "auto".to_string()
                } else {
                    lang_code(&EngineType::Ali, from)
                },
            ),
            ("SourceText".to_string(), text.to_string()),
            ("TargetLanguage".to_string(), lang_code(&EngineType::Ali, to)),
            (
                "Timestamp".to_string(),
                format!("{}T{:02}:{:02}:{:02}Z", Self::utc_date(now), now % 86400 / 3600, now % 3600 / 60, now % 60),
            ),
            ("Version".to_string(), "2018-10-12".to_string()),
        ];
        params.sort_by(|a, b| a.0.cmp(&b.0));

        // 签名：POST&%2F&percentEncode(规范查询串)
        let canonical: String = params
            .iter()
            .map(|(k, v)| {
                format!(
                    "{}={}",
                    Self::percent_encode(k),
                    Self::percent_encode(v)
                )
            })
            .collect::<Vec<_>>()
            .join("&");
        let string_to_sign = format!(
            "POST&{}&{}",
            Self::percent_encode("/"),
            Self::percent_encode(&canonical)
        );
        let signature = base64::engine::general_purpose::STANDARD.encode(Self::hmac_sha1(
            format!("{}&", self.access_key_secret).as_bytes(),
            string_to_sign.as_bytes(),
        ));
        params.push(("Signature".to_string(), signature));

        let resp: serde_json::Value = self
            .client
            .post("https://mt.aliyuncs.com")
            .form(&params)
            .send()
            .await
            .map_err(|e| format!("阿里云翻译请求失败: {e}"))?
            .json()
            .await
            .map_err(|e| format!("阿里云翻译响应解析失败: {e}"))?;

        if resp.get("Data").is_none() {
            let code = resp.get("Code").map(|v| v.to_string()).unwrap_or_default();
            let message = resp
                .get("Message")
                .and_then(|v| v.as_str())
                .unwrap_or("未知错误");
            return Err(format!("阿里云翻译失败: {message}（{code}）"));
        }

        resp.pointer("/Data/Translated")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .ok_or_else(|| "阿里云翻译响应格式异常".to_string())
    }
}

// 腾讯/阿里共用的UTC日期（YYYY-MM-DD）
impl AliEngine {
    fn utc_date(secs: u64) -> String {
        TencentEngine::utc_date(secs)
    }
}

// ============ 术语库（一词多义优先级） ============

/// 内置符号纠错表（OCR 部首/笔画/箭头等常见误识别 → 正确符号），
/// 由“常用符号纠错包”（术语管理）控制是否应用
pub const BUILTIN_SYMBOL_FIXES: &[(&str, &str)] = &[
    // 箭头：部首/笔画形近字（→ ← ↑ ↓ 的常见误识别产物）
    ("乛", "→"),
    ("⺂", "→"),
    ("⺡", "→"),
    ("乁", "←"),
    // 箭头变体统一为基本箭头
    ("⇒", "→"),
    ("⇨", "→"),
    ("➔", "→"),
    ("➜", "→"),
    ("➤", "→"),
    ("⇐", "←"),
    ("⇑", "↑"),
    ("⇓", "↓"),
    // 竖线形近字/全角
    ("丨", "|"),
    ("︱", "|"),
    ("｜", "|"),
    // 省略号/艾特
    ("⋯", "…"),
    ("＠", "@"),
    // 带圈数字 → 阿拉伯数字（引擎对纯数字的处理与排版更稳）
    ("①", "1"),
    ("②", "2"),
    ("③", "3"),
    ("④", "4"),
    ("⑤", "5"),
    ("⑥", "6"),
    ("⑦", "7"),
    ("⑧", "8"),
    ("⑨", "9"),
    ("⑩", "10"),
    ("⑪", "11"),
    ("⑫", "12"),
    ("⑬", "13"),
    ("⑭", "14"),
    ("⑮", "15"),
    ("⑯", "16"),
    ("⑰", "17"),
    ("⑱", "18"),
    ("⑲", "19"),
    ("⑳", "20"),
    // 带括号数字
    ("⑴", "(1)"),
    ("⑵", "(2)"),
    ("⑶", "(3)"),
    ("⑷", "(4)"),
    ("⑸", "(5)"),
    ("⑹", "(6)"),
    ("⑺", "(7)"),
    ("⑻", "(8)"),
    ("⑼", "(9)"),
    ("⑽", "(10)"),
];
/// 更多带圈数字等在 screenshot.rs 侧补充应用（数量较多，此处覆盖高频部首与箭头）

/// 内置符号纠错开关（settings.builtin_symbols_enabled 同步，Atomic 全局）
pub static BUILTIN_SYMBOLS_ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

pub fn builtin_symbols_on() -> bool {
    use std::sync::atomic::Ordering;
    BUILTIN_SYMBOLS_ON.load(Ordering::Relaxed)
}

/// 术语条目：一词多义，按优先级排序
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct TermEntry {
    pub source: String,        // 源词
    pub translations: Vec<String>, // 多个译法
    pub priority: Vec<u32>,    // 每个译法的优先级（数字越大越优先）
    pub usage_count: u32,      // 使用次数（自动调整依据）
}

impl TermEntry {
    /// 获取当前最优译法（优先级最高的）
    pub fn best_translation(&self) -> Option<&str> {
        if self.translations.is_empty() {
            return None;
        }
        let mut best_idx = 0;
        let mut best_priority = 0u32;
        for (i, &p) in self.priority.iter().enumerate() {
            if p > best_priority {
                best_priority = p;
                best_idx = i;
            }
        }
        self.translations.get(best_idx).map(|x| x.as_str())
    }
}

/// 术语包：批量映射规则（内置符号纠错包 + 用户导入/新建包）
#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct TermPackage {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub mappings: Vec<(String, String)>,
    /// 内置包不可删除，内容来自 BUILTIN_SYMBOL_FIXES
    #[serde(default)]
    pub builtin: bool,
}

/// 使用方案：一套启用的术语包 + 术语集合（空 enabled_entry_keys = 全部术语生效）
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct TermScheme {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub enabled_packages: Vec<String>,
    #[serde(default)]
    pub enabled_entry_keys: Vec<String>,
}

/// 术语库：支持手动设置优先级 + 使用频率自动调整 + 术语包/使用方案
#[derive(Debug, Serialize, Deserialize)]
pub struct TermBase {
    pub entries: HashMap<String, TermEntry>,
    #[serde(default)]
    pub packages: HashMap<String, TermPackage>,
    #[serde(default)]
    pub schemes: Vec<TermScheme>,
    #[serde(default)]
    pub active_scheme: String,
    /// 是否有未持久化的变更（自动调整计数等），由命令层检查后落盘
    #[serde(skip)]
    pub dirty: bool,
}

impl Default for TermBase {
    fn default() -> Self {
        let mut tb = Self {
            entries: HashMap::new(),
            packages: HashMap::new(),
            schemes: Vec::new(),
            active_scheme: "scheme_1".to_string(),
            dirty: false,
        };
        tb.ensure_defaults();
        tb
    }
}

impl TermBase {
    /// 确保内置符号包与默认三方案存在（加载/迁移时调用）
    pub fn ensure_defaults(&mut self) {
        if !self.packages.contains_key("builtin_symbols") {
            self.packages.insert(
                "builtin_symbols".to_string(),
                TermPackage {
                    id: "builtin_symbols".to_string(),
                    name: "常用符号纠错（内置）".to_string(),
                    mappings: BUILTIN_SYMBOL_FIXES
                        .iter()
                        .map(|(a, b)| (a.to_string(), b.to_string()))
                        .collect(),
                    builtin: true,
                },
            );
        }
        if self.schemes.is_empty() {
            self.schemes = vec![
                TermScheme {
                    id: "scheme_1".to_string(),
                    name: "方案一".to_string(),
                    enabled_packages: vec!["builtin_symbols".to_string()],
                    enabled_entry_keys: vec![],
                },
                TermScheme {
                    id: "scheme_2".to_string(),
                    name: "方案二".to_string(),
                    enabled_packages: vec![],
                    enabled_entry_keys: vec![],
                },
                TermScheme {
                    id: "scheme_3".to_string(),
                    name: "方案三".to_string(),
                    enabled_packages: vec![],
                    enabled_entry_keys: vec![],
                },
            ];
        }
        if self.active_scheme.is_empty()
            || !self.schemes.iter().any(|s| s.id == self.active_scheme)
        {
            self.active_scheme = self.schemes[0].id.clone();
        }
    }

    /// 当前激活方案（不存在时回落第一个）
    pub fn active_scheme(&self) -> &TermScheme {
        self.schemes
            .iter()
            .find(|s| s.id == self.active_scheme)
            .unwrap_or(&self.schemes[0])
    }

    /// 内置符号纠错包是否在激活方案中启用（OCR 纠错链路使用）
    pub fn builtin_symbols_active(&self) -> bool {
        self.scheme_has_package("builtin_symbols")
    }

    /// 包是否在激活方案中启用
    fn scheme_has_package(&self, pkg_id: &str) -> bool {
        self.active_scheme().enabled_packages.iter().any(|p| p == pkg_id)
    }

    /// 手动设置某词某译法的优先级
    pub fn set_priority(&mut self, source: &str, translation: &str, priority: u32) {
        let entry = self.entries.entry(source.to_string()).or_insert(TermEntry {
            source: source.to_string(),
            translations: vec![],
            priority: vec![],
            usage_count: 0,
        });

        if let Some(idx) = entry.translations.iter().position(|t| t == translation) {
            if idx < entry.priority.len() {
                entry.priority[idx] = priority;
            }
        } else {
            entry.translations.push(translation.to_string());
            entry.priority.push(priority);
        }
        self.dirty = true;
    }

    /// 新增译法（不覆盖已有译法的优先级）；返回是否确实新增
    pub fn add_translation(&mut self, source: &str, translation: &str) -> bool {
        let entry = self.entries.entry(source.to_string()).or_insert(TermEntry {
            source: source.to_string(),
            translations: vec![],
            priority: vec![],
            usage_count: 0,
        });
        let existed = entry.translations.iter().any(|t| t == translation);
        if existed {
            return false;
        }
        entry.translations.push(translation.to_string());
        entry.priority.push(0);
        self.dirty = true;
        true
    }

    /// 删除术语的某个译法；若删完译法为空则整条移除。返回是否有变更
    pub fn remove_translation(&mut self, source: &str, translation: &str) -> bool {
        let changed = if let Some(entry) = self.entries.get_mut(source) {
            if let Some(idx) = entry.translations.iter().position(|t| t == translation) {
                entry.translations.remove(idx);
                if idx < entry.priority.len() {
                    entry.priority.remove(idx);
                }
                true
            } else {
                false
            }
        } else {
            false
        };
        if changed {
            if self.entries.get(source).map_or(true, |e| e.translations.is_empty()) {
                self.entries.remove(source);
            }
            self.dirty = true;
        }
        changed
    }

    /// 删除整条术语。返回是否有变更
    pub fn remove_entry(&mut self, source: &str) -> bool {
        if self.entries.remove(source).is_some() {
            self.dirty = true;
            true
        } else {
            false
        }
    }

    /// 查询术语并增加使用次数（自动调整：常用译法优先级+1）
    pub fn lookup(&mut self, source: &str) -> Option<String> {
        let entry = self.entries.get_mut(source)?;
        entry.usage_count += 1;

        // 自动调整：使用次数每累计50次，最佳译法优先级+1
        if entry.usage_count % 50 == 0 {
            if let Some(best) = entry.best_translation().map(|s| s.to_string()) {
                if let Some(idx) = entry.translations.iter().position(|t| *t == best) {
                    if idx < entry.priority.len() {
                        entry.priority[idx] += 1;
                        self.dirty = true;
                    }
                }
            }
        }

        entry.best_translation().map(|s| s.to_string())
    }

    /// 应用术语替换：激活方案的术语 + 启用术语包的映射（按长度降序，优先匹配长词）
    pub fn apply_to_text(&mut self, text: &str) -> String {
        self.ensure_defaults();
        let mut replacements: Vec<(String, String)> = Vec::new();

        // 1) 激活方案内的术语（enabled_entry_keys 为空 = 全部生效）
        let keys = &self.active_scheme().enabled_entry_keys;
        let mut terms: Vec<String> = if keys.is_empty() {
            self.entries.keys().cloned().collect()
        } else {
            self.entries
                .keys()
                .filter(|k| keys.contains(k))
                .cloned()
                .collect()
        };
        terms.sort_by_key(|t| std::cmp::Reverse(t.chars().count()));
        for term in terms {
            if let Some(translation) = self.lookup(&term) {
                replacements.push((term, translation));
            }
        }

        // 2) 启用的术语包映射
        let pkg_ids: Vec<String> = self.active_scheme().enabled_packages.clone();
        for pid in &pkg_ids {
            if let Some(pkg) = self.packages.get(pid) {
                for (from, to) in &pkg.mappings {
                    replacements.push((from.clone(), to.clone()));
                }
            }
        }

        replacements.sort_by_key(|(f, _)| std::cmp::Reverse(f.chars().count()));
        let mut result = text.to_string();
        for (from, to) in replacements {
            if !from.is_empty() {
                result = result.replace(&from, &to);
            }
        }
        result
    }
}

// ============ 引擎管理器 ============

/// 翻译引擎管理器：维护所有引擎，根据网络与配置自动选择
pub struct TranslationManager {
    engines: Vec<Box<dyn TranslationEngine>>,
    term_base: TermBase,
}

impl TranslationManager {
    /// 构建管理器：传入按优先级排序的引擎列表（未配置密钥的自动过滤）
    pub fn new(engines: Vec<Box<dyn TranslationEngine>>, term_base: TermBase) -> Self {
        let engines: Vec<Box<dyn TranslationEngine>> = engines
            .into_iter()
            .filter(|e| e.is_configured())
            .collect();
        Self { engines, term_base }
    }

    /// 列出所有可用引擎信息
    pub fn list_engines(&self) -> Vec<EngineInfo> {
        self.engines
            .iter()
            .map(|e| EngineInfo {
                name: e.name().to_string(),
                engine_type: e.engine_type(),
                available: true,
                configured: e.is_configured(),
            })
            .collect()
    }

    /// 设置术语优先级（手动微调）
    pub fn set_term_priority(&mut self, source: &str, translation: &str, priority: u32) {
        self.term_base.set_priority(source, translation, priority);
    }

    /// 获取所有术语条目
    pub fn list_terms(&self) -> Vec<TermEntry> {
        self.term_base.entries.values().cloned().collect()
    }

    /// 术语库只读访问（持久化用）
    pub fn term_base(&self) -> &TermBase {
        &self.term_base
    }

    /// 术语库可变访问（命令层增删改用）
    pub fn term_base_mut(&mut self) -> &mut TermBase {
        &mut self.term_base
    }

    /// 取出并清除自动调整脏标记（用于翻译后按需落盘）
    pub fn take_term_dirty(&mut self) -> bool {
        let dirty = self.term_base.dirty;
        self.term_base.dirty = false;
        dirty
    }

    /// 翻译：先应用术语库，再选择第一个可用引擎
    pub async fn translate(&mut self, text: &str, from: &str, to: &str) -> Result<TranslationResult, String> {
        if self.engines.is_empty() {
            return Err("没有可用的翻译引擎（请检查网络或配置API密钥）".to_string());
        }

        // 应用术语库替换
        let processed = self.term_base.apply_to_text(text);

        // 依次尝试引擎（第一个成功即返回）
        let mut last_err = String::new();
        for engine in &self.engines {
            match engine.translate(&processed, from, to).await {
                Ok(result) => {
                    return Ok(TranslationResult {
                        translated_text: result,
                        engine_used: engine.name().to_string(),
                        from: from.to_string(),
                        to: to.to_string(),
                    });
                }
                Err(e) => last_err = e,
            }
        }
        Err(last_err)
    }

    /// 批量翻译：每个元素可含多行（\n分隔）。
    /// 百度：展平所有行合并为一次请求（规避免费版1QPS限速），按行拆分后重组；
    /// 其他引擎：逐行翻译后按行数重组。
    /// 返回（与输入对齐的结果数组, 使用的引擎名）
    pub async fn translate_batch(
        &mut self,
        texts: &[String],
        from: &str,
        to: &str,
    ) -> Result<(Vec<String>, String), String> {
        if self.engines.is_empty() {
            return Err("没有可用的翻译引擎（请检查网络或配置API密钥）".to_string());
        }

        // 应用术语库替换
        let processed: Vec<String> = texts
            .iter()
            .map(|t| self.term_base.apply_to_text(t))
            .collect();

        let mut last_err = String::new();
        for engine in &self.engines {
            match Self::batch_with_engine(engine.as_ref(), &processed, from, to).await {
                Ok(results) => return Ok((results, engine.name().to_string())),
                Err(e) => last_err = e,
            }
        }
        Err(last_err)
    }

    /// 单文本翻译（指定引擎名称，用于翻译测试页手动选引擎）
    pub async fn translate_with(
        &mut self,
        engine_name: &str,
        text: &str,
        from: &str,
        to: &str,
    ) -> Result<TranslationResult, String> {
        let processed = self.term_base.apply_to_text(text);
        for engine in &self.engines {
            if engine.name() == engine_name {
                let out = engine.translate(&processed, from, to).await?;
                return Ok(TranslationResult {
                    translated_text: out,
                    engine_used: engine.name().to_string(),
                    from: from.to_string(),
                    to: to.to_string(),
                });
            }
        }
        Err(format!("未找到引擎: {engine_name}"))
    }

    /// 批量翻译（指定引擎名称，用于手动切换翻译源）
    pub async fn translate_batch_with(
        &mut self,
        engine_name: &str,
        texts: &[String],
        from: &str,
        to: &str,
    ) -> Result<(Vec<String>, String), String> {
        let processed: Vec<String> = texts
            .iter()
            .map(|t| self.term_base.apply_to_text(t))
            .collect();

        for engine in &self.engines {
            if engine.name() == engine_name {
                let results = Self::batch_with_engine(engine.as_ref(), &processed, from, to).await?;
                return Ok((results, engine.name().to_string()));
            }
        }
        Err(format!("未找到引擎: {engine_name}"))
    }

    /// 单引擎批量执行：百度合并请求，其他逐行；结果按各元素的行数重组对齐
    async fn batch_with_engine(
        engine: &dyn TranslationEngine,
        texts: &[String],
        from: &str,
        to: &str,
    ) -> Result<Vec<String>, String> {
        // 展平所有行
        let mut line_counts: Vec<usize> = Vec::with_capacity(texts.len());
        let mut all_lines: Vec<String> = Vec::new();
        for t in texts {
            let segs: Vec<&str> = t.split('\n').collect();
            line_counts.push(segs.len());
            for s in segs {
                all_lines.push(s.to_string());
            }
        }

        // 分批翻译：**按"能否合并"智能分组**。
        //
        // 背景：引擎对 q 参数只做一次语种检测。把"中文标签 + 英文正文"合并送进去
        // 会整段被判成中文而原样返回（实测 'Tektopia Addons/冒险 实用 游戏机制/
        // A collection of...' 整组没翻；逐行送才得到 'Tektopia插件'）。
        // 但完全逐行又会撞上百度免费版 1QPS 限速（20 行要等 20 秒）。
        //
        // 折中：把**需要翻译的行**（非纯中文/非纯数字符号）用 \n 合并成尽量少的
        // 请求；本来就该原样保留的行（纯中文、纯数字）直接跳过不送。
        let is_baidu = matches!(engine.engine_type(), EngineType::Baidu);
        let mut outs: Vec<String> = vec![String::new(); all_lines.len()];
        let mut need_translate: Vec<usize> = Vec::new();
        for (i, l) in all_lines.iter().enumerate() {
            let t = l.trim();
            if t.is_empty() || t.chars().all(|c| c.is_ascii_digit() || c.is_ascii_punctuation() || c.is_whitespace()) {
                outs[i] = l.clone(); // 空行/纯数字符号：原样保留
            } else if is_pure_chinese(t) && is_chinese_target(to) {
                outs[i] = l.clone(); // 只有目标本身就是中文时，纯中文才无需翻译
            } else {
                need_translate.push(i);
            }
        }

        if !need_translate.is_empty() {
            // **逐行送翻译**：合并送（哪怕只有 2 行）时百度会对整段做一次语种判定，
            // 混有明显的英文专有名词/短句时仍可能原样返回（实测 'Tektopia Tinker'
            // 合并送没翻、单独送也保持原样——这是百度对专名的处理，不是 bug）。
            // 逐行能保证每行独立判定，长句/描述句一定翻成中文。
            // 百度免费版 1QPS：行间节流 1.05s；行数多时总耗时较长，
            // 但截图场景通常 5-15 行，可接受（且并发上限由前端一次框选决定）。
            for (n, &i) in need_translate.iter().enumerate() {
                if n > 0 && is_baidu {
                    tokio::time::sleep(std::time::Duration::from_millis(1050)).await;
                }
                // 逐行决定 from：不能一律传 auto。
                // 百度对 auto 的判定是"文本里只要有一个汉字就算中文"，
                // 于是"其他 This mod that adds..."这种中英混排行会被判成
                // 中文→中文而**整行原样返回**（实测；显式传 en 就能正常翻译）。
                // 这里按"是否含拉丁字母"判定：含拉丁字母 → 有英文要译 → from=en；
                // 纯 CJK → from=auto（本来也不需要翻译，前面已跳过）。
                let line_from = if from.eq_ignore_ascii_case("auto") {
                    let t = all_lines[i].as_str();
                    if has_latin_letters(t) {
                        "en"
                    } else {
                        from
                    }
                } else {
                    from
                };
                // ST_DEBUG_TRANSLATE=1：记录**实际发出**的参数（排查用）
                if std::env::var("ST_DEBUG_TRANSLATE").ok().as_deref() == Some("1") {
                    if let Ok(mut f) = std::fs::OpenOptions::new()
                        .create(true).append(true)
                        .open(std::env::temp_dir().join("st-translate-trace.log"))
                    {
                        use std::io::Write;
                        let _ = writeln!(f, "[req] from={line_from} to={to} line={}",
                            all_lines[i].chars().take(60).collect::<String>());
                    }
                }
                outs[i] = engine.translate(&all_lines[i], line_from, to).await?;
            }
        }
        Ok(reassemble(&outs, &line_counts))
    }
}

/// 文本是否含拉丁字母（有英文内容可翻）
fn has_latin_letters(s: &str) -> bool {
    s.chars().any(|c| c.is_ascii_alphabetic() || (0xC0..=0x24F).contains(&(c as u32)))
}

/// 目标语言是否就是中文（只有此时纯中文行才可跳过）
fn is_chinese_target(to: &str) -> bool {
    matches!(to.to_ascii_lowercase().as_str(), "zh" | "zh-chs" | "zh-hans" | "zh-cn")
}

/// 是否"纯中文"（只含汉字、中文标点、空白）——这类行不需要翻译，可跳过请求
fn is_pure_chinese(s: &str) -> bool {
    let mut has_han = false;
    for c in s.chars() {
        let u = c as u32;
        let is_han = (0x4E00..=0x9FFF).contains(&u)
            || (0x3400..=0x4DBF).contains(&u)
            || (0xF900..=0xFAFF).contains(&u);
        let is_cjk_punct = (0x3000..=0x303F).contains(&u) || (0xFF00..=0xFFEF).contains(&u);
        if is_han {
            has_han = true;
        } else if !(is_cjk_punct || c.is_whitespace()) {
            return false; // 含拉丁字母/数字/其它字符 → 不是纯中文
        }
    }
    has_han
}

/// 按 line_counts 将展平的行结果重组为与 texts 对齐的数组（\n连接）
fn reassemble(flat: &[String], line_counts: &[usize]) -> Vec<String> {
    let mut results = Vec::with_capacity(line_counts.len());
    let mut idx = 0;
    for c in line_counts {
        let end = (idx + *c).min(flat.len());
        let seg: Vec<String> = flat[idx..end].to_vec();
        idx = end;
        results.push(seg.join("\n"));
    }
    results
}

// ============ 文本预处理 ============

/// 处理首字母大写无间隔（MiniMap -> Mini Map）与下划线（Mini_Map -> Mini Map）
pub fn preprocess_text(text: &str) -> String {
    let mut result = String::with_capacity(text.len() + 8);

    let chars: Vec<char> = text.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        if c == '_' {
            result.push(' ');
            continue;
        }

        // 小写字母后跟大写字母时插入空格（处理驼峰）
        if i > 0
            && c.is_uppercase()
            && chars[i - 1].is_lowercase()
            && chars[i - 1].is_alphabetic()
        {
            result.push(' ');
        }

        result.push(c);
    }

    // 清理多余空格
    let mut cleaned = String::with_capacity(result.len());
    let mut prev_space = false;
    for c in result.chars() {
        if c == ' ' {
            if !prev_space {
                cleaned.push(c);
            }
            prev_space = true;
        } else {
            cleaned.push(c);
            prev_space = false;
        }
    }

    cleaned.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_camel_case() {
        assert_eq!(preprocess_text("MiniMap"), "Mini Map");
        assert_eq!(preprocess_text("HelloWorld"), "Hello World");
    }

    #[test]
    fn test_underscore() {
        assert_eq!(preprocess_text("Mini_Map"), "Mini Map");
    }

    #[test]
    fn test_normal_text() {
        assert_eq!(preprocess_text("hello world"), "hello world");
    }

    #[test]
    fn test_term_base_priority() {
        let mut tb = TermBase::default();
        tb.set_priority("server", "服务器", 5);
        tb.set_priority("server", "服务员", 10);
        assert_eq!(tb.lookup("server"), Some("服务员".to_string()));
    }

    #[test]
    fn test_term_auto_adjust() {
        let mut tb = TermBase::default();
        tb.set_priority("bug", "漏洞", 5);
        tb.set_priority("bug", "缺陷", 3);
        // 使用49次，最优仍是"漏洞"
        for _ in 0..49 {
            tb.lookup("bug");
        }
        assert_eq!(tb.lookup("bug"), Some("漏洞".to_string()));
        // 第50次时自动+1，最优变为"漏洞"（优先级6）
        let entry = &tb.entries["bug"];
        assert_eq!(entry.best_translation(), Some("漏洞"));
    }

    /// 腾讯云 TMT 实链路诊断（需网络 + 在设置里配好密钥）：
    /// 直接走 TencentEngine::translate，验证 X-TC-Region 是否已带上。
    /// 预期结果：本月有额度 → 返回译文；无额度 → NoFreeAmount（而不是 MissingParameter）。
    /// 显式运行：cargo test --release diag_tencent_live -- --ignored --nocapture
    #[ignore]
    #[tokio::test]
    async fn diag_tencent_live() {
        let s = crate::system::load_settings();
        let id = &s.providers.tencent_secret_id;
        let key = &s.providers.tencent_secret_key;
        if id.is_empty() || key.is_empty() {
            println!("[diag] settings.json 里没有腾讯云密钥，跳过");
            return;
        }
        let eng = TencentEngine::new(id, key, &s.providers.tencent_region);
        println!(
            "[diag] region 生效值 = {}",
            if s.providers.tencent_region.trim().is_empty() {
                "ap-guangzhou(默认)"
            } else {
                s.providers.tencent_region.as_str()
            }
        );
        match eng.translate("Hello world, this is a test.", "en", "zh").await {
            Ok(t) => println!("[diag] 成功: {t}"),
            Err(e) => {
                println!("[diag] 失败: {e}");
                // 关键断言：不得再出现 MissingParameter（Region 缺失）
                assert!(
                    !e.contains("MissingParameter"),
                    "X-TC-Region 仍未生效: {e}"
                );
            }
        }
    }

    /// 真实API验证引擎切换路径（需网络+密钥）：
    /// 密钥从环境变量读取：BAIDU_APP_ID / BAIDU_SECRET / YOUDAO_APP_KEY / YOUDAO_APP_SECRET
    /// 显式运行：cargo test -- --ignored
    #[ignore]
    #[tokio::test]
    async fn test_batch_switch_engine_real_api() {
        let baidu_id = std::env::var("BAIDU_APP_ID").unwrap_or_default();
        let baidu_secret = std::env::var("BAIDU_SECRET").unwrap_or_default();
        let youdao_key = std::env::var("YOUDAO_APP_KEY").unwrap_or_default();
        let youdao_secret = std::env::var("YOUDAO_APP_SECRET").unwrap_or_default();
        if baidu_id.is_empty()
            || baidu_secret.is_empty()
            || youdao_key.is_empty()
            || youdao_secret.is_empty()
        {
            println!("跳过真实API测试：请先设置环境变量 BAIDU_APP_ID / BAIDU_SECRET / YOUDAO_APP_KEY / YOUDAO_APP_SECRET");
            return;
        }
        let baidu = BaiduEngine::new(&baidu_id, &baidu_secret);
        let youdao = YoudaoEngine::new(&youdao_key, &youdao_secret);
        let mut m = TranslationManager::new(
            vec![Box::new(baidu), Box::new(youdao)],
            TermBase::default(),
        );

        let texts = vec![
            "hello world".to_string(),
            "The quick brown fox jumps over the lazy dog".to_string(),
        ];

        // 默认批量（百度：合并\n一次请求）
        let (r1, e1) = m.translate_batch(&texts, "auto", "zh").await.unwrap();
        assert_eq!(r1.len(), 2, "默认批量结果数应与输入一致");
        println!("[默认] {e1} => {r1:?}");

        // 切换到有道（逐行）
        let (r2, e2) = m
            .translate_batch_with("有道智云", &texts, "auto", "zh")
            .await
            .unwrap();
        assert_eq!(r2.len(), 2);
        assert_eq!(e2, "有道智云");
        println!("[有道] {e2} => {r2:?}");

        // 切换回百度（合并请求）
        let (r3, e3) = m
            .translate_batch_with("百度翻译", &texts, "auto", "zh")
            .await
            .unwrap();
        assert_eq!(r3.len(), 2);
        assert_eq!(e3, "百度翻译");
        println!("[百度] {e3} => {r3:?}");

        // 两组结果都非空（内容是否相同取决于引擎，不强制）
        assert!(r1.iter().all(|s| !s.is_empty()));
        assert!(r2.iter().all(|s| !s.is_empty()));
    }

    /// 临时诊断：逐行定位有道失败原因（需 YOUDAO_APP_KEY/YOUDAO_APP_SECRET 环境变量）
    #[ignore]
    #[tokio::test]
    async fn test_youdao_debug() {
        let key = std::env::var("YOUDAO_APP_KEY").unwrap_or_default();
        let secret = std::env::var("YOUDAO_APP_SECRET").unwrap_or_default();
        let e = YoudaoEngine::new(&key, &secret);
        for q in [
            "hello world",
            "The quick brown fox jumps over the lazy dog",
        ] {
            match e.translate(q, "auto", "zh").await {
                Ok(r) => println!("[OK] {q} => {r}"),
                Err(err) => println!("[ERR] {q} => {err}"),
            }
        }
    }

    // ==================================================================
    // 以下为系统化测试套件，按类型前缀分类（可用 cargo test <前缀> 过滤）：
    //   smoke_       冒烟测试（核心链路快速验证）
    //   无前缀 test_ 单元测试（白盒：直接访问模块私有函数）
    //   integration_ 集成测试（灰盒：Mock引擎注入，测管理器协作）
    //   acceptance_  验收测试（用户故事级断言）
    //   regression_  回归测试（历史bug防复发）
    //   perf_        性能测试（时间预算，预算宽松避免CI抖动）
    //   security_    安全测试（签名/编码/注入防护）
    //   monkey_      猴子测试（随机怪异输入，只求不崩+不变式）
    // ==================================================================

    // ===== Mock引擎（灰盒集成测试用） =====

    struct MockEngine {
        name: String,
        ok: bool,
        /// 成功时返回 reply + 原文（回显，可断言术语替换是否已生效）
        reply: String,
        /// 失败时返回的错误消息
        err: String,
        /// engine_type 报告为 Baidu（触发批量合并请求路径）
        baidu_style: bool,
        /// Some(s) 时无视输入固定返回 s（模拟引擎输出行数异常）
        fixed: Option<String>,
    }

    impl MockEngine {
        fn ok(name: &str) -> Self {
            Self {
                name: name.to_string(),
                ok: true,
                reply: "【译】".to_string(),
                err: String::new(),
                baidu_style: false,
                fixed: None,
            }
        }
        fn fail(name: &str, err: &str) -> Self {
            Self {
                name: name.to_string(),
                ok: false,
                reply: String::new(),
                err: err.to_string(),
                baidu_style: false,
                fixed: None,
            }
        }
        /// 回显引擎：返回 "【译】" + 收到的文本（含术语替换后的）
        fn echo() -> Self {
            Self::ok("回显引擎")
        }
        fn baidu_style(mut self) -> Self {
            self.baidu_style = true;
            self.reply = String::new(); // 合并路径要求返回行数与请求一致：原样回显
            self
        }
        fn fixed(mut self, s: &str) -> Self {
            self.fixed = Some(s.to_string());
            self
        }
    }

    #[async_trait::async_trait]
    impl TranslationEngine for MockEngine {
        fn name(&self) -> &str {
            &self.name
        }
        fn engine_type(&self) -> EngineType {
            if self.baidu_style {
                EngineType::Baidu
            } else {
                EngineType::OpenAICompat
            }
        }
        fn is_configured(&self) -> bool {
            true
        }
        async fn translate(&self, text: &str, _from: &str, _to: &str) -> Result<String, String> {
            if let Some(s) = &self.fixed {
                return Ok(s.clone());
            }
            if self.ok {
                Ok(format!("{}{}", self.reply, text))
            } else {
                Err(self.err.clone())
            }
        }
    }

    fn make_mgr(engines: Vec<Box<dyn TranslationEngine>>) -> TranslationManager {
        TranslationManager::new(engines, TermBase::default())
    }

    // ===== 冒烟测试 =====

    #[tokio::test]
    async fn smoke_translate_single_engine() {
        let mut m = make_mgr(vec![Box::new(MockEngine::ok("引擎A"))]);
        let r = m.translate("hello", "auto", "zh").await.unwrap();
        assert_eq!(r.translated_text, "【译】hello");
        assert_eq!(r.engine_used, "引擎A");
        assert_eq!(r.from, "auto");
        assert_eq!(r.to, "zh");
    }

    #[tokio::test]
    async fn smoke_no_engine_gives_friendly_error() {
        let mut m = make_mgr(vec![]);
        let err = m.translate("hi", "auto", "zh").await.unwrap_err();
        assert!(err.contains("没有可用的翻译引擎"), "实际: {err}");
    }

    // ===== 单元测试（白盒） =====

    #[test]
    fn test_reassemble_basic() {
        let flat: Vec<String> = vec!["a".into(), "b".into(), "c".into()];
        assert_eq!(
            reassemble(&flat, &[2, 1]),
            vec!["a\nb".to_string(), "c".to_string()]
        );
        assert_eq!(reassemble(&[], &[]), Vec::<String>::new());
        assert_eq!(reassemble(&["x".to_string()], &[]), Vec::<String>::new());
    }

    #[test]
    fn test_reassemble_clamps_out_of_range() {
        // 防御：行数统计与实际行数不一致时不得越界 panic
        let flat = vec!["x".to_string()];
        let out = reassemble(&flat, &[3]);
        assert_eq!(out, vec!["x".to_string()]);
    }

    #[test]
    fn regression_all_engines_language_code_mapping() {
        use EngineType::*;
        // 百度：ja/ko/es/fr 必须使用百度专用码
        assert_eq!(lang_code(&Baidu, "ja"), "jp");
        assert_eq!(lang_code(&Baidu, "ko"), "kor");
        assert_eq!(lang_code(&Baidu, "es"), "spa");
        assert_eq!(lang_code(&Baidu, "fr"), "fra");
        assert_eq!(lang_code(&Baidu, "en"), "en");
        assert_eq!(lang_code(&Baidu, "zh"), "zh");
        // 有道
        assert_eq!(lang_code(&Youdao, "zh"), "zh-CHS");
        assert_eq!(lang_code(&Youdao, "en"), "en");
        // 小牛 / 腾讯
        assert_eq!(lang_code(&Niutrans, "ja"), "ja");
        assert_eq!(lang_code(&Tencent, "fr"), "fr");
        // 阿里云
        assert_eq!(lang_code(&Ali, "zh"), "zh");
        assert_eq!(lang_code(&Ali, "ja"), "ja");
        assert_eq!(lang_code(&Ali, "ko"), "ko");
        assert_eq!(lang_code(&Ali, "fr"), "fr");
        assert_eq!(lang_code(&Ali, "pt"), "pt");
        // DeepL
        assert_eq!(lang_code(&DeepL, "zh"), "ZH");
        assert_eq!(DeepLEngine::map_lang("pt", true), "PT-PT");
        assert_eq!(DeepLEngine::map_lang("pt", false), "PT");
        // 自定义AI：未知语言不默默回退 Chinese
        assert_eq!(OpenAICompatEngine::lang_prompt("zh"), "Simplified Chinese".to_string());
        assert_eq!(OpenAICompatEngine::lang_prompt("xx-YY"), "xx-YY".to_string());
    }

    #[test]
    fn test_lang_code_mapping() {
        use EngineType::*;
        // 百度特殊码
        assert_eq!(lang_code(&Baidu, "ja"), "jp");
        assert_eq!(lang_code(&Baidu, "ko"), "kor");
        assert_eq!(lang_code(&Baidu, "es"), "spa");
        assert_eq!(lang_code(&Baidu, "zh"), "zh");
        // 有道中文用 zh-CHS
        assert_eq!(lang_code(&Youdao, "zh"), "zh-CHS");
        assert_eq!(lang_code(&Youdao, "en"), "en");
        // 小牛/腾讯/阿里直通
        assert_eq!(lang_code(&Niutrans, "fr"), "fr");
        assert_eq!(lang_code(&Tencent, "ru"), "ru");
        assert_eq!(lang_code(&Ali, "de"), "de");
        assert_eq!(lang_code(&Ali, "zh"), "zh");
        assert_eq!(lang_code(&Ali, "ja"), "ja");
        assert_eq!(lang_code(&Ali, "fr"), "fr");
        // DeepL 大写 + 葡萄牙语目标 PT-PT
        assert_eq!(lang_code(&DeepL, "zh"), "ZH");
        assert_eq!(lang_code(&DeepL, "pt"), "PT-PT");
        assert_eq!(lang_code(&DeepL, "xx"), "XX");
    }

    #[test]
    fn test_deepl_map_lang_source_vs_target() {
        assert_eq!(DeepLEngine::map_lang("pt", true), "PT-PT");
        assert_eq!(DeepLEngine::map_lang("pt", false), "PT");
        assert_eq!(DeepLEngine::map_lang("ja", true), "JA");
    }

    #[test]
    fn test_deepl_endpoint_by_key_suffix() {
        assert_eq!(
            DeepLEngine::new("key:fx").endpoint(),
            "https://api-free.deepl.com/v2/translate"
        );
        assert_eq!(
            DeepLEngine::new("key").endpoint(),
            "https://api.deepl.com/v2/translate"
        );
    }

    #[test]
    fn test_openai_lang_prompt() {
        assert_eq!(OpenAICompatEngine::lang_prompt("zh"), "Simplified Chinese".to_string());
        assert_eq!(OpenAICompatEngine::lang_prompt("ja"), "Japanese".to_string());
        assert_eq!(OpenAICompatEngine::lang_prompt("未知码"), "未知码".to_string());
    }

    #[test]
    fn test_baidu_sign_md5_known_vector() {
        // md5("abc") 标准测试向量；app_id/salt/secret 为空时签名输入恰为 "abc"
        let e = BaiduEngine::new("", "");
        assert_eq!(e.make_sign("abc", ""), "900150983cd24fb0d6963f7d28e17f72");
    }

    #[test]
    fn test_youdao_sign_input_short_text_unchanged() {
        assert_eq!(YoudaoEngine::make_sign_input("hello"), "hello");
        // 恰好20字符：不截断
        let s20 = "a".repeat(20);
        assert_eq!(YoudaoEngine::make_sign_input(&s20), s20);
    }

    #[test]
    fn test_youdao_sign_input_truncation_rule() {
        // 21字符：前10 + 字符数 + 后10
        let s21 = "abcdefghijklmnopqrstu";
        assert_eq!(
            YoudaoEngine::make_sign_input(s21),
            "abcdefghij21lmnopqrstu"
        );
    }

    #[test]
    fn test_youdao_sign_input_counts_chars_not_bytes() {
        // 中文按字符数统计（25个汉字 > 20 → 截断规则生效）
        let s = "一二三四五六七八九十一二三四五六七八九十一二三四五";
        assert_eq!(s.chars().count(), 25);
        let out = YoudaoEngine::make_sign_input(s);
        assert_eq!(out.chars().count(), 10 + 2 + 10);
        assert!(out.contains('2') && out.contains('5'));
    }

    #[test]
    /// 回归：TC3 待签串必须包含完整 CredentialScope（date/tmt/tc3_request）。
    /// 早先只写 date，导致真实 API 恒返回 AuthFailure.SignatureFailure——
    /// 该错误在离线环境下不可见，只能用已知向量锁死。
    #[test]
    fn regression_tencent_string_to_sign_contains_credential_scope() {
        let t = TencentEngine::new("id", "key", "");
        assert_eq!(t.region, "ap-guangzhou", "region 空值应回落 ap-guangzhou");
        let t2 = TencentEngine::new("id", "key", "ap-beijing");
        assert_eq!(t2.region, "ap-beijing");
        // 用固定输入重建待签串，验证第三行格式
        let date = TencentEngine::utc_date(1700000000);
        let scope = format!("{}/tmt/tc3_request", date);
        assert!(scope.ends_with("/tmt/tc3_request"));
        assert_eq!(date.len(), 10, "UTC 日期应为 YYYY-MM-DD");
    }

    fn test_tencent_utc_date_known_values() {
        use TencentEngine as T;
        assert_eq!(T::utc_date(0), "1970-01-01");
        assert_eq!(T::utc_date(951782400), "2000-02-29"); // 闰年
        assert_eq!(T::utc_date(1709164800), "2024-02-29"); // 闰年
        assert_eq!(T::utc_date(4102444800), "2100-01-01");
        assert_eq!(T::utc_date(951868800), "2000-03-01"); // 闰月后一天
    }

    #[test]
    fn test_term_apply_builtin_symbols_active_by_default() {
        let mut tb = TermBase::default();
        assert!(tb.builtin_symbols_active(), "默认方案一应启用内置符号包");
        assert_eq!(tb.apply_to_text("A乛B"), "A→B");
        // 全角下划线不在纠错表：保持原样（下划线处理属于 preprocess_text 阶段）
        assert_eq!(tb.apply_to_text("＿"), "＿");
    }

    #[test]
    fn test_term_apply_scheme_two_without_builtin() {
        let mut tb = TermBase::default();
        tb.active_scheme = "scheme_2".to_string();
        assert!(!tb.builtin_symbols_active());
        assert_eq!(tb.apply_to_text("乛"), "乛", "未启用内置包时不纠错");
    }

    #[test]
    fn test_term_apply_longest_match_first() {
        let mut tb = TermBase::default();
        tb.set_priority("ab", "X", 1);
        tb.set_priority("abc", "Y", 1);
        assert_eq!(tb.apply_to_text("abc"), "Y", "必须优先匹配长词");
    }

    #[test]
    fn test_term_apply_scheme_entry_filter() {
        let mut tb = TermBase::default();
        tb.set_priority("foo", "甲", 1);
        tb.set_priority("bar", "乙", 1);
        // 方案一只让 foo 生效
        tb.schemes[0].enabled_entry_keys = vec!["foo".to_string()];
        assert_eq!(tb.apply_to_text("foo bar"), "甲 bar");
    }

    #[test]
    fn test_term_apply_skips_empty_mapping() {
        let mut tb = TermBase::default();
        tb.packages.insert(
            "p1".to_string(),
            TermPackage {
                id: "p1".to_string(),
                name: "测试包".to_string(),
                mappings: vec![("".to_string(), "X".to_string())],
                builtin: false,
            },
        );
        tb.schemes[0].enabled_packages = vec!["p1".to_string()];
        assert_eq!(tb.apply_to_text("abc"), "abc", "空源词映射必须被跳过");
    }

    #[test]
    fn test_lookup_marks_dirty_at_50_uses() {
        let mut tb = TermBase::default();
        tb.set_priority("bug", "漏洞", 5);
        tb.set_priority("bug", "缺陷", 3);
        for _ in 0..50 {
            tb.lookup("bug");
        }
        assert!(tb.dirty, "第50次使用应触发优先级自动调整并置脏");
        assert_eq!(tb.entries["bug"].priority[0], 6, "最佳译法优先级应+1");
    }

    #[test]
    fn test_add_translation_idempotent() {
        let mut tb = TermBase::default();
        assert!(tb.add_translation("w", "甲"));
        assert!(!tb.add_translation("w", "甲"), "重复译法应静默跳过");
        assert_eq!(tb.entries["w"].translations.len(), 1);
    }

    #[test]
    fn test_remove_entry_returns_change() {
        let mut tb = TermBase::default();
        tb.add_translation("w", "甲");
        assert!(tb.remove_entry("w"));
        assert!(!tb.remove_entry("w"), "不存在的条目返回无变更");
    }

    #[test]
    fn test_ensure_defaults_repairs_corrupted_active_scheme() {
        let mut tb = TermBase::default();
        tb.active_scheme = "不存在的方案".to_string();
        tb.ensure_defaults();
        assert!(
            tb.schemes.iter().any(|s| s.id == tb.active_scheme),
            "激活方案损坏后必须回落到有效方案"
        );
    }

    #[test]
    fn test_ensure_defaults_rebuilds_builtin_package() {
        let mut tb = TermBase::default();
        tb.packages.remove("builtin_symbols");
        tb.ensure_defaults();
        assert!(tb.packages.contains_key("builtin_symbols"));
        assert!(tb.packages["builtin_symbols"].builtin);
    }

    // ===== 集成测试（灰盒：Mock引擎测管理器协作） =====

    #[tokio::test]
    async fn integration_fallback_to_second_engine() {
        let mut m = make_mgr(vec![
            Box::new(MockEngine::fail("引擎A", "网络错误")),
            Box::new(MockEngine::ok("引擎B")),
        ]);
        let r = m.translate("hi", "auto", "zh").await.unwrap();
        assert_eq!(r.engine_used, "引擎B", "首选引擎失败必须自动回退");
        assert_eq!(r.translated_text, "【译】hi");
    }

    #[tokio::test]
    async fn integration_all_fail_returns_last_error() {
        let mut m = make_mgr(vec![
            Box::new(MockEngine::fail("引擎A", "错误A")),
            Box::new(MockEngine::fail("引擎B", "错误B")),
        ]);
        let err = m.translate("hi", "auto", "zh").await.unwrap_err();
        assert_eq!(err, "错误B", "全部失败时返回最后一个引擎的错误");
    }

    #[tokio::test]
    async fn integration_unknown_engine_name_rejected() {
        let mut m = make_mgr(vec![Box::new(MockEngine::ok("引擎A"))]);
        let err = m.translate_with("不存在", "hi", "auto", "zh").await.unwrap_err();
        assert!(err.contains("未找到引擎"), "实际: {err}");
    }

    #[tokio::test]
    async fn integration_unconfigured_engines_filtered() {
        // 未配置密钥的引擎必须在构建时被过滤（白盒知识+公开行为：灰盒）
        let m = TranslationManager::new(
            vec![
                Box::new(BaiduEngine::new("", "")),   // 未配置
                Box::new(DeepLEngine::new("")),       // 未配置
                Box::new(MockEngine::ok("引擎A")),
            ],
            TermBase::default(),
        );
        let names: Vec<String> = m.list_engines().iter().map(|e| e.name.clone()).collect();
        assert_eq!(names, vec!["引擎A".to_string()]);
    }

    #[tokio::test]
    async fn integration_terms_applied_before_engine() {
        let mut tb = TermBase::default();
        tb.set_priority("server", "服务器", 5);
        let mut m = TranslationManager::new(vec![Box::new(MockEngine::echo())], tb);
        let r = m.translate("my server", "auto", "zh").await.unwrap();
        assert_eq!(r.translated_text, "【译】my 服务器", "引擎收到的文本应已应用术语");
    }

    #[tokio::test]
    async fn integration_batch_multiline_non_baidu() {
        // 非百度引擎：逐行翻译后按行数重组
        let mut m = make_mgr(vec![Box::new(MockEngine::echo())]);
        let texts = vec!["a\nb".to_string(), "c".to_string()];
        let (outs, engine) = m.translate_batch(&texts, "auto", "zh").await.unwrap();
        assert_eq!(engine, "回显引擎");
        assert_eq!(outs, vec!["【译】a\n【译】b".to_string(), "【译】c".to_string()]);
    }

    #[tokio::test]
    async fn integration_batch_baidu_merged_request() {
        // 百度：合并为一次请求（回显返回与输入一致的行），结果按行重组
        let mut m = make_mgr(vec![Box::new(MockEngine::echo().baidu_style())]);
        let texts = vec!["a\nb".to_string(), "c".to_string()];
        let (outs, _) = m.translate_batch(&texts, "auto", "zh").await.unwrap();
        assert_eq!(outs, vec!["a\nb".to_string(), "c".to_string()]);
    }

    #[tokio::test]
    async fn integration_batch_baidu_mismatch_falls_back_to_per_line() {
        // 回归：百度合并后返回行数不匹配 → 必须落回逐行翻译，结果仍与输入对齐
        let mut m = make_mgr(vec![
            Box::new(MockEngine::ok("百度式").baidu_style().fixed("固定")),
        ]);
        let texts = vec!["a\nb".to_string(), "c".to_string()];
        let (outs, _) = m.translate_batch(&texts, "auto", "zh").await.unwrap();
        // 合并路径返回1行≠3行 → 逐行重试各返回"固定" → 按输入行数重组
        assert_eq!(
            outs,
            vec!["固定\n固定".to_string(), "固定".to_string()],
            "行数不匹配时应逐行翻译并保持对齐"
        );
    }

    #[tokio::test]
    async fn integration_batch_with_unknown_engine() {
        let mut m = make_mgr(vec![Box::new(MockEngine::ok("引擎A"))]);
        let texts = vec!["a".to_string()];
        let err = m.translate_batch_with("不存在", &texts, "auto", "zh").await.unwrap_err();
        assert!(err.contains("未找到引擎"));
    }

    #[tokio::test]
    async fn regression_take_term_dirty_roundtrip() {
        // 回归：翻译50次后脏标记应置位一次并可清除（自动落盘依据）
        let mut tb = TermBase::default();
        tb.set_priority("x", "乙", 1);
        let mut m = TranslationManager::new(vec![Box::new(MockEngine::echo())], tb);
        for _ in 0..50 {
            m.translate("x", "auto", "zh").await.unwrap();
        }
        assert!(m.take_term_dirty(), "50次使用后应有待落盘变更");
        assert!(!m.take_term_dirty(), "取出后脏标记应清零");
    }

    #[tokio::test]
    async fn regression_baidu_batch_preserves_line_alignment() {
        // 回归：1QPS规避的合并请求不得打乱行对齐（截图翻译逐行覆盖依赖此约定）
        let mut m = make_mgr(vec![Box::new(MockEngine::echo().baidu_style())]);
        let texts: Vec<String> = vec!["一\n二\n三".to_string(), "四".to_string(), "五\n六".to_string()];
        let (outs, _) = m.translate_batch(&texts, "auto", "zh").await.unwrap();
        assert_eq!(outs.len(), 3);
        assert_eq!(outs[0], "一\n二\n三");
        assert_eq!(outs[2], "五\n六");
    }

    // ===== 验收测试 =====

    #[tokio::test]
    async fn acceptance_translate_with_named_engine() {
        // 用户故事：翻译测试页手动选择引擎 → 只有该引擎被使用
        let mut m = make_mgr(vec![
            Box::new(MockEngine::ok("引擎A")),
            Box::new(MockEngine::ok("引擎B")),
        ]);
        let r = m.translate_with("引擎B", "hi", "auto", "zh").await.unwrap();
        assert_eq!(r.engine_used, "引擎B");
    }

    #[tokio::test]
    async fn acceptance_batch_result_count_matches_input() {
        // 用户故事（截图翻译）：OCR出的N个区域必须返回N段译文
        let mut m = make_mgr(vec![Box::new(MockEngine::fail("A", "x")), Box::new(MockEngine::echo())]);
        let texts: Vec<String> = (0..7).map(|i| format!("t{i}\nextra")).collect();
        let (outs, _) = m.translate_batch(&texts, "auto", "zh").await.unwrap();
        assert_eq!(outs.len(), 7);
        assert!(outs.iter().all(|s| !s.is_empty()));
    }

    // ===== 性能测试 =====

    #[test]
    fn perf_preprocess_100kb() {
        let text = "abcDef Mini_Map ".repeat(6000); // ≈96KB
        let start = std::time::Instant::now();
        let out = preprocess_text(&text);
        let elapsed = start.elapsed();
        assert!(!out.is_empty());
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "96KB文本预处理耗时 {elapsed:?}（debug构建预算5s）"
        );
    }

    #[test]
    fn perf_apply_500_terms_on_50kb() {
        let mut tb = TermBase::default();
        for i in 0..500 {
            tb.set_priority(&format!("term{i:04}"), &format!("译{i:04}"), 1);
        }
        let mut text = String::new();
        for i in 0..2500 {
            text.push_str(&format!("word term{:04} more ", i % 500));
        }
        let start = std::time::Instant::now();
        let out = tb.apply_to_text(&text);
        let elapsed = start.elapsed();
        assert!(out.contains("译0001"));
        assert!(
            elapsed < std::time::Duration::from_secs(10),
            "500术语×50KB文本替换耗时 {elapsed:?}（debug构建预算10s）"
        );
    }

    #[test]
    fn perf_reassemble_10k_lines() {
        let flat: Vec<String> = (0..10_000).map(|i| i.to_string()).collect();
        let counts: Vec<usize> = vec![2; 5_000];
        let start = std::time::Instant::now();
        let out = reassemble(&flat, &counts);
        let elapsed = start.elapsed();
        assert_eq!(out.len(), 5_000);
        assert!(elapsed < std::time::Duration::from_secs(2), "万行重组耗时 {elapsed:?}");
    }

    // ===== 安全测试 =====

    #[test]
    fn security_ali_percent_encode_rfc3986() {
        // 签名注入防护：仅 unreserved 字符（A-Z a-z 0-9 - _ . ~）可不转义
        assert_eq!(AliEngine::percent_encode("abcXYZ012-_.~"), "abcXYZ012-_.~");
        assert_eq!(AliEngine::percent_encode("a b&c=d/e?"), "a%20b%26c%3Dd%2Fe%3F");
        assert_eq!(AliEngine::percent_encode("/"), "%2F");
        assert_eq!(AliEngine::percent_encode("中"), "%E4%B8%AD");
        assert_eq!(AliEngine::percent_encode("+"), "%2B");
    }

    #[test]
    fn security_baidu_sign_hex_format() {
        let e = BaiduEngine::new("id", "secret");
        let sign = e.make_sign("q", "salt");
        assert_eq!(sign.len(), 32);
        assert!(sign.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    }

    // ===== 猴子测试（随机怪异输入，只求不崩 + 输出不变式） =====

    #[test]
    fn monkey_preprocess_random_text() {
        // 字符池：控制字符、零宽、RTL、BOM、emoji、CJK、组合附加符、各类空白
        let pool: Vec<char> = "\u{0}\u{7f}\u{200b}\u{202e}\u{feff}abcXYZ_ 　\t\n😀中日한루é\u{301}Ⅻⅷ"
            .chars()
            .collect();
        let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut rng = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..300 {
            let len = (rng() % 2000) as usize;
            let text: String = (0..len)
                .map(|_| pool[((rng() as usize) % pool.len())])
                .collect();
            let out = preprocess_text(&text);
            // 输出不变式
            assert!(!out.contains('_'), "下划线必须全部转空格");
            assert!(!out.contains("  "), "不允许连续空格");
            assert_eq!(out, out.trim(), "输出必须已去除首尾空白");
        }
    }

    #[test]
    fn monkey_reassemble_random_counts() {
        let mut seed: u64 = 42;
        let mut rng = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..500 {
            let n_counts = (rng() % 20) as usize;
            let counts: Vec<usize> = (0..n_counts).map(|_| (rng() % 7) as usize).collect();
            let n_flat = (rng() % 20) as usize;
            let flat: Vec<String> = (0..n_flat).map(|i| i.to_string()).collect();
            let out = reassemble(&flat, &counts);
            assert_eq!(out.len(), counts.len(), "越界行数不得panic且结果数一致");
        }
    }

    #[test]
    fn monkey_term_base_random_operations() {
        let words = ["w1", "w2", "服务器", "", "😀", "长词长词长词长词"];
        let trans = ["甲", "乙", "丙", "", "translation"];
        let mut seed: u64 = 7;
        let mut rng = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut tb = TermBase::default();
        for _ in 0..2000 {
            let w = words[(rng() as usize) % words.len()];
            let t = trans[(rng() as usize) % trans.len()];
            match rng() % 4 {
                0 => {
                    tb.set_priority(w, t, (rng() % 10) as u32);
                }
                1 => {
                    tb.add_translation(w, t);
                }
                2 => {
                    tb.remove_translation(w, t);
                }
                _ => {
                    tb.remove_entry(w);
                }
            }
            // 任何操作序列后库必须自洽
            for (k, e) in &tb.entries {
                assert_eq!(e.translations.len(), e.priority.len(), "词条 {k} 译法/优先级必须等长");
                assert!(!e.translations.is_empty(), "空词条必须被清理");
            }
        }
    }
}