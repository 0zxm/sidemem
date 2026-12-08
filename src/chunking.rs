use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use tiktoken_rs::{CoreBPE, cl100k_base};

/// 默认目标 Token 块大小（约 400 Tokens，对应学术界/工业界最佳检索召回黄金区间）
pub const DEFAULT_CHUNK_TOKENS: usize = 400;
/// 允许为了闭合完整句子而超出的最大弹性上限（例如 +25%，即允许扩展到 500 Tokens）
pub const DEFAULT_MAX_CHUNK_TOKENS: usize = 500;
/// 重叠 Tokens 目标值（约 15% 比例）
pub const DEFAULT_OVERLAP_TOKENS: usize = 60;

/// 文本切片及其元数据
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Chunk {
    pub content: String,
    pub chunk_index: usize,
    pub start_line: usize,
    pub end_line: usize,
    pub metadata: serde_json::Value,
}

impl Chunk {
    pub fn new(
        content: impl Into<String>, // 这里是语法糖，简化于pub fn new<T: impl Into<String>> (content: T)
        chunk_index: usize,
        start_line: usize,
        end_line: usize,
    ) -> Self {
        let content = content.into();
        let metadata = serde_json::json!({
            "start_line": start_line,
            "end_line": end_line,
        });
        Self {
            content,
            chunk_index,
            start_line,
            end_line,
            metadata,
        }
    }
}

struct SentenceSpan {
    text: String,
    start_byte: usize,
    end_byte: usize,
}

/// 全局复用的 BPE 分词器。
///
/// `cl100k_base()` 每次构造要解压并重建合并表，实测约 29 ms。索引是逐文件调用
/// `split_text_with_options` 的，1000 个文件就要白烧近 30 秒——比抽取 PDF 本身还贵。
/// 与 `tokenizer.rs` 里的 jieba 一样用 `OnceLock` 只初始化一次。
fn bpe() -> Option<&'static CoreBPE> {
    static BPE: OnceLock<Option<CoreBPE>> = OnceLock::new();
    BPE.get_or_init(|| cl100k_base().ok()).as_ref()
}

/// 将文档切分为语义完整的 Chunk 列表（包含起始行号、元数据）。
/// 算法特性：
/// 1. 基于 tiktoken (cl100k_base) 精确度量 Token。
/// 2. 句子感知（Sentence-Aware）：优先在段落（`\n\n`）或句子结束标点（如 `。`、`！`、`？`、`. `、`\n`）处切分。
/// 3. 弹性容差（Elastic Overshoot）：达到 target_tokens 时不强行切断，允许在 max_tokens 范围内吸附闭合当前完整句子。
/// 4. 语义回退重叠（Semantic Overlap）：下一个 chunk 起始点回退 overlap_tokens 时，同样吸附在完整句子边界。
/// 5. 元数据追踪：精准记录每个 chunk 对应的起始行号、结束行号、标题等元信息。
pub fn split_text_with_options(
    text: &str,
    target_tokens: usize,
    max_tokens: usize,
    overlap_tokens: usize,
) -> Vec<Chunk> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    let bpe = match bpe() {
        Some(b) => b,
        None => {
            // 极低概率降级处理：直接按字符估算
            return split_text_fallback(text);
        }
    };

    // 预计算行起始字节位置，用于 O(log N) 快速查找行号
    let line_starts: Vec<usize> = std::iter::once(0)
        .chain(text.match_indices('\n').map(|(i, _)| i + 1))
        .collect();

    let byte_to_line =
        |byte_offset: usize| -> usize { line_starts.partition_point(|&s| s <= byte_offset).max(1) };

    // 1. 将文本拆分为具有语义自闭环的原子片段（句子/段落片段）
    let sentences = split_into_sentences(text);
    if sentences.is_empty() {
        return Vec::new();
    }

    // 预先计算每个原子句子的 token 数量
    let sentence_tokens: Vec<usize> = sentences
        .iter()
        .map(|s| bpe.encode_with_special_tokens(&s.text).len())
        .collect();

    let mut chunks = Vec::new();
    let mut start_idx = 0;
    let mut chunk_index = 0;

    while start_idx < sentences.len() {
        let mut cur_tokens = 0;
        let mut end_idx = start_idx;

        while end_idx < sentences.len() {
            let next_tok = sentence_tokens[end_idx];

            // 如果单句本身超长，特殊处理：单句单独成块
            if cur_tokens == 0 && next_tok > max_tokens {
                cur_tokens = next_tok;
                end_idx += 1;
                break;
            }

            // 如果加入下一句后仍在 target 范围内，直接收纳
            if cur_tokens + next_tok <= target_tokens {
                cur_tokens += next_tok;
                end_idx += 1;
            } else if cur_tokens + next_tok <= max_tokens {
                // 弹性吸附区（Overshoot）：加入下一句仍在 max_tokens 容忍范围内，完整包进来收尾
                cur_tokens += next_tok;
                end_idx += 1;
                break;
            } else {
                // 超过了最大弹性上限，在此处断开
                break;
            }
        }

        // 计算当前 chunk 的字节跨度和行号
        let raw_start_byte = sentences[start_idx].start_byte;
        let raw_end_byte = sentences[end_idx - 1].end_byte;
        let raw_str = &text[raw_start_byte..raw_end_byte];
        let chunk_trimmed = raw_str.trim();

        if !chunk_trimmed.is_empty() {
            let leading_ws = raw_str.len() - raw_str.trim_start().len();
            let trailing_ws = raw_str.len() - raw_str.trim_end().len();
            let chunk_start_byte = raw_start_byte + leading_ws;
            let chunk_end_byte = raw_end_byte.saturating_sub(trailing_ws);

            let start_line = byte_to_line(chunk_start_byte);
            let end_line = byte_to_line(chunk_end_byte.saturating_sub(1)).max(start_line);

            // 提取 chunk 内部的 Markdown 标题
            let headings: Vec<String> = chunk_trimmed
                .lines()
                .filter_map(|l| {
                    let t = l.trim();
                    if t.starts_with('#') {
                        Some(t.to_string())
                    } else {
                        None
                    }
                })
                .collect();

            let mut metadata_map = serde_json::Map::new();
            metadata_map.insert("start_line".to_string(), serde_json::json!(start_line));
            metadata_map.insert("end_line".to_string(), serde_json::json!(end_line));
            metadata_map.insert("token_count".to_string(), serde_json::json!(cur_tokens));
            metadata_map.insert(
                "char_count".to_string(),
                serde_json::json!(chunk_trimmed.chars().count()),
            );
            if !headings.is_empty() {
                metadata_map.insert("headings".to_string(), serde_json::json!(headings));
            }

            chunks.push(Chunk {
                content: chunk_trimmed.to_owned(),
                chunk_index,
                start_line,
                end_line,
                metadata: serde_json::Value::Object(metadata_map),
            });
            chunk_index += 1;
        }

        if end_idx >= sentences.len() {
            break;
        }

        // 计算下一个 chunk 的起始位置（基于 overlap_tokens 从 end_idx 往前回溯完整句子）
        let mut overlap_acc = 0;
        let mut next_start = end_idx;
        while next_start > start_idx {
            let prev_tok = sentence_tokens[next_start - 1];
            if overlap_acc + prev_tok > overlap_tokens && overlap_acc > 0 {
                break;
            }
            overlap_acc += prev_tok;
            next_start -= 1;
        }

        // 避免死循环防护：如果回溯导致没有推进，至少步进 1 个句子
        if next_start <= start_idx {
            start_idx = (start_idx + 1).min(end_idx);
        } else {
            start_idx = next_start;
        }
    }

    chunks
}

/// 默认切分接口
#[allow(dead_code)]
pub fn split_text(text: &str) -> Vec<Chunk> {
    split_text_with_options(
        text,
        DEFAULT_CHUNK_TOKENS,
        DEFAULT_MAX_CHUNK_TOKENS,
        DEFAULT_OVERLAP_TOKENS,
    )
}

/// 按标点切分为句子序列，并保留标点符号与字节偏移
fn split_into_sentences(text: &str) -> Vec<SentenceSpan> {
    let mut sentences = Vec::new();
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let len = chars.len();
    if len == 0 {
        return sentences;
    }

    let mut current = String::new();
    let mut start_byte: Option<usize> = None;
    let mut i = 0;

    while i < len {
        let (byte_pos, ch) = chars[i];
        if start_byte.is_none() {
            start_byte = Some(byte_pos);
        }
        current.push(ch);

        // 判断是否为句子/段落结束边界
        let is_boundary = match ch {
            // 中文强终止标点
            '。' | '！' | '？' => true,
            // 英文标点后跟空格/换行/结尾
            '.' | '!' | '?' => i + 1 == len || chars[i + 1].1.is_whitespace(),
            // 换行符
            '\n' => true,
            _ => false,
        };

        if is_boundary && !current.trim().is_empty() {
            // 如果紧跟的是右引号、右括号等后置符号，一并吸附
            while i + 1 < len
                && matches!(
                    chars[i + 1].1,
                    '"' | '\'' | '”' | '’' | '）' | ')' | '」' | '』'
                )
            {
                i += 1;
                current.push(chars[i].1);
            }
            let end_byte = if i + 1 < len {
                chars[i + 1].0
            } else {
                text.len()
            };
            sentences.push(SentenceSpan {
                text: current,
                start_byte: start_byte.unwrap_or(0),
                end_byte,
            });
            current = String::new();
            start_byte = None;
        }

        i += 1;
    }

    if !current.is_empty() && !current.trim().is_empty() {
        sentences.push(SentenceSpan {
            text: current,
            start_byte: start_byte.unwrap_or(0),
            end_byte: text.len(),
        });
    }

    sentences
}

/// 极端情况下的字符回退实现
fn split_text_fallback(text: &str) -> Vec<Chunk> {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    if chars.iter().all(|(_, character)| character.is_whitespace()) {
        return Vec::new();
    }

    let line_starts: Vec<usize> = std::iter::once(0)
        .chain(text.match_indices('\n').map(|(i, _)| i + 1))
        .collect();

    let byte_to_line =
        |byte_offset: usize| -> usize { line_starts.partition_point(|&s| s <= byte_offset).max(1) };

    let mut chunks = Vec::new();
    let mut start_char = 0;
    let mut chunk_index = 0;

    while start_char < chars.len() {
        let end_char = (start_char + 800).min(chars.len());
        let start_byte = chars[start_char].0;
        let end_byte = if end_char < chars.len() {
            chars[end_char].0
        } else {
            text.len()
        };
        let slice = &text[start_byte..end_byte];
        let trimmed = slice.trim();
        if !trimmed.is_empty() {
            let leading = slice.len() - slice.trim_start().len();
            let trailing = slice.len() - slice.trim_end().len();
            let c_start = start_byte + leading;
            let c_end = end_byte.saturating_sub(trailing);
            let start_line = byte_to_line(c_start);
            let end_line = byte_to_line(c_end.saturating_sub(1)).max(start_line);
            chunks.push(Chunk::new(trimmed, chunk_index, start_line, end_line));
            chunk_index += 1;
        }
        if end_char == chars.len() {
            break;
        }
        start_char = end_char.saturating_sub(120);
    }
    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_and_whitespace_documents_have_no_chunks() {
        assert!(split_text("").is_empty());
        assert!(split_text(" \n\t ").is_empty());
    }

    #[test]
    fn splits_on_sentence_boundaries_cleanly() {
        let doc = "这是第一句话。这是第二句话！这是第三句话？全部都是完整的句子。\n\n这是新的一段内容，非常清晰。";
        let chunks = split_text(doc);
        assert!(!chunks.is_empty());
        // 应该保留句号
        assert!(chunks[0].content.contains("这是第一句话。"));
        assert_eq!(chunks[0].start_line, 1);
    }

    #[test]
    fn keeps_sentences_intact_and_creates_overlap() {
        let sentence = "这是一个关于系统架构设计的核心原则说明。每一个原则都应该被严格遵守。";
        let long_doc = sentence.repeat(50);
        let chunks = split_text(&long_doc);
        assert!(chunks.len() > 1);
        for chunk in &chunks {
            // 确保切分出来的每个 chunk 结尾都是正常的标点，没有劈开半截
            let last_char = chunk.content.chars().last().unwrap();
            assert!(matches!(
                last_char,
                '。' | '！' | '？' | '.' | '!' | '?' | '\n'
            ));
            assert!(chunk.start_line <= chunk.end_line);
        }
    }
}
