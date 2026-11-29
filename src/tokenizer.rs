//! 中文分词，供 FTS5 全文索引使用。
//!
//! 背景：SQLite 内置的 `unicode61` 分词器不切分连续中文，整段中文会被当作
//! 一个 token。于是「命令索引文档」只有整体一个词，搜「索引文档」命中 0，
//! 混合检索的中文一路退化为纯向量。
//!
//! 方案：用 jieba 在**写入与查询两侧**做一致的分词，把切出的词用空格连成
//! 一个字符串交给 FTS5。`unicode61` 对空格分隔的片段能正确建索引，中文
//! 关键词即可命中。
//!
//! 词典策略：主词典经 `default-dict` 压缩内嵌进二进制，不依赖外部文件，
//! 保持单文件分发。暂不支持用户自定义词典。

use std::sync::OnceLock;

use jieba_rs::Jieba;

/// 全局分词器。
///
/// `Jieba::new()` 首次构造约 100~150 ms（解压 + 建前缀树），必须复用；
/// 每次查询都新建会让 `search` 明显变慢。`OnceLock` 保证只初始化一次。
fn tokenizer() -> &'static Jieba {
    static JIEBA: OnceLock<Jieba> = OnceLock::new();
    JIEBA.get_or_init(Jieba::new)
}

/// 把文本切成以空格分隔的词序列，用于写入 FTS5 索引或构造查询。
///
/// 细节：
/// - 用 `hmm = true` 让未登录词（专有名词、新词）也能被切开
/// - 丢弃纯空白与纯标点的 token，避免产生无意义的索引项
/// - 英文单词与数字保持原样，不做大小写转换（由 FTS5 的 `unicode61` 负责）
///
/// 返回的字符串可直接作为 FTS5 的列内容；查询时可再拆成词用 `OR` 组合。
pub fn segment(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }

    let jieba = tokenizer();
    let mut tokens: Vec<&str> = Vec::new();

    for token in jieba.cut(text, true) {
        let word = token.word.trim();
        if word.is_empty() || is_punctuation_only(word) {
            continue;
        }
        tokens.push(word);
    }

    tokens.join(" ")
}

/// 提取可用于查询的词序列。
///
/// 与 [`segment`] 的区别：结果以 `Vec` 返回，便于调用方按需组合
/// （例如 FTS5 查询里用 `OR` 连接，提高召回）。
pub fn segment_words(text: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }

    tokenizer()
        .cut(text, true)
        .into_iter()
        .map(|token| token.word.trim())
        .filter(|word| !word.is_empty() && !is_punctuation_only(word))
        .map(str::to_owned)
        .collect()
}

/// 判断是否只由标点或符号组成。
fn is_punctuation_only(word: &str) -> bool {
    word.chars().all(|ch| {
        ch.is_ascii_punctuation()
            || matches!(
                ch,
                '。' | '，'
                    | '、'
                    | '；'
                    | '：'
                    | '？'
                    | '！'
                    | '“'
                    | '”'
                    | '‘'
                    | '’'
                    | '（'
                    | '）'
                    | '《'
                    | '》'
                    | '【'
                    | '】'
                    | '—'
                    | '…'
                    | '·'
                    | '「'
                    | '」'
                    | '『'
                    | '』'
            )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_input_yields_empty_output() {
        assert_eq!(segment(""), "");
        assert!(segment_words("").is_empty());
    }

    #[test]
    fn chinese_sentence_is_split_into_words() {
        let words = segment_words("先执行命令索引文档");
        assert!(words.len() > 1, "中文应被切成多个词，实际: {words:?}");
        assert!(
            words.contains(&"索引".to_owned()),
            "应切出「索引」，实际: {words:?}"
        );
        assert!(
            words.contains(&"文档".to_owned()),
            "应切出「文档」，实际: {words:?}"
        );
    }

    #[test]
    fn mixed_chinese_and_english_is_handled() {
        let words = segment_words("sidemem 是一个本地知识库");
        assert!(
            words.iter().any(|w| w == "sidemem"),
            "英文应保留: {words:?}"
        );
        assert!(
            words.contains(&"知识库".to_owned()),
            "应切出「知识库」: {words:?}"
        );
    }

    #[test]
    fn punctuation_only_tokens_are_dropped() {
        let words = segment_words("。，、！？");
        assert!(words.is_empty(), "纯标点不应产生词: {words:?}");
    }

    #[test]
    fn segment_joins_with_single_spaces() {
        let text = segment("嵌入模型与向量维度");
        assert!(!text.is_empty());
        assert!(!text.contains("  "), "不应出现连续空格: {text:?}");
        assert_eq!(text, text.trim());
    }

    #[test]
    fn numbers_and_symbols_are_preserved() {
        let words = segment_words("text-embedding-3-small 4096 维");
        assert!(
            words.iter().any(|w| w.contains("4096")),
            "数字应保留: {words:?}"
        );
    }

    #[test]
    fn query_words_match_index_words() {
        // 写入侧与查询侧必须使用同一分词，否则永远对不上。
        let indexed = segment("配置项优先级说明");
        let query = segment_words("优先级");
        assert!(
            query.iter().any(|w| indexed.split(' ').any(|t| t == w)),
            "查询词应能在索引串中找到: query={query:?} indexed={indexed:?}"
        );
    }
}
