//! VLM-OCR HTTP endpoint clients (`openai-vision`, `mineru-api`, `docling-api`) with
//! automatic retry/backoff, olmOCR/structured JSON parsing, token logprob confidence
//! calibration, and Tier 2 figure extraction.

use std::collections::{BTreeMap, HashMap};
use std::thread;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use base64::Engine as _;
use clap::ValueEnum;
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tracing::{debug, warn};

use crate::render::{infer_image_mime, probe_image_dimensions, RenderedPage};

/// Supported VLM-OCR server backends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OcrBackend {
    /// OpenAI-compatible Vision Chat Completions API (vLLM, olmOCR, SGLang, Qwen2.5-VL, DeepSeek-OCR, Ollama, llama.cpp).
    OpenaiVision,
    /// Local MinerU / Magic-PDF HTTP server accepting base64 PDF and returning `content_list` + cropped `images`.
    MineruApi,
    /// Local Docling Serve HTTP server (`/v1/convert/source`) returning markdown/JSON + extracted figures.
    DoclingApi,
}

/// Prompt preset used with [`OcrBackend::OpenaiVision`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PromptPreset {
    /// Strict JSON output carrying `natural_text`, `primary_language`, `print_page_label`, `ocr_confidence`, and `is_diagram`.
    RaivoStructured,
    /// Native olmOCR prompt & JSON/YAML-frontmatter schema (`allenai/olmOCR-7B-*` / `olmOCR-2-*`).
    Olmocr,
    /// Direct Markdown + LaTeX math response for general vision models.
    PlainMarkdown,
}

/// Configuration for calling a local or remote VLM-OCR endpoint.
#[derive(Debug, Clone)]
pub struct VlmClientConfig {
    pub backend: OcrBackend,
    pub endpoint: String,
    pub model: String,
    pub api_key: Option<String>,
    pub prompt_preset: PromptPreset,
    pub temperature: f32,
    pub max_tokens: u32,
    pub request_logprobs: bool,
    pub timeout_secs: u64,
    pub max_retries: u32,
}

/// One figure / diagram image extracted by a document-level VLM backend (MinerU / Docling).
#[derive(Debug, Clone)]
pub struct OcrExtractedFigure {
    pub page_number: u32,
    pub mime_type: String,
    pub bytes: Vec<u8>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub alt: String,
    pub caption: Option<String>,
    pub original_name: Option<String>,
}

/// Normalized OCR result for a single PDF page.
#[derive(Debug, Clone)]
pub struct VlmPageResult {
    pub page_number: u32,
    pub print_label: String,
    pub markdown: String,
    pub language: Option<String>,
    pub confidence: u8,
    pub reason: Option<String>,
    pub is_diagram: bool,
    pub figures: Vec<OcrExtractedFigure>,
}

/// Normalized OCR result for a document-level backend call (MinerU / Docling).
#[derive(Debug, Clone)]
pub struct VlmDocumentResult {
    pub engine_tag: String,
    pub title: Option<String>,
    pub language: Option<String>,
    pub pages: Vec<VlmPageResult>,
}

/// Thread-safe HTTP client for calling local/remote VLM-OCR endpoints.
#[derive(Debug, Clone)]
pub struct VlmClient {
    http: Client,
    cfg: VlmClientConfig,
}

impl VlmClient {
    pub fn new(cfg: VlmClientConfig) -> Result<Self> {
        let http = Client::builder()
            .timeout(Duration::from_secs(cfg.timeout_secs.max(10)))
            .user_agent("raivo-ocr-worker/0.10")
            .build()
            .context("initialize reqwest HTTP client")?;
        Ok(Self { http, cfg })
    }

    pub fn config(&self) -> &VlmClientConfig {
        &self.cfg
    }

    pub fn engine_tag(&self) -> String {
        match self.cfg.backend {
            OcrBackend::OpenaiVision => format!("vllm:{}", self.cfg.model),
            OcrBackend::MineruApi => "mineru-api".to_owned(),
            OcrBackend::DoclingApi => "docling-api".to_owned(),
        }
    }

    /// Runs Vision-Language OCR on a single rendered page via an OpenAI-compatible Vision endpoint.
    pub fn ocr_page_openai_vision(&self, page: &RenderedPage) -> Result<VlmPageResult> {
        let url = resolve_openai_chat_url(&self.cfg.endpoint);
        let b64 = base64::engine::general_purpose::STANDARD.encode(&page.bytes);
        let data_uri = format!("data:{};base64,{b64}", page.mime_type);
        let prompt = build_vision_prompt(self.cfg.prompt_preset, page.page_number);

        let mut payload = json!({
            "model": self.cfg.model,
            "temperature": self.cfg.temperature,
            "max_tokens": self.cfg.max_tokens,
            "messages": [
                {
                    "role": "user",
                    "content": [
                        { "type": "text", "text": prompt },
                        { "type": "image_url", "image_url": { "url": data_uri } }
                    ]
                }
            ]
        });
        if self.cfg.request_logprobs {
            payload["logprobs"] = Value::Bool(true);
        }

        let resp_val = self.post_json_with_retry(&url, &payload)?;
        let choice = resp_val
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .context("OpenAI Vision response missing choices[0]")?;

        let content = extract_message_content(choice)?;
        let logprob_conf = extract_logprob_confidence(choice);
        Ok(parse_vision_page_response(
            page.page_number,
            &content,
            logprob_conf,
        ))
    }

    /// Runs document-level OCR against a local MinerU HTTP endpoint.
    pub fn ocr_document_mineru(
        &self,
        pdf_bytes: &[u8],
        filename: &str,
    ) -> Result<VlmDocumentResult> {
        let url = resolve_mineru_url(&self.cfg.endpoint);
        let payload = json!({
            "filename": filename,
            "pdf_base64": base64::engine::general_purpose::STANDARD.encode(pdf_bytes),
            "return_content_list": true,
            "return_images": true,
            "parse_method": "ocr",
        });
        let resp_val = self.post_json_with_retry(&url, &payload)?;
        parse_mineru_api_response(&resp_val)
    }

    /// Runs document-level OCR against a local Docling Serve HTTP endpoint.
    pub fn ocr_document_docling(
        &self,
        pdf_bytes: &[u8],
        filename: &str,
    ) -> Result<VlmDocumentResult> {
        let url = resolve_docling_url(&self.cfg.endpoint);
        let payload = json!({
            "sources": [
                {
                    "kind": "file",
                    "base64_string": base64::engine::general_purpose::STANDARD.encode(pdf_bytes),
                    "filename": filename,
                }
            ],
            "options": {
                "to_formats": ["md", "json"],
                "do_ocr": true,
                "include_images": true,
            }
        });
        let resp_val = self.post_json_with_retry(&url, &payload)?;
        parse_docling_api_response(&resp_val)
    }

    fn post_json_with_retry(&self, url: &str, payload: &Value) -> Result<Value> {
        let body_bytes = serde_json::to_vec(payload)?;
        let attempts = self.cfg.max_retries.saturating_add(1);
        let mut last_err: Option<anyhow::Error> = None;

        for attempt in 0..attempts {
            let mut req = self
                .http
                .post(url)
                .header("Content-Type", "application/json")
                .header("Accept", "application/json");
            if let Some(ref key) = self.cfg.api_key {
                let clean = key.trim();
                if !clean.is_empty() {
                    req = req.header("Authorization", format!("Bearer {clean}"));
                }
            }

            match req.body(body_bytes.clone()).send() {
                Ok(resp) => {
                    let status = resp.status();
                    let raw = resp.bytes().unwrap_or_default();
                    if status.is_success() {
                        let parsed: Value = serde_json::from_slice(&raw).with_context(|| {
                            format!(
                                "invalid JSON response from {url}: {}",
                                String::from_utf8_lossy(&raw[..raw.len().min(300)])
                            )
                        })?;
                        return Ok(parsed);
                    }
                    let retryable = matches!(status.as_u16(), 408 | 429 | 500 | 502 | 503 | 504);
                    let snippet = String::from_utf8_lossy(&raw[..raw.len().min(300)]).into_owned();
                    let err = anyhow::anyhow!("HTTP {} from {url}: {snippet}", status.as_u16());
                    if !retryable || attempt + 1 >= attempts {
                        return Err(err);
                    }
                    warn!(
                        attempt = attempt + 1,
                        status = status.as_u16(),
                        url = %url,
                        "retryable VLM-OCR HTTP error; backing off"
                    );
                    last_err = Some(err);
                }
                Err(err) => {
                    if attempt + 1 >= attempts {
                        return Err(err).with_context(|| format!("POST {url} failed"));
                    }
                    warn!(
                        attempt = attempt + 1,
                        url = %url,
                        error = %err,
                        "transient VLM-OCR network error; backing off"
                    );
                    last_err = Some(err.into());
                }
            }

            let backoff_ms = 250u64.saturating_mul(1u64 << attempt.min(5));
            thread::sleep(Duration::from_millis(backoff_ms));
        }

        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("VLM-OCR request to {url} failed")))
    }
}

fn resolve_openai_chat_url(endpoint: &str) -> String {
    let trimmed = endpoint.trim().trim_end_matches('/');
    if trimmed.ends_with("/chat/completions") {
        trimmed.to_owned()
    } else if trimmed.ends_with("/v1") {
        format!("{trimmed}/chat/completions")
    } else {
        format!("{trimmed}/v1/chat/completions")
    }
}

fn resolve_mineru_url(endpoint: &str) -> String {
    let trimmed = endpoint.trim().trim_end_matches('/');
    if trimmed.ends_with("/pdf_parse") || trimmed.ends_with("/file_parse") {
        trimmed.to_owned()
    } else {
        format!("{trimmed}/pdf_parse")
    }
}

fn resolve_docling_url(endpoint: &str) -> String {
    let trimmed = endpoint.trim().trim_end_matches('/');
    if trimmed.contains("/convert/") {
        trimmed.to_owned()
    } else {
        format!("{trimmed}/v1/convert/source")
    }
}

fn build_vision_prompt(preset: PromptPreset, page_number: u32) -> String {
    match preset {
        PromptPreset::RaivoStructured => format!(
            "Transcribe PDF page {page_number} into clean, faithful semantic Markdown.\n\
             Preserve reading order across multi-column layouts, headings (#/##), display LaTeX math ($$...$$), \
             inline math ($...$), Markdown tables, and footnotes. Omit running page headers/footers.\n\
             Return ONLY a single JSON object with keys:\n\
             - \"primary_language\": ISO 639-1 code (e.g. \"en\", \"de\", \"ru\", \"zh\")\n\
             - \"print_page_label\": printed page number if visible, else \"{page_number}\"\n\
             - \"is_rotation_valid\": boolean\n\
             - \"is_diagram\": boolean (true if page is mostly an illustration/plate/map)\n\
             - \"ocr_confidence\": integer 0..100 estimating transcription accuracy\n\
             - \"natural_text\": the full Markdown transcription of the page"
        ),
        PromptPreset::Olmocr => {
            "Below is the image of one page of a PDF document. Just return the plain text representation \
             of this document as if you were reading it naturally.\n\
             Turn equations to LaTeX representation, and tables to Markdown format.\n\
             Respond with JSON containing keys: primary_language, is_rotation_valid, rotation_correction, \
             is_table, is_diagram, natural_text."
                .to_owned()
        }
        PromptPreset::PlainMarkdown => format!(
            "Transcribe PDF page {page_number} verbatim into clean Markdown. Use $$...$$ for display \
             equations, $...$ for inline math, and GitHub-flavored Markdown tables. Output only the Markdown."
        ),
    }
}

fn extract_message_content(choice: &Value) -> Result<String> {
    let msg = choice
        .get("message")
        .context("choice missing message object")?;
    if let Some(s) = msg.get("content").and_then(Value::as_str) {
        return Ok(s.to_owned());
    }
    if let Some(parts) = msg.get("content").and_then(Value::as_array) {
        let joined: String = parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n");
        return Ok(joined);
    }
    bail!("choice.message.content was neither a string nor an array of text parts")
}

/// Computes geometric-mean token probability (`0..=100`) from OpenAI/vLLM `choices[0].logprobs.content`.
fn extract_logprob_confidence(choice: &Value) -> Option<u8> {
    let items = choice
        .get("logprobs")
        .and_then(|lp| lp.get("content"))
        .and_then(Value::as_array)?;
    let mut sum = 0.0f64;
    let mut count = 0usize;
    for item in items {
        if let Some(lp) = item.get("logprob").and_then(Value::as_f64) {
            if lp.is_finite() && lp <= 0.0 {
                sum += lp.max(-20.0);
                count += 1;
            }
        }
    }
    if count == 0 {
        return None;
    }
    let mean_lp = sum / (count as f64);
    let prob = mean_lp.exp().clamp(0.0, 1.0);
    Some((prob * 100.0).round() as u8)
}

/// Parses an OpenAI Vision / olmOCR page response (JSON object, YAML-frontmatter Markdown, or
/// plain Markdown) and calibrates a reliable `0..=100` OCR confidence score + fallback reason.
pub fn parse_vision_page_response(
    page_number: u32,
    raw_content: &str,
    logprob_confidence: Option<u8>,
) -> VlmPageResult {
    let trimmed = strip_outer_code_fence(raw_content.trim());

    let mut markdown = trimmed.to_owned();
    let mut language: Option<String> = None;
    let mut print_label = page_number.to_string();
    let mut model_conf: Option<u8> = None;
    let mut is_rotation_valid = true;
    let mut is_diagram = false;
    let mut explicit_reason: Option<String> = None;

    // 1. Structured JSON response (RaivoStructured or olmOCR v1 JSON)
    if let Some(json_slice) = extract_json_object_slice(trimmed) {
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(json_slice) {
            if let Some(txt) = obj
                .get("natural_text")
                .or_else(|| obj.get("markdown"))
                .or_else(|| obj.get("text"))
                .and_then(Value::as_str)
            {
                markdown = txt.to_owned();
            } else if obj.get("natural_text").is_some_and(Value::is_null) {
                markdown.clear();
            }
            if let Some(lang) = obj
                .get("primary_language")
                .or_else(|| obj.get("language"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("null"))
            {
                language = Some(lang.to_ascii_lowercase());
            }
            if let Some(lbl) = obj
                .get("print_page_label")
                .or_else(|| obj.get("print_label"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                print_label = lbl.to_owned();
            }
            if let Some(rot) = obj.get("is_rotation_valid").and_then(Value::as_bool) {
                is_rotation_valid = rot;
            }
            if let Some(diag) = obj.get("is_diagram").and_then(Value::as_bool) {
                is_diagram = diag;
            }
            model_conf = parse_confidence_value(
                obj.get("ocr_confidence")
                    .or_else(|| obj.get("confidence"))
                    .or_else(|| obj.get("score")),
            );
            explicit_reason = obj
                .get("reason")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
        }
    } else if let Some((fm, body)) = split_yaml_frontmatter(trimmed) {
        // 2. olmOCR-2 YAML frontmatter (`---\nprimary_language: en\nis_rotation_valid: true\n---\n...`)
        markdown = body.to_owned();
        for line in fm.lines() {
            let Some((k, v)) = line.split_once(':') else {
                continue;
            };
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().trim_matches('"').trim_matches('\'');
            match key.as_str() {
                "primary_language" | "language" if !val.is_empty() && val != "null" => {
                    language = Some(val.to_ascii_lowercase());
                }
                "is_rotation_valid" => {
                    is_rotation_valid = !val.eq_ignore_ascii_case("false");
                }
                "is_diagram" => {
                    is_diagram = val.eq_ignore_ascii_case("true");
                }
                "print_page_label" | "print_label" if !val.is_empty() => {
                    print_label = val.to_owned();
                }
                "ocr_confidence" | "confidence" => {
                    if let Ok(n) = val.parse::<f64>() {
                        model_conf = parse_confidence_f64(n);
                    }
                }
                _ => {}
            }
        }
    }

    let (confidence, reason) = calibrate_page_confidence(
        &markdown,
        model_conf,
        logprob_confidence,
        is_rotation_valid,
        is_diagram,
        explicit_reason,
    );

    VlmPageResult {
        page_number,
        print_label,
        markdown: markdown.trim().to_owned(),
        language,
        confidence,
        reason,
        is_diagram,
        figures: Vec::new(),
    }
}

fn calibrate_page_confidence(
    markdown: &str,
    model_conf: Option<u8>,
    logprob_conf: Option<u8>,
    is_rotation_valid: bool,
    is_diagram: bool,
    explicit_reason: Option<String>,
) -> (u8, Option<String>) {
    let mut conf = match (model_conf, logprob_conf) {
        (Some(m), Some(lp)) => m.min(lp),
        (Some(m), None) => m,
        (None, Some(lp)) => lp,
        (None, None) => 94,
    };
    let mut reason = explicit_reason;

    if !is_rotation_valid {
        conf = conf.min(45);
        reason.get_or_insert_with(|| "rotated_or_skewed_page".to_owned());
    }

    let alnum = markdown.chars().filter(|c| c.is_alphanumeric()).count();
    if alnum < 8 {
        if is_diagram {
            conf = conf.min(72);
            reason.get_or_insert_with(|| "illustration_plate".to_owned());
        } else {
            conf = 0;
            reason = Some("scanned_only_page".to_owned());
        }
        return (conf, reason);
    }

    // Penalize replacement characters (`\u{FFFD}`) from garbled OCR decoding.
    let total_chars = markdown.chars().count().max(1);
    let bad_chars = markdown.chars().filter(|&c| c == '\u{FFFD}').count();
    if bad_chars * 100 / total_chars >= 3 {
        conf = conf.min(60);
        reason.get_or_insert_with(|| "garbled_ocr_characters".to_owned());
    }

    // Penalize degenerate VLM repetition loops (same non-trivial line repeated >= 6 times).
    let mut line_counts: HashMap<&str, usize> = HashMap::new();
    let mut max_repeat = 0usize;
    for line in markdown.lines() {
        let l = line.trim();
        if l.len() >= 18 {
            let c = line_counts.entry(l).or_insert(0);
            *c += 1;
            max_repeat = max_repeat.max(*c);
        }
    }
    if max_repeat >= 6 {
        conf = conf.min(40);
        reason.get_or_insert_with(|| "vlm_repetition_loop".to_owned());
    }

    if is_diagram && conf >= 85 {
        conf = 78;
        reason.get_or_insert_with(|| "illustration_plate".to_owned());
    }

    (conf.min(100), reason)
}

fn parse_mineru_api_response(val: &Value) -> Result<VlmDocumentResult> {
    // Support both raw MinerU content_list array AND `{ content_list: [...], images: { path: b64 }, ... }`.
    let (content_list, images_map, title_hint, lang_hint) = if let Some(arr) = val.as_array() {
        (arr.clone(), HashMap::new(), None, None)
    } else if let Some(obj) = val.as_object() {
        let arr = obj
            .get("content_list")
            .or_else(|| obj.get("items"))
            .or_else(|| obj.get("results").and_then(|r| r.get("content_list")))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut imgs = HashMap::new();
        if let Some(img_obj) = obj.get("images").and_then(Value::as_object) {
            for (k, v) in img_obj {
                if let Some(b64) = v.as_str() {
                    let clean = b64.split(',').next_back().unwrap_or(b64).trim();
                    if let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(clean) {
                        imgs.insert(k.clone(), decoded);
                    }
                }
            }
        }
        let title = obj
            .get("title")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let lang = obj
            .get("language")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        (arr, imgs, title, lang)
    } else {
        bail!("unrecognized MinerU API JSON payload");
    };

    if content_list.is_empty() {
        // Fallback: if MinerU returned `{ md_content: "..." }` directly
        if let Some(md) = val
            .get("md_content")
            .or_else(|| val.get("markdown"))
            .and_then(Value::as_str)
        {
            return Ok(VlmDocumentResult {
                engine_tag: "mineru-api".to_owned(),
                title: title_hint,
                language: lang_hint,
                pages: vec![VlmPageResult {
                    page_number: 1,
                    print_label: "1".to_owned(),
                    markdown: md.trim().to_owned(),
                    language: None,
                    confidence: 94,
                    reason: None,
                    is_diagram: false,
                    figures: Vec::new(),
                }],
            });
        }
        bail!("MinerU API response contained empty content_list and no md_content");
    }

    let mut page_chunks: BTreeMap<u32, Vec<String>> = BTreeMap::new();
    let mut page_confs: BTreeMap<u32, u8> = BTreeMap::new();
    let mut page_figs: BTreeMap<u32, Vec<OcrExtractedFigure>> = BTreeMap::new();
    let mut detected_title = title_hint;

    for item in &content_list {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let page_num = obj
            .get("page_idx")
            .and_then(Value::as_u64)
            .map(|n| (n + 1) as u32)
            .or_else(|| {
                obj.get("page_number")
                    .and_then(Value::as_u64)
                    .map(|n| n as u32)
            })
            .unwrap_or(1);

        let conf = parse_confidence_value(
            obj.get("confidence")
                .or_else(|| obj.get("ocr_confidence"))
                .or_else(|| obj.get("score")),
        )
        .unwrap_or(95);
        page_confs
            .entry(page_num)
            .and_modify(|prev| *prev = (*prev).min(conf))
            .or_insert(conf);

        let kind = obj
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("text")
            .to_ascii_lowercase();
        let chunks = page_chunks.entry(page_num).or_default();

        match kind.as_str() {
            "equation" | "formula" | "math" => {
                if let Some(txt) = obj
                    .get("text")
                    .or_else(|| obj.get("latex"))
                    .and_then(Value::as_str)
                {
                    let clean = txt.trim().trim_matches('$').trim();
                    if !clean.is_empty() {
                        chunks.push(format!("$$\n{clean}\n$$"));
                    }
                }
            }
            "table" => {
                if let Some(body) = obj
                    .get("table_body")
                    .or_else(|| obj.get("markdown"))
                    .or_else(|| obj.get("text"))
                    .and_then(Value::as_str)
                {
                    if !body.trim().is_empty() {
                        chunks.push(body.trim().to_owned());
                    }
                }
            }
            "image" | "figure" => {
                let cap = obj
                    .get("img_caption")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                    .filter(|s| !s.trim().is_empty());
                let img_path = obj.get("img_path").and_then(Value::as_str);
                let inline_b64 = obj.get("image_base64").and_then(Value::as_str);
                let fig_bytes = inline_b64
                    .and_then(|s| {
                        let clean = s.split(',').next_back().unwrap_or(s).trim();
                        base64::engine::general_purpose::STANDARD.decode(clean).ok()
                    })
                    .or_else(|| img_path.and_then(|p| images_map.get(p).cloned()));

                if let Some(bytes) = fig_bytes {
                    let mime_type = infer_image_mime(&bytes).to_owned();
                    let (width, height) = probe_image_dimensions(&bytes);
                    page_figs.entry(page_num).or_default().push(OcrExtractedFigure {
                        page_number: page_num,
                        mime_type,
                        bytes,
                        width,
                        height,
                        alt: cap.clone().unwrap_or_else(|| "Figure".to_owned()),
                        caption: cap,
                        original_name: img_path.map(ToOwned::to_owned),
                    });
                } else if let Some(cap_txt) = cap {
                    chunks.push(format!("*{cap_txt}*"));
                }
            }
            _ => {
                if let Some(txt) = obj
                    .get("text")
                    .or_else(|| obj.get("content"))
                    .or_else(|| obj.get("markdown"))
                    .and_then(Value::as_str)
                {
                    let trimmed = txt.trim();
                    if !trimmed.is_empty() {
                        if let Some(level) = obj.get("text_level").and_then(Value::as_u64) {
                            let lvl = (level as usize).clamp(1, 6);
                            if detected_title.is_none() && lvl == 1 {
                                detected_title = Some(trimmed.to_owned());
                            }
                            chunks.push(format!("{} {trimmed}", "#".repeat(lvl)));
                        } else {
                            chunks.push(trimmed.to_owned());
                        }
                    }
                }
            }
        }
    }

    let mut pages = Vec::new();
    for (page_number, chunks) in page_chunks {
        let md = chunks.join("\n\n");
        let conf = page_confs.get(&page_number).copied().unwrap_or(95);
        let figs = page_figs.remove(&page_number).unwrap_or_default();
        let reason = (conf < 85).then(|| "low_ocr_confidence".to_owned());
        pages.push(VlmPageResult {
            page_number,
            print_label: page_number.to_string(),
            markdown: md,
            language: lang_hint.clone(),
            confidence: conf,
            reason,
            is_diagram: !figs.is_empty(),
            figures: figs,
        });
    }
    // Include any image-only pages that had figures but zero text chunks.
    for (page_number, figs) in page_figs {
        pages.push(VlmPageResult {
            page_number,
            print_label: page_number.to_string(),
            markdown: String::new(),
            language: lang_hint.clone(),
            confidence: page_confs.get(&page_number).copied().unwrap_or(75),
            reason: Some("illustration_plate".to_owned()),
            is_diagram: true,
            figures: figs,
        });
    }
    pages.sort_by_key(|p| p.page_number);

    Ok(VlmDocumentResult {
        engine_tag: "mineru-api".to_owned(),
        title: detected_title,
        language: lang_hint,
        pages,
    })
}

fn parse_docling_api_response(val: &Value) -> Result<VlmDocumentResult> {
    let doc_obj = val.get("document").unwrap_or(val);
    let title = doc_obj
        .get("title")
        .or_else(|| doc_obj.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let language = doc_obj
        .get("language")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);

    // 1. Explicit `pages: [...]` array (Docling wrapper / Raivo schema)
    if let Some(pages_arr) = doc_obj.get("pages").and_then(Value::as_array) {
        let mut pages = Vec::with_capacity(pages_arr.len());
        for (idx, p) in pages_arr.iter().enumerate() {
            let Some(pobj) = p.as_object() else {
                continue;
            };
            let page_number = pobj
                .get("page_number")
                .or_else(|| pobj.get("page_no"))
                .and_then(Value::as_u64)
                .map(|n| n as u32)
                .unwrap_or((idx + 1) as u32);
            let print_label = pobj
                .get("print_label")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let md = pobj
                .get("markdown")
                .or_else(|| pobj.get("md_content"))
                .or_else(|| pobj.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            let conf = parse_confidence_value(
                pobj.get("ocr_confidence")
                    .or_else(|| pobj.get("confidence"))
                    .or_else(|| pobj.get("score")),
            )
            .unwrap_or(95);
            let mut figures = Vec::new();
            if let Some(pics) = pobj
                .get("pictures")
                .or_else(|| pobj.get("figures"))
                .and_then(Value::as_array)
            {
                for pic in pics {
                    if let Some(fig) = decode_embedded_figure_json(pic, page_number) {
                        figures.push(fig);
                    }
                }
            }
            pages.push(VlmPageResult {
                page_number,
                print_label: if print_label.is_empty() {
                    page_number.to_string()
                } else {
                    print_label.to_owned()
                },
                markdown: md,
                language: language.clone(),
                confidence: conf,
                reason: (conf < 85).then(|| "low_ocr_confidence".to_owned()),
                is_diagram: !figures.is_empty(),
                figures,
            });
        }
        if !pages.is_empty() {
            return Ok(VlmDocumentResult {
                engine_tag: "docling-api".to_owned(),
                title,
                language,
                pages,
            });
        }
    }

    // 2. Standard Docling Serve `document.md_content` + optional `document.json_content.pictures[]`
    let md_content = doc_obj
        .get("md_content")
        .or_else(|| doc_obj.get("markdown"))
        .and_then(Value::as_str)
        .context("Docling API response missing pages[] and md_content")?;

    let mut doc_figures = Vec::new();
    if let Some(pics) = doc_obj
        .get("json_content")
        .and_then(|j| j.get("pictures"))
        .and_then(Value::as_array)
    {
        for pic in pics {
            let page_no = pic
                .get("prov")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(|p| p.get("page_no"))
                .and_then(Value::as_u64)
                .map(|n| n as u32)
                .unwrap_or(1);
            if let Some(fig) = decode_embedded_figure_json(pic, page_no) {
                doc_figures.push(fig);
            }
        }
    }

    let overall_conf = parse_confidence_value(
        doc_obj
            .get("confidence")
            .or_else(|| doc_obj.get("ocr_confidence")),
    )
    .unwrap_or(95);

    debug!(
        md_len = md_content.len(),
        figures = doc_figures.len(),
        "parsed Docling Serve markdown response"
    );

    Ok(VlmDocumentResult {
        engine_tag: "docling-api".to_owned(),
        title,
        language: language.clone(),
        pages: vec![VlmPageResult {
            page_number: 1,
            print_label: "1".to_owned(),
            markdown: md_content.trim().to_owned(),
            language,
            confidence: overall_conf,
            reason: (overall_conf < 85).then(|| "low_ocr_confidence".to_owned()),
            is_diagram: !doc_figures.is_empty(),
            figures: doc_figures,
        }],
    })
}

fn decode_embedded_figure_json(val: &Value, page_number: u32) -> Option<OcrExtractedFigure> {
    let obj = val.as_object()?;
    let uri = obj
        .get("image")
        .and_then(|i| i.get("uri"))
        .and_then(Value::as_str)
        .or_else(|| obj.get("image_base64").and_then(Value::as_str))
        .or_else(|| obj.get("data_base64").and_then(Value::as_str))?;
    let raw_b64 = uri.split(',').next_back().unwrap_or(uri).trim();
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(raw_b64)
        .ok()?;
    if bytes.is_empty() {
        return None;
    }
    let mime_type = infer_image_mime(&bytes).to_owned();
    let (width, height) = probe_image_dimensions(&bytes);
    let caption = obj
        .get("caption")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let alt = obj
        .get("alt")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .or_else(|| caption.clone())
        .unwrap_or_else(|| format!("Figure (page {page_number})"));
    Some(OcrExtractedFigure {
        page_number,
        mime_type,
        bytes,
        width,
        height,
        alt,
        caption,
        original_name: obj
            .get("original_name")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
    })
}

fn strip_outer_code_fence(s: &str) -> &str {
    if !s.starts_with("```") {
        return s;
    }
    let Some(first_nl) = s.find('\n') else {
        return s;
    };
    let inner = &s[first_nl + 1..];
    inner.strip_suffix("```").unwrap_or(inner).trim()
}

fn extract_json_object_slice(s: &str) -> Option<&str> {
    let start = s.find('{')?;
    let end = s.rfind('}')?;
    if end > start {
        Some(&s[start..=end])
    } else {
        None
    }
}

fn split_yaml_frontmatter(s: &str) -> Option<(&str, &str)> {
    let rest = s.strip_prefix("---\n").or_else(|| s.strip_prefix("---\r\n"))?;
    let end = rest.find("\n---\n").or_else(|| rest.find("\r\n---\r\n"))?;
    let fm = &rest[..end];
    let after = &rest[end..];
    let body = after
        .strip_prefix("\n---\n")
        .or_else(|| after.strip_prefix("\r\n---\r\n"))
        .unwrap_or("");
    Some((fm, body))
}

fn parse_confidence_value(val: Option<&Value>) -> Option<u8> {
    let v = val?;
    if let Some(n) = v.as_f64() {
        return parse_confidence_f64(n);
    }
    if let Some(s) = v.as_str() {
        if let Ok(n) = s.trim().trim_end_matches('%').parse::<f64>() {
            return parse_confidence_f64(n);
        }
    }
    None
}

fn parse_confidence_f64(n: f64) -> Option<u8> {
    if !n.is_finite() || n < 0.0 {
        return None;
    }
    if n <= 1.0 {
        Some((n * 100.0).round().clamp(0.0, 100.0) as u8)
    } else {
        Some(n.round().clamp(0.0, 100.0) as u8)
    }
}
