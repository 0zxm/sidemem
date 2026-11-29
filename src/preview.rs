//! 文本预览截断。
//!
//! 检索命中的 chunk 可能很长（默认 400~500 tokens），整段塞进页面会把结果
//! 列表撑得难以阅读。Web 端默认只展示截断后的预览，并提供「展开全文」。
//!
//! CLI 不走这条路径：它的 stdout 面向 agent 消费，输出完整原文，避免截断
//! 不可逆地丢失信息。

/// 默认预览长度（字符数，非字节）。
///
/// 取 220：大致相当于中文 4~5 行，足够判断片段是否相关，又不至于淹没结果列表。
pub const DEFAULT_PREVIEW_CHARS: usize = 220;

/// 截断结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preview {
    pub text: String,
    pub truncated: bool,
    pub total_chars: usize,
}

impl Preview {
    /// 被省略的字符数。
    ///
    /// 保留为公开接口：Web 端目前直接用 `total_chars` 与渲染后的长度自行计算，
    /// 但调用方需要「省略了多少字」时不必重复实现。
    #[allow(dead_code)]
    pub fn omitted_chars(&self) -> usize {
        self.total_chars.saturating_sub(self.text.chars().count())
    }
}

/// 按**字符**截断文本。
///
/// 之所以不用字节切片：中文一个字占 3 字节，按字节切会切在多字节字符中间
/// 导致 panic 或产生乱码。`chars()` 天然按字符边界处理。
///
/// 截断后会去掉末尾多余的空白，避免出现「文字 + 空格 + 省略号」的别扭显示。
pub fn truncate(text: &str, max_chars: usize) -> Preview {
    let total_chars = text.chars().count();

    if total_chars <= max_chars {
        return Preview {
            // to_owned()函数是将一个被借用的数据返回一份拥有所有权的数据，这里一般是通过clone Trait来实现的
            text: text.to_owned(),
            truncated: false,
            total_chars,
        };
    }

    // take()函数将原本返回任意元素的迭代器改成返回前n个元素的迭代器
    let taken: String = text.chars().take(max_chars).collect();
    let text = taken.trim_end().to_owned();

    Preview {
        text,
        truncated: true,
        total_chars,
    }
}

/// 使用默认长度截断。
pub fn truncate_default(text: &str) -> Preview {
    truncate(text, DEFAULT_PREVIEW_CHARS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_text_is_returned_untouched() {
        let preview = truncate_default("短文本");
        assert_eq!(preview.text, "短文本");
        assert!(!preview.truncated);
        assert_eq!(preview.total_chars, 3);
        assert_eq!(preview.omitted_chars(), 0);
    }

    #[test]
    fn exact_length_is_not_marked_truncated() {
        let text = "a".repeat(10);
        let preview = truncate(&text, 10);
        assert!(!preview.truncated);
        assert_eq!(preview.text, text);
    }

    #[test]
    fn chinese_text_truncates_by_character_not_byte() {
        // 中文按字节算会远大于字符数；若实现用字节切片，这里会 panic 或乱码。
        let text = "这是一个用于验证中文按字符截断的句子。".repeat(20);
        let preview = truncate(&text, 30);

        assert!(preview.truncated);
        assert_eq!(preview.text.chars().count(), 30, "应恰好保留 30 个字符");
        assert_eq!(preview.total_chars, text.chars().count());
        assert!(
            preview
                .text
                .chars()
                .all(|c| c == '。' || c.is_ascii() || !c.is_control())
        );
        // 输出必须是合法 UTF-8（能构造出 String 本身已保证，这里再断言无替换字符）
        assert!(!preview.text.contains('\u{FFFD}'));
    }

    #[test]
    fn trailing_whitespace_is_trimmed_after_truncation() {
        let text = format!("{}   后续内容", "x".repeat(10));
        let preview = truncate(&text, 12);
        assert!(preview.truncated);
        assert!(!preview.text.ends_with(' '), "截断后不应残留尾部空白");
    }

    #[test]
    fn zero_limit_yields_empty_preview() {
        let preview = truncate("内容", 0);
        assert!(preview.truncated);
        assert_eq!(preview.text, "");
        assert_eq!(preview.total_chars, 2);
    }

    #[test]
    fn omitted_chars_is_computed_from_characters() {
        let text = "上海话怎么用".repeat(10); // 60 个字
        let preview = truncate(&text, 20);
        assert_eq!(preview.total_chars, 60);
        assert_eq!(preview.omitted_chars(), 40);
    }
}
