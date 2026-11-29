use std::{
    io::{BufRead, BufReader},
    time::Duration,
};

use anyhow::{Context, Result};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};

use crate::{config::AppConfig, db::SearchHit};

const EMBEDDING_BATCH_SIZE: usize = 64;

/// 远端 Embedding / LLM 服务失败。
///
/// Web 层据此返回 502 并回显远端给出的原因；本地故障则返回 500 且隐藏细节。
/// 用类型而非匹配错误文案来区分，新增错误信息时不会改变归类。
#[derive(Debug)]
pub struct UpstreamError(pub String);

impl std::fmt::Display for UpstreamError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for UpstreamError {}

/// 本地缺少必要配置（如 API Key）。
///
/// 这不是远端故障，也不是请求本身的错误：Web 层返回 503 并提示该配置缺失，
/// 因为这是用户第一次打开控制台时最常遇到的情况。
#[derive(Debug)]
pub struct MissingConfig(pub String);

impl std::fmt::Display for MissingConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for MissingConfig {}

fn upstream(message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(UpstreamError(message.into()))
}

fn missing_config(message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(MissingConfig(message.into()))
}

pub struct OpenAi {
    client: Client,
    embedding_base_url: String,
    embedding_api_key: Option<String>,
    llm_base_url: String,
    llm_api_key: Option<String>,
    embedding_model: String,
    embedding_dimensions: Option<usize>,
    chat_model: String,
}

#[derive(Serialize)]
struct EmbeddingRequest<'a> {
    model: &'a str,
    input: &'a [String],
    /// 目标向量维度。未配置时省略该字段，由服务端按模型默认维度返回。
    #[serde(skip_serializing_if = "Option::is_none")]
    dimensions: Option<usize>,
}

/*
{
 "data" : [
   {
     "embedding": [0.002306425, 0.001514234, ...],
     "index": 0
   },
   {
     "embedding": [0.002306425, 0.001514234, ...],
     "index": 1
   }
 ]
}
*/

#[derive(Deserialize)]
struct EmbeddingResponse {
    data: Vec<EmbeddingDatum>,
}

#[derive(Deserialize)]
struct EmbeddingDatum {
    index: usize,
    embedding: Vec<f32>,
}

#[derive(Serialize)]
struct ChatRequest<'a> {
    model: &'a str,
    messages: [ChatMessage<'a>; 2],
    temperature: f32,
    stream: bool,
}

#[derive(Serialize)]
struct ChatMessage<'a> {
    role: &'a str,
    content: String,
}

#[derive(Deserialize)]
struct ChatStreamResponse {
    choices: Vec<ChatStreamChoice>,
}

#[derive(Deserialize)]
struct ChatStreamChoice {
    delta: ChatStreamDelta,
}

#[derive(Deserialize)]
struct ChatStreamDelta {
    content: Option<String>,
}

impl OpenAi {
    pub fn from_config(config: &AppConfig) -> Result<Self> {
        let client = Client::builder()
            .timeout(Duration::from_secs(90))
            .build()
            .context("could not create HTTP client")?;
        Ok(Self {
            client,
            embedding_base_url: config.embedding_base_url.clone(),
            embedding_api_key: config.embedding_api_key.clone(),
            llm_base_url: config.llm_base_url.clone(),
            llm_api_key: config.llm_api_key.clone(),
            embedding_model: config.embedding_model.clone(),
            embedding_dimensions: config.embedding_dimensions,
            chat_model: config.llm_model.clone(),
        })
    }

    pub fn embedding_model(&self) -> &str {
        &self.embedding_model
    }

    pub fn embed_one(&self, text: &str) -> Result<Vec<f32>> {
        let inputs = vec![text.to_owned()];
        self.embed(&inputs)?
            .into_iter()
            .next()
            .context("embedding API returned no vectors")
    }

    pub fn embed(&self, inputs: &[String]) -> Result<Vec<Vec<f32>>> {
        let api_key = self.embedding_api_key.as_deref().ok_or_else(|| {
            missing_config("EMBEDDING_API_KEY is required for indexing and search")
        })?;
        let mut vectors = Vec::with_capacity(inputs.len());
        for batch in inputs.chunks(EMBEDDING_BATCH_SIZE) {
            let response = send_with_retry(
                || {
                    self.client
                        .post(format!("{}/embeddings", self.embedding_base_url))
                        .bearer_auth(api_key)
                        .json(&EmbeddingRequest {
                            model: &self.embedding_model,
                            input: batch,
                            dimensions: self.embedding_dimensions,
                        })
                },
                Retry::Transport,
            )?
            .json::<EmbeddingResponse>()
            .map_err(|error| {
                upstream(format!("could not decode embedding API response: {error}"))
            })?;

            let mut data = response.data;
            data.sort_by_key(|item| item.index);
            if data.len() != batch.len()
                || data
                    .iter()
                    .enumerate()
                    .any(|(index, item)| index != item.index)
            {
                return Err(upstream(
                    "embedding API returned an incomplete or unordered batch",
                ));
            }
            vectors.extend(data.into_iter().map(|item| item.embedding));
        }

        // 显式请求了维度，就必须拿到该维度。
        // 有些服务会静默忽略 dimensions 参数（例如模型不支持 Matryoshka 截断），
        // 这时若不校验，索引会以服务端默认维度落库，而用户以为配的是 2048，
        // 后续换库/换模型时才会以维度不符的形态暴露问题。
        if let Some(expected) = self.embedding_dimensions
            && let Some(actual) = vectors.first().map(|vector| vector.len())
            && actual != expected
        {
            return Err(upstream(format!(
                "embedding API returned {actual}-dimension vectors, but {expected} were requested; \
                 the model or endpoint may not support the `dimensions` parameter"
            )));
        }

        Ok(vectors)
    }

    /// 支持流式输出回答，每生成一段 token 立即通过 on_token 回调。
    ///
    /// 回调返回 `false` 表示接收方已不需要后续内容（例如 Web 前端断开），
    /// 此时立即停止读取上游流并返回已生成的部分，避免为无人接收的回答
    /// 继续消耗 token。
    pub fn answer_stream<F>(
        &self,
        query: &str,
        hits: &[SearchHit],
        mut on_token: F,
    ) -> Result<String>
    where
        F: FnMut(&str) -> bool,
    {
        let request = ChatRequest {
            model: &self.chat_model,
            messages: [
                ChatMessage {
                    role: "system",
                    content: crate::prompt::SYSTEM_PROMPT.to_owned(),
                },
                ChatMessage {
                    role: "user",
                    content: crate::prompt::build_user_prompt(query, hits),
                },
            ],
            temperature: 0.2,
            stream: true,
        };

        let llm_api_key = self
            .llm_api_key
            .as_deref()
            .ok_or_else(|| missing_config("LLM_API_KEY is required for ask operations"))?;
        let response = send_with_retry(
            || {
                self.client
                    .post(format!("{}/chat/completions", self.llm_base_url))
                    .bearer_auth(llm_api_key)
                    .json(&request)
            },
            Retry::ConnectOnly,
        )?;

        let reader = BufReader::new(response);
        let mut full_content = String::new();
        let mut reasoning_filter = ReasoningFilter::default();
        let mut aborted = false;

        for line in reader.lines() {
            let line = line.map_err(|error| {
                upstream(format!("failed to read chat stream line: {error}"))
            })?;
            let line = line.trim();
            if line.is_empty() || !line.starts_with("data:") {
                continue;
            }
            let data = line.trim_start_matches("data:").trim();
            if data == "[DONE]" {
                break;
            }
            if let Ok(chunk) = serde_json::from_str::<ChatStreamResponse>(data)
                && let Some(choice) = chunk.choices.first()
                && let Some(delta) = &choice.delta.content
            {
                // 部分推理模型会把思维链包在 <think>...</think> 里，
                // 这些内容不应展示给最终用户，需要在 token 级别剥离。
                if let Some(visible) = reasoning_filter.push(delta) {
                    full_content.push_str(&visible);
                    if !on_token(&visible) {
                        aborted = true;
                        break;
                    }
                }
            }
        }

        if !aborted && let Some(visible) = reasoning_filter.finish() {
            on_token(&visible);
            full_content.push_str(&visible);
        }

        Ok(full_content)
    }
}

/// 逐 token 剥离 `<think>...</think>` 思维链。
///
/// 采用增量状态机而非事后替换，因为流式输出要求每收到一段就立即展示：
/// - 进入 `<think>` 后丢弃后续内容
/// - 遇到 `</think>` 后恢复正常输出
/// - 为避免标签被拆散在多个 token 中，缓冲区保留可能是标签前缀的尾部
#[derive(Default)]
struct ReasoningFilter {
    buffer: String,
    inside: bool,
}

const OPEN_TAG: &str = "<think>";
const CLOSE_TAG: &str = "</think>";

impl ReasoningFilter {
    /// 追加一段增量内容，返回可安全展示的部分。
    fn push(&mut self, delta: &str) -> Option<String> {
        self.buffer.push_str(delta);
        let mut out = String::new();

        loop {
            if self.inside {
                match self.buffer.find(CLOSE_TAG) {
                    Some(position) => {
                        self.buffer.drain(..position + CLOSE_TAG.len());
                        self.inside = false;
                    }
                    None => {
                        // 只保留可能是 `</think>` 前缀的尾部，其余内容整体丢弃。
                        // 注意 `truncate` 是「保留头部」，这里需要「保留尾部」，
                        // 因此必须用 drain 从头部清掉多余部分。
                        let keep = partial_tag_suffix(&self.buffer, CLOSE_TAG);
                        let discard = self.buffer.len() - keep;
                        self.buffer.drain(..discard);
                        break;
                    }
                }
            } else {
                match self.buffer.find(OPEN_TAG) {
                    Some(position) => {
                        out.push_str(&self.buffer[..position]);
                        self.buffer.drain(..position + OPEN_TAG.len());
                        self.inside = true;
                    }
                    None => {
                        // 保留可能是 `<think>` 前缀的尾部，其余直接输出。
                        let keep = partial_tag_suffix(&self.buffer, OPEN_TAG);
                        let visible_len = self.buffer.len() - keep;
                        out.push_str(&self.buffer[..visible_len]);
                        self.buffer.drain(..visible_len);
                        break;
                    }
                }
            }
        }

        if out.is_empty() { None } else { Some(out) }
    }

    /// 流结束时吐出缓冲区中剩余的可展示内容。
    fn finish(&mut self) -> Option<String> {
        let remaining = std::mem::take(&mut self.buffer);
        if self.inside || remaining.is_empty() {
            None
        } else {
            Some(remaining)
        }
    }
}

/// 计算 buffer 尾部与目标标签前缀匹配的最大长度，用于流式保留。
///
/// 必须只在**字符边界**上取后缀：中文是多字节字符，按字节切片会越界 panic。
fn partial_tag_suffix(buffer: &str, tag: &str) -> usize {
    // 逐字符从尾部累积，同时对比标签的对应前缀。
    let tag_chars: Vec<char> = tag.chars().collect();
    let buffer_chars: Vec<char> = buffer.chars().collect();
    let max = tag_chars.len().min(buffer_chars.len());

    for candidate in (1..=max).rev() {
        let suffix = &buffer_chars[buffer_chars.len() - candidate..];
        let prefix = &tag_chars[..candidate];
        if suffix
            .iter()
            .zip(prefix)
            .all(|(a, b)| a.eq_ignore_ascii_case(b))
        {
            // 返回对应的字节长度，供 truncate 使用。
            return buffer
                .char_indices()
                .rev()
                .take(candidate)
                .last()
                .map(|(index, _)| buffer.len() - index)
                .unwrap_or(0);
        }
    }
    0
}

/// 构造带响应体内容的 HTTP 错误。
///
/// 服务端拒绝请求时（如维度不被模型支持）正文里才有原因，
/// 只报状态码会让排查无从下手，因此把正文一并带出。
fn status_error(response: reqwest::blocking::Response) -> anyhow::Error {
    let status = response.status();
    let body = response.text().unwrap_or_default();
    let body = body.trim();
    if body.is_empty() {
        upstream(format!("API request returned an error status: {status}"))
    } else {
        upstream(format!("API request returned an error status {status}: {body}"))
    }
}

/// 传输层错误的重试策略。
///
/// 状态码类错误（429 / 5xx）在两种策略下都会重试：服务端已经明确拒绝，
/// 重发不会造成重复副作用。区别只在传输层错误上。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Retry {
    /// 幂等请求（Embedding）：任何传输错误都可以重发。
    Transport,
    /// 有副作用的请求（Chat）：只在连接尚未建立时重试。
    ///
    /// 请求一旦可能已经送达服务端，重发会让上游重复生成（并可能重复计费）；
    /// 读超时、连接中断这类「不确定是否送达」的错误直接上报。
    ConnectOnly,
}

/// 支持针对 429（限流）及 5xx（服务端错误）自动进行指数退避重试的通用发包函数
fn send_with_retry<F>(
    mut build_req: F,
    retry: Retry,
) -> Result<reqwest::blocking::Response>
where
    F: FnMut() -> reqwest::blocking::RequestBuilder,
{
    const MAX_RETRIES: u32 = 3;
    let mut attempt = 0;
    loop {
        let res = build_req().send();
        match res {
            Ok(resp) => {
                let status = resp.status();
                if status.is_success() {
                    return Ok(resp);
                }
                if (status.as_u16() == 429 || status.is_server_error()) && attempt < MAX_RETRIES {
                    attempt += 1;
                    let backoff = Duration::from_millis(500 * (1 << attempt));
                    std::thread::sleep(backoff);
                    continue;
                }
                return Err(status_error(resp));
            }
            Err(err) => {
                let retryable = retry == Retry::Transport || err.is_connect();
                if retryable && attempt < MAX_RETRIES {
                    attempt += 1;
                    let backoff = Duration::from_millis(500 * (1 << attempt));
                    std::thread::sleep(backoff);
                    continue;
                }
                return Err(upstream(format!("API request failed: {err}")));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedding_request_omits_dimensions_when_unset() {
        let request = EmbeddingRequest {
            model: "m",
            input: &["a".to_owned()],
            dimensions: None,
        };
        let body = serde_json::to_string(&request).unwrap();
        assert!(!body.contains("dimensions"), "body was {body}");
    }

    #[test]
    fn embedding_request_includes_dimensions_when_set() {
        let request = EmbeddingRequest {
            model: "m",
            input: &["a".to_owned()],
            dimensions: Some(2048),
        };
        let body = serde_json::to_string(&request).unwrap();
        assert!(body.contains("\"dimensions\":2048"), "body was {body}");
    }

    fn collect(chunks: &[&str]) -> String {
        let mut filter = ReasoningFilter::default();
        let mut out = String::new();
        for chunk in chunks {
            if let Some(visible) = filter.push(chunk) {
                out.push_str(&visible);
            }
        }
        if let Some(rest) = filter.finish() {
            out.push_str(&rest);
        }
        out
    }

    #[test]
    fn plain_content_passes_through() {
        assert_eq!(collect(&["你好", "，世界"]), "你好，世界");
    }

    #[test]
    fn reasoning_block_is_stripped() {
        let out = collect(&["<think>内部思考</think>最终答案"]);
        assert_eq!(out, "最终答案");
    }

    #[test]
    fn reasoning_split_across_tokens_is_stripped() {
        // 真实流式场景中标签会被拆成多个 token。
        let out = collect(&["<thi", "nk>想很", "久</thi", "nk>答案", "在这里"]);
        assert_eq!(out, "答案在这里");
    }

    #[test]
    fn content_after_reasoning_is_preserved() {
        let out = collect(&["开场", "<think>思考</think>", "结论"]);
        assert_eq!(out, "开场结论");
    }

    #[test]
    fn unclosed_reasoning_discards_tail() {
        let out = collect(&["答案先出现", "<think>未闭合的思考"]);
        assert_eq!(out, "答案先出现");
    }

    #[test]
    fn text_resembling_partial_tag_is_eventually_flushed() {
        let out = collect(&["a<", "b"]);
        assert_eq!(out, "a<b");
    }
}
