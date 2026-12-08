//! 检索管线与结果渲染，CLI、MCP 与 Web 共用。
//!
//! 此前每个入口各写一份「校验模型 → 编码查询 → 混合检索」，改检索行为要动
//! 三处，且已经出现过漂移（Web 端曾把编码请求放进数据库锁内）。这里把顺序与
//! 文本渲染收敛成唯一实现，入口只决定结果怎么呈现。

use anyhow::Result;

use crate::{
    db::{Database, SearchHit},
    openai::OpenAi,
};

/// 校验数据库绑定的嵌入模型与当前客户端一致。
///
/// 单独暴露是因为 Web 端必须在数据库锁内做这一步，而编码查询要放在锁外。
pub fn validate_model(db: &Database, client: &OpenAi) -> Result<()> {
    db.validate_embedding_model(client.embedding_model())
}

/// 用已编码的查询执行混合检索。
pub fn retrieve(
    db: &Database,
    query: &str,
    embedding: &[f32],
    limit: usize,
) -> Result<Vec<SearchHit>> {
    db.search_hybrid(query, embedding, limit)
}

/// 完整检索管线：校验模型 → 编码查询 → 混合检索。
///
/// 适用于全程持有数据库所有权的入口（CLI / MCP）。Web 端把编码请求放在锁外，
/// 因此按 [`validate_model`] → 编码 → [`retrieve`] 分三步调用，检索语义一致。
pub fn search(db: &Database, client: &OpenAi, query: &str, limit: usize) -> Result<Vec<SearchHit>> {
    validate_model(db, client)?;
    let embedding = client.embed_one(query)?;
    retrieve(db, query, &embedding, limit)
}

/// 命中是否来自「先抽取再切块」的二进制文档（PDF / Word）。
///
/// 这类文档的行号指向**抽取出的文本**，不是源文件里的真实行；
/// 不标注的话，调用方会拿 `report.pdf:L42` 去 `read` 源文件，读到一堆二进制。
pub fn is_extracted(hit: &SearchHit) -> bool {
    hit.doc_metadata
        .get("source_type")
        .and_then(serde_json::Value::as_str)
        == Some(crate::extract::SOURCE_TYPE_EXTRACTED)
}

/// 命中的来源标注：`path:L12`、`path:L12-L20`，无行号信息时只有路径。
///
/// 抽取文档额外附带 `(extracted text)`，让 agent 知道行号不可直接用于读源文件。
pub fn hit_source(hit: &SearchHit) -> String {
    fn line(hit: &SearchHit, key: &str) -> Option<u64> {
        hit.chunk_metadata
            .get(key)
            .and_then(serde_json::Value::as_u64)
    }

    let base = match (line(hit, "start_line"), line(hit, "end_line")) {
        (Some(start), Some(end)) if start == end => format!("{}:L{start}", hit.path),
        (Some(start), Some(end)) => format!("{}:L{start}-L{end}", hit.path),
        _ => hit.path.clone(),
    };
    if is_extracted(hit) {
        format!("{base} (extracted text)")
    } else {
        base
    }
}

/// 把检索结果渲染成 CLI 与 MCP 共用的纯文本。
///
/// 输出完整原文，不做截断：两个入口都面向 agent 消费，截断会不可逆地丢失
/// 信息。纯关键词命中没有向量距离，如实标注为 `n/a`。
pub fn format_hits(hits: &[SearchHit]) -> String {
    hits.iter()
        .enumerate()
        .map(|(index, hit)| {
            let distance = match hit.distance {
                Some(value) => format!("{value:.4}"),
                None => "n/a".to_owned(),
            };
            format!(
                "{}. {} (distance {}, score {:.5})\n{}",
                index + 1,
                hit_source(hit),
                distance,
                hit.score,
                hit.content
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(path: &str, distance: Option<f64>, start: Option<u64>, end: Option<u64>) -> SearchHit {
        hit_with_source_type(path, distance, start, end, "local_file")
    }

    fn hit_with_source_type(
        path: &str,
        distance: Option<f64>,
        start: Option<u64>,
        end: Option<u64>,
        source_type: &str,
    ) -> SearchHit {
        let chunk_metadata = match (start, end) {
            (Some(start), Some(end)) => serde_json::json!({
                "start_line": start,
                "end_line": end,
            }),
            _ => serde_json::json!({}),
        };
        SearchHit {
            path: path.to_owned(),
            content: "片段正文".to_owned(),
            distance,
            score: 0.032_522,
            doc_metadata: serde_json::json!({ "source_type": source_type }),
            chunk_metadata,
        }
    }

    #[test]
    fn source_uses_line_range_when_available() {
        assert_eq!(
            hit_source(&hit("/a.md", None, Some(1), Some(1))),
            "/a.md:L1"
        );
        assert_eq!(
            hit_source(&hit("/a.md", None, Some(3), Some(9))),
            "/a.md:L3-L9"
        );
    }

    #[test]
    fn source_falls_back_to_plain_path() {
        assert_eq!(hit_source(&hit("/a.md", None, None, None)), "/a.md");
    }

    /// 抽取文档的行号指向抽取文本而不是源文件，必须显式标注。
    #[test]
    fn extracted_documents_are_marked_in_the_source_label() {
        let extracted = hit_with_source_type(
            "/a/report.pdf",
            Some(0.1),
            Some(2),
            Some(4),
            crate::extract::SOURCE_TYPE_EXTRACTED,
        );
        assert_eq!(
            hit_source(&extracted),
            "/a/report.pdf:L2-L4 (extracted text)"
        );
        assert!(is_extracted(&extracted));
        assert!(!is_extracted(&hit("/a.md", None, Some(1), Some(1))));
        // 没有行号时也要标注。
        let no_lines = hit_with_source_type(
            "/a/report.doc",
            None,
            None,
            None,
            crate::extract::SOURCE_TYPE_EXTRACTED,
        );
        assert_eq!(hit_source(&no_lines), "/a/report.doc (extracted text)");
    }

    /// 元数据里没有 `source_type` 的旧数据不能被误判成抽取文档。
    #[test]
    fn missing_source_type_is_not_treated_as_extracted() {
        let mut legacy = hit("/a.md", None, Some(1), Some(1));
        legacy.doc_metadata = serde_json::json!({});
        assert!(!is_extracted(&legacy));
        assert_eq!(hit_source(&legacy), "/a.md:L1");
    }

    /// 纯关键词命中没有真实向量距离，渲染成 `n/a` 而不是伪造的数值。
    #[test]
    fn keyword_only_hits_render_distance_as_na() {
        let rendered = format_hits(&[hit("/a.md", None, Some(1), Some(1))]);
        assert!(rendered.contains("distance n/a"), "{rendered}");
    }

    #[test]
    fn vector_hits_show_distance_and_score() {
        let rendered = format_hits(&[hit("/a.md", Some(0.123456), Some(2), Some(4))]);
        assert!(rendered.contains("1. /a.md:L2-L4"), "{rendered}");
        assert!(rendered.contains("distance 0.1235"), "{rendered}");
        assert!(rendered.contains("score 0.03252"), "{rendered}");
        assert!(rendered.contains("片段正文"), "{rendered}");
    }

    #[test]
    fn multiple_hits_are_numbered_in_order() {
        let rendered = format_hits(&[
            hit("/a.md", Some(0.1), Some(1), Some(1)),
            hit("/b.md", None, None, None),
        ]);
        let lines: Vec<&str> = rendered.lines().collect();
        assert!(lines[0].starts_with("1. /a.md:L1"));
        // 第二条以两行（标题行 + 正文行）的偏移出现。
        assert!(lines[2].starts_with("2. /b.md"), "{rendered}");
    }
}
