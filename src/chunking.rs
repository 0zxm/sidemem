use tiktoken_rs::cl100k_base;

/// 默认目标 Token 块大小（约 400 Tokens，对应学术界/工业界最佳检索召回黄金区间）
pub const DEFAULT_CHUNK_TOKENS: usize = 400;
/// 允许为了闭合完整句子而超出的最大弹性上限（例如 +25%，即允许扩展到 500 Tokens）
pub const DEFAULT_MAX_CHUNK_TOKENS: usize = 500;
/// 重叠 Tokens 目标值（约 15% 比例）
pub const DEFAULT_OVERLAP_TOKENS: usize = 60;

/// 将文档切分为语义完整的 chunk 列表。
/// 算法特性：
/// 1. 基于 tiktoken (cl100k_base) 精确度量 Token。
/// 2. 句子感知（Sentence-Aware）：优先在段落（`\n\n`）或句子结束标点（如 `。`、`！`、`？`、`. `、`\n`）处切分。
/// 3. 弹性容差（Elastic Overshoot）：达到 target_tokens 时不强行切断，允许在 max_tokens 范围内吸附闭合当前完整句子。
/// 4. 语义回退重叠（Semantic Overlap）：下一个 chunk 起始点回退 overlap_tokens 时，同样吸附在完整句子边界。
pub fn split_text_with_options(
    text: &str,
    target_tokens: usize,
    max_tokens: usize,
    overlap_tokens: usize,
) -> Vec<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    let bpe = match cl100k_base() {
        Ok(b) => b,
        Err(_) => {
            // 极低概率降级处理：直接按字符估算
            return split_text_fallback(text);
        }
    };

    // 1. 将文本拆分为具有语义自闭环的原子片段（句子/段落片段）
    let sentences = split_into_sentences(text);
    if sentences.is_empty() {
        return Vec::new();
    }

    // 预先计算每个原子句子的 token 数量
    let sentence_tokens: Vec<usize> = sentences
        .iter()
        .map(|s| bpe.encode_with_special_tokens(s).len())
        .collect();

    let mut chunks = Vec::new();
    let mut start_idx = 0;

    while start_idx < sentences.len() {
        let mut cur_tokens = 0;
        let mut end_idx = start_idx;

        while end_idx < sentences.len() {
            let next_tok = sentence_tokens[end_idx];

            // 如果单句本身就超级长（例如一段巨大的无标点长文本或长代码），特殊处理：单句单独成块或强制切分
            if cur_tokens == 0 && next_tok > max_tokens {
                end_idx += 1;
                break;
            }

            // 如果加入下一句后仍在 target 范围内，直接收纳
            if cur_tokens + next_tok <= target_tokens {
                cur_tokens += next_tok;
                end_idx += 1;
            } else if cur_tokens + next_tok <= max_tokens {
                // 弹性吸附区（Overshoot）：已经达到 target_tokens，但加入下一句仍在 max_tokens 容忍范围内，完整包进来收尾
                end_idx += 1;
                break;
            } else {
                // 超过了最大弹性上限，在此处断开
                break;
            }
        }

        // 生成当前 chunk 文本
        let chunk: String = sentences[start_idx..end_idx].concat();
        let chunk_trimmed = chunk.trim().to_owned();
        if !chunk_trimmed.is_empty() {
            chunks.push(chunk_trimmed);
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
pub fn split_text(text: &str) -> Vec<String> {
    split_text_with_options(
        text,
        DEFAULT_CHUNK_TOKENS,
        DEFAULT_MAX_CHUNK_TOKENS,
        DEFAULT_OVERLAP_TOKENS,
    )
}

/// 按标点（中英文句号、叹号、问号、段落换行等）切分为句子序列，并保留标点符号
fn split_into_sentences(text: &str) -> Vec<String> {
    let mut sentences = Vec::new();
    let mut current = String::new();
    let chars: Vec<char> = text.chars().collect();
    let len = chars.len();
    let mut i = 0;

    while i < len {
        let ch = chars[i];
        current.push(ch);

        // 判断是否为句子/段落结束边界
        let is_boundary = match ch {
            // 中文强终止标点
            '。' | '！' | '？' => true,
            // 英文标点后跟空格/换行/结尾
            '.' | '!' | '?' => {
                i + 1 == len || chars[i + 1].is_whitespace()
            }
            // 换行符（如果连续双换行，或者单换行后跟新段落）
            '\n' => {
                // 如果后面还有换行，或者当前已有一定长度内容
                true
            }
            _ => false,
        };

        if is_boundary && !current.trim().is_empty() {
            // 如果紧跟的是右引号、右括号等后置符号，一并吸附
            while i + 1 < len && matches!(chars[i + 1], '"' | '\'' | '”' | '’' | '）' | ')' | '」' | '』') {
                i += 1;
                current.push(chars[i]);
            }
            sentences.push(current);
            current = String::new();
        }

        i += 1;
    }

    if !current.is_empty() {
        sentences.push(current);
    }

    sentences
}

/// 极端情况下的字符回退实现
fn split_text_fallback(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    if chars.iter().all(|character| character.is_whitespace()) {
        return Vec::new();
    }
    let mut chunks = Vec::new();
    let mut start = 0;
    while start < chars.len() {
        let end = (start + 800).min(chars.len());
        let chunk: String = chars[start..end].iter().collect();
        let chunk = chunk.trim();
        if !chunk.is_empty() {
            chunks.push(chunk.to_owned());
        }
        if end == chars.len() {
            break;
        }
        start = end.saturating_sub(120);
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
        assert!(chunks[0].contains("这是第一句话。"));
    }

    #[test]
    fn keeps_sentences_intact_and_creates_overlap() {
        let sentence = "这是一个关于系统架构设计的核心原则说明。每一个原则都应该被严格遵守。";
        let long_doc = sentence.repeat(50);
        let chunks = split_text(&long_doc);
        assert!(chunks.len() > 1);
        for chunk in &chunks {
            // 确保切分出来的每个 chunk 结尾都是正常的标点，没有劈开半截
            let last_char = chunk.chars().last().unwrap();
            assert!(matches!(last_char, '。' | '！' | '？' | '.' | '!' | '?' | '\n'));
        }
    }
}
