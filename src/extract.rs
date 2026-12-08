//! 文档文本抽取：把 PDF / Word 这类二进制容器还原成纯文本，再交给既有的切块管线。
//!
//! 抽取只负责「还原文本」，不碰切块、向量与检索：下游对源文件格式完全无感知。
//!
//! # 选型依据（均为本机实测，不是推断）
//!
//! - **PDF → `pdf-extract`**：中文 PDF 普遍是 CID 字体 + CMap 映射，实测样本里
//!   康熙部首（`⾕` U+2F95）出现 119 次，必须有 `adobe-cmap-parser` 才能正确还原；
//!   自己用 `lopdf` 手写会在中文上翻车。
//! - **DOCX → 自写 `zip` + `roxmltree`**：OOXML 取文本就是解压 `word/document.xml`
//!   后走一遍只读 DOM。实测比通用 Word 库快一个量级（0.2 ms vs 5.6 ms），
//!   依赖少 13 个。
//! - **DOC → `rwml`（关闭默认特性）**：MS-DOC 的 piece table + CFB 复合文档自己实现
//!   容易踩 Unicode 压缩位（`fCompressed`）的坑；关掉它的 docx 特性后只多 6 个依赖。
//!
//! 三者都由 Cargo feature 控制，`--no-default-features` 可退回只支持纯文本的最小二进制。
//!
//! # 必须做后处理
//!
//! 抽取器输出不能直接入库：
//! - 实测真实 PDF 的输出里含 NUL 字节，会污染 SQLite 的 TEXT 列与 FTS5 索引；
//! - 康熙部首不归一化时，`⾕歌` 与查询词 `谷歌` 在 FTS5 里永远对不上，中文一路退化为纯向量召回。
//!
//! 因此对**抽取得到的文本**统一做控制字符清理 + NFKC + 空行压缩。
//! `.md` / `.txt` **不做任何改写**，保持与历史行为逐字节一致。

use std::path::Path;

use anyhow::{Context, Result, bail};

/// 单个二进制文档允许读取的最大字节数。
///
/// PDF 抽取的峰值内存约为文件大小的 40 倍（实测 1.4 MB → 88 MB RSS，其中约 34 MB
/// 是进程与词表基线）。不设上限时，一个畸形大文件就能把索引进程顶到 OOM。
pub const MAX_EXTRACT_BYTES: u64 = 64 * 1024 * 1024;

/// 判定「抽取不到有效文本」的最小可见字符数。
///
/// 低于此值按扫描件 / 空白页处理：PDF 里的纯空格、零宽字符都会产生「有输出但没内容」
/// 的假象，必须拦在入库之前，否则库里会多出一堆检索不到、却占着 `list` 的空文档。
pub const MIN_VISIBLE_CHARS: usize = 8;

/// 文档来源类型：写入 `doc_metadata.source_type`，供检索结果标注「抽取文本」。
pub const SOURCE_TYPE_LOCAL: &str = "local_file";
pub const SOURCE_TYPE_EXTRACTED: &str = "extracted_document";

/// 支持的文档格式。故意用枚举而不是 trait：格式只有 5 种且固定，
/// 枚举让「新增格式要改哪几处」在编译期就暴露出来。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Markdown,
    PlainText,
    Pdf,
    Docx,
    Doc,
}

impl Format {
    /// 全部受支持格式。顺序即错误信息里列出的顺序。
    pub const ALL: [Format; 5] = [
        Format::Markdown,
        Format::PlainText,
        Format::Pdf,
        Format::Docx,
        Format::Doc,
    ];

    /// 按扩展名识别格式（大小写不敏感）。无法识别时返回 `None`。
    pub fn from_path(path: &Path) -> Option<Format> {
        path.extension()
            .and_then(|extension| extension.to_str())
            .and_then(Format::from_extension)
    }

    /// 按扩展名（不含点）识别格式。
    pub fn from_extension(extension: &str) -> Option<Format> {
        match extension.to_ascii_lowercase().as_str() {
            "md" => Some(Format::Markdown),
            "txt" => Some(Format::PlainText),
            "pdf" => Some(Format::Pdf),
            "docx" => Some(Format::Docx),
            "doc" => Some(Format::Doc),
            _ => None,
        }
    }

    /// 该格式对应的扩展名（不含点）。
    pub fn extension(self) -> &'static str {
        match self {
            Format::Markdown => "md",
            Format::PlainText => "txt",
            Format::Pdf => "pdf",
            Format::Docx => "docx",
            Format::Doc => "doc",
        }
    }

    /// 写入 `doc_metadata.format` 的稳定标识。
    pub fn label(self) -> &'static str {
        match self {
            Format::Markdown => "markdown",
            Format::PlainText => "plain_text",
            Format::Pdf => "pdf",
            Format::Docx => "docx",
            Format::Doc => "doc",
        }
    }

    /// 是否需要先抽取再切块（即源文件不是文本）。
    pub fn is_extracted(self) -> bool {
        matches!(self, Format::Pdf | Format::Docx | Format::Doc)
    }

    /// 供错误信息与帮助文案使用的扩展名清单。
    ///
    /// 集中在一处生成，避免「实现支持的格式」与「报错说的格式」再次漂移。
    pub fn supported_extensions() -> String {
        Format::ALL
            .iter()
            .map(|format| format!(".{}", format.extension()))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// 抽取结果。
#[derive(Debug)]
pub enum Extracted {
    /// 可入库的文本（抽取格式已完成归一化）。
    Text(String),
    /// 解析成功但没有可用文本（例如扫描件、空白页）。附带给人看的原因。
    NoText { reason: String },
}

/// 把文件内容还原成可切块的文本。
///
/// `raw` 是文件的**原始字节**：调用方已经据此算过内容哈希，
/// 因此未变化的文件根本不会走到这里（不必为「判断变没变」先做一次昂贵抽取）。
pub fn extract(path: &Path, format: Format, raw: &[u8]) -> Result<Extracted> {
    let text = match format {
        // 纯文本原样返回：历史行为是逐字节入库，不做任何改写。
        Format::Markdown | Format::PlainText => std::str::from_utf8(raw)
            .with_context(|| format!("could not read UTF-8 text file {}", path.display()))?
            .to_owned(),
        Format::Pdf => normalize(&pdf_text(raw).with_context(|| extract_context(path, format))?),
        Format::Docx => normalize(&docx_text(raw).with_context(|| extract_context(path, format))?),
        Format::Doc => normalize(&doc_text(raw).with_context(|| extract_context(path, format))?),
    };

    // 只对抽取格式判空：`.md` / `.txt` 的空文件历史上就是合法文档（0 chunks 入库）。
    if format.is_extracted() && visible_chars(&text) < MIN_VISIBLE_CHARS {
        return Ok(Extracted::NoText {
            reason: "no extractable text (likely a scanned or blank document; OCR is not supported)"
                .to_owned(),
        });
    }
    Ok(Extracted::Text(text))
}

fn extract_context(path: &Path, format: Format) -> String {
    format!(
        "could not extract text from {} ({})",
        path.display(),
        format.label()
    )
}

/// 可见字符数：不含空白与控制字符。
fn visible_chars(text: &str) -> usize {
    text.chars()
        .filter(|ch| !ch.is_whitespace() && !ch.is_control())
        .count()
}

// ───────────────────────── 归一化 ─────────────────────────

/// 未启用任何抽取特性时的占位实现。
///
/// 此时 `pdf_text` / `docx_text` / `doc_text` 都会直接返回「未编译」错误，
/// `normalize` 实际不可达；保留它只是为了让 `extract` 的分支在任意 feature 组合下都能通过编译。
#[cfg(not(any(feature = "pdf", feature = "docx", feature = "doc")))]
fn normalize(text: &str) -> String {
    text.to_owned()
}

/// 抽取文本的统一后处理。
///
/// 1. `\r\n` / `\r` → `\n`；分页符（U+000C）→ `\n`；其余控制字符（含 NUL）丢弃。
///    **NUL 必须清掉**：它会污染 SQLite 的 TEXT 列与 FTS5 索引。
/// 2. 兼容字符还原：康熙部首（`⾕` → `谷`）、全角字母数字与表意空格。
///    不做这一步，PDF 里的中文在 FTS5 一路永远命中不了。
/// 3. 行尾空白与连续空行压缩，避免抽取器留下的空段落吃掉切块预算。
#[cfg(any(feature = "pdf", feature = "docx", feature = "doc"))]
fn normalize(text: &str) -> String {
    use unicode_normalization::UnicodeNormalization;

    let mut cleaned = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                cleaned.push('\n');
            }
            '\u{c}' => cleaned.push('\n'),
            '\n' | '\t' => cleaned.push(ch),
            ch if ch.is_control() => {}
            ch => cleaned.push(ch),
        }
    }

    let mut normalized = String::with_capacity(cleaned.len());
    for ch in cleaned.chars() {
        if let Some(ideograph) = crate::radicals::to_unified_ideograph(ch) {
            // 部首 → 统一表意文字。必须在 NFKC 之前：CJK 部首补充（⻛）没有兼容分解，
            // NFKC 还原不了，只有这张表能救。
            normalized.push(ideograph);
        } else if needs_compatibility_normalization(ch) {
            normalized.extend(ch.nfkc());
        } else {
            normalized.push(ch);
        }
    }
    collapse_blank_lines(&normalized)
}

/// 需要做兼容分解（NFKC）的字符区间。
///
/// 刻意**不**包含全角标点：整串 NFKC 会把 `，：；！？（）` 变成 ASCII 标点
/// （实测「第一段：这是中文测试，包含标点。」被转成「第一段:这是中文测试,包含标点。」），
/// 中文读起来变味，而这些标点对检索没有影响。逐字符处理还有一个好处：
/// 不会因为相邻字符组合而改变结果，行为可预测。
///
/// 部首区间（U+2E80–U+2FDF）保留在这里作为兜底：`radicals` 表覆盖 328 个码点，
/// 仍有少量缺口，缺口里的康熙部首靠 NFKC 还原。
#[cfg(any(feature = "pdf", feature = "docx", feature = "doc"))]
fn needs_compatibility_normalization(ch: char) -> bool {
    matches!(
        ch,
        '\u{3000}'              // 表意空格
        | '\u{2e80}'..='\u{2fdf}' // CJK 部首补充 + 康熙部首（PDF 里最常见的问题来源）
        | '\u{f900}'..='\u{faff}' // CJK 兼容表意文字
        | '\u{ff10}'..='\u{ff19}' // 全角数字
        | '\u{ff21}'..='\u{ff3a}' // 全角大写字母
        | '\u{ff41}'..='\u{ff5a}' // 全角小写字母
    )
}

/// 把连续空行压到最多一行，并去掉首尾空行。
#[cfg(any(feature = "pdf", feature = "docx", feature = "doc"))]
fn collapse_blank_lines(text: &str) -> String {    let mut lines: Vec<&str> = Vec::new();
    let mut blank_run = 0usize;
    for line in text.split('\n') {
        let trimmed = line.trim_end();
        if trimmed.trim().is_empty() {
            blank_run += 1;
            if blank_run > 1 {
                continue;
            }
            lines.push("");
        } else {
            blank_run = 0;
            lines.push(trimmed);
        }
    }
    lines.join("\n").trim_matches('\n').to_owned()
}

// ───────────────────────── PDF ─────────────────────────

#[cfg(feature = "pdf")]
fn pdf_text(raw: &[u8]) -> Result<String> {
    catch_panic(|| Ok(pdf_extract::extract_text_from_mem(raw)?)).context("pdf parser failed")
}

#[cfg(not(feature = "pdf"))]
fn pdf_text(_raw: &[u8]) -> Result<String> {
    bail!("PDF support is not compiled in (rebuild with the `pdf` feature)")
}

// ───────────────────────── DOCX ─────────────────────────

#[cfg(feature = "docx")]
const W_NS: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";

/// 从 `.docx`（OOXML）里取文本。
///
/// 只读 `word/document.xml` 与可选的 `word/styles.xml`：
/// - `w:t` 取文本，`w:p` / `w:tr` 断行，`w:tc` 用 ` | ` 分隔，`w:tab` / `w:br` 照原义；
/// - `w:pStyle` 指向标题样式时补 `#` 前缀，让下游切块仍能提取到标题元数据；
/// - 跳过 `mc:Fallback`：它与同级的 `mc:Choice` 内容重复，不跳过文本会出现两次；
/// - `w:instrText`（域代码）与 `w:delText`（修订删除内容）天然不匹配 `w:t`，不会被收进来。
#[cfg(feature = "docx")]
fn docx_text(raw: &[u8]) -> Result<String> {
    use std::collections::HashMap;
    use std::io::Cursor;

    let mut archive = zip::ZipArchive::new(Cursor::new(raw))
        .context("not a valid .docx package (not a ZIP archive)")?;

    // styles.xml 缺失或损坏都不致命：退化成没有标题的纯文本。
    // 注意 `roxmltree::Document` 借用输入字符串，所以必须在字符串还存活的作用域内取完结果。
    let headings: HashMap<String, usize> = match read_docx_part(&mut archive, "word/styles.xml") {
        Some(xml) => match roxmltree::Document::parse(&xml) {
            Ok(styles) => heading_levels(&styles),
            Err(_) => HashMap::new(),
        },
        None => HashMap::new(),
    };

    let xml = read_docx_part(&mut archive, "word/document.xml")
        .context("missing or unreadable word/document.xml")?;
    let document =
        roxmltree::Document::parse(&xml).context("word/document.xml is not well-formed XML")?;

    let mut out = String::new();
    walk_docx(document.root(), &headings, &mut out);
    Ok(out)
}

/// 读取 ZIP 里的一个 XML 部件；部件不存在或不是合法 UTF-8 时返回 `None`。
#[cfg(feature = "docx")]
fn read_docx_part(
    archive: &mut zip::ZipArchive<std::io::Cursor<&[u8]>>,
    name: &str,
) -> Option<String> {
    use std::io::Read;

    let mut part = archive.by_name(name).ok()?;
    let mut text = String::new();
    part.read_to_string(&mut text).ok()?;
    Some(text)
}

/// 建立 `styleId → 标题级别` 的映射。
///
/// OOXML 的标题样式名在不同语言版本下是 `heading 1` 或 `标题 1`，两种都认。
#[cfg(feature = "docx")]
fn heading_levels(styles: &roxmltree::Document) -> std::collections::HashMap<String, usize> {
    let mut map = std::collections::HashMap::new();
    for style in styles
        .descendants()
        .filter(|node| node.tag_name().name() == "style")
    {
        let Some(id) = style.attribute((W_NS, "styleId")) else {
            continue;
        };
        let Some(name) = style
            .children()
            .find(|child| child.tag_name().name() == "name")
            .and_then(|name| name.attribute((W_NS, "val")))
        else {
            continue;
        };
        let level = name
            .to_ascii_lowercase()
            .strip_prefix("heading ")
            .map(str::trim)
            .and_then(|rest| rest.parse::<usize>().ok())
            .or_else(|| {
                name.strip_prefix("标题 ")
                    .map(str::trim)
                    .and_then(|rest| rest.parse::<usize>().ok())
            });
        if let Some(level) = level.filter(|level| (1..=6).contains(level)) {
            map.insert(id.to_owned(), level);
        }
    }
    map
}

/// 深度优先遍历文档树，按标签名决定输出。
///
/// 表格按**行**组装而不是按遇到顺序拼接：单元格里的 `w:p` 也会断行，
/// 直接遍历会得到 `字段\n | 说明` 这种被拆碎的文本，检索与引用都不可用。
#[cfg(feature = "docx")]
fn walk_docx(
    node: roxmltree::Node,
    headings: &std::collections::HashMap<String, usize>,
    out: &mut String,
) {
    match node.tag_name().name() {
        // mc:AlternateContent 的兜底分支，与 Choice 内容重复。
        "Fallback" => return,
        "tr" => {
            let cells: Vec<String> = node
                .children()
                .filter(|child| child.tag_name().name() == "tc")
                .map(|cell| {
                    let mut text = String::new();
                    walk_docx(cell, headings, &mut text);
                    text.trim().to_owned()
                })
                .collect();
            out.push('\n');
            out.push_str(&cells.join(" | "));
            return;
        }
        "p" => {
            out.push('\n');
            let level = node
                .children()
                .find(|child| child.tag_name().name() == "pPr")
                .and_then(|properties| {
                    properties
                        .children()
                        .find(|child| child.tag_name().name() == "pStyle")
                })
                .and_then(|style| style.attribute((W_NS, "val")))
                .and_then(|id| headings.get(id).copied());
            if let Some(level) = level {
                out.push_str(&"#".repeat(level));
                out.push(' ');
            }
        }
        "t" => {
            for child in node.children() {
                if let Some(text) = child.text() {
                    out.push_str(text);
                }
            }
            return;
        }
        "tab" => out.push('\t'),
        "br" | "cr" => out.push('\n'),
        _ => {}
    }

    for child in node.children() {
        if child.is_element() {
            walk_docx(child, headings, out);
        }
    }
}

#[cfg(not(feature = "docx"))]
fn docx_text(_raw: &[u8]) -> Result<String> {
    bail!("DOCX support is not compiled in (rebuild with the `docx` feature)")
}

// ───────────────────────── DOC ─────────────────────────

#[cfg(feature = "doc")]
fn doc_text(raw: &[u8]) -> Result<String> {
    // 只取扁平文本：legacy .doc 的标题层级靠字体推断，不可靠，不做结构还原。
    catch_panic(|| Ok(rwml::extract_text(raw)?)).context("doc parser failed")
}

#[cfg(not(feature = "doc"))]
fn doc_text(_raw: &[u8]) -> Result<String> {
    bail!("DOC support is not compiled in (rebuild with the `doc` feature)")
}

// ───────────────────────── 兜底 ─────────────────────────

/// 把第三方解析器的 panic 转成普通错误。
///
/// 索引是批量任务：一个畸形 PDF 让整个进程崩掉，等于让一个坏文件挡住整批文档。
/// 仓库没有开启 `panic = "abort"`，所以 `catch_unwind` 可用。
/// 默认 panic hook 仍会把 panic 信息打到 stderr，便于定位问题文件。
///
/// 只给 PDF 与 `.doc` 用：`.docx` 走的是自己写的遍历（`zip` + `roxmltree`），
/// 解析失败一律返回 `Err`，不需要这层兜底。
#[cfg(any(feature = "pdf", feature = "doc"))]
fn catch_panic<F, T>(task: F) -> Result<T>
where
    F: FnOnce() -> Result<T> + std::panic::UnwindSafe,
{
    match std::panic::catch_unwind(task) {
        Ok(result) => result,
        Err(payload) => {
            let message = payload
                .downcast_ref::<&str>()
                .map(|text| (*text).to_owned())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown panic".to_owned());
            bail!("parser panicked: {message}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINIMAL_PDF: &[u8] = include_bytes!("../tests/fixtures/minimal.pdf");
    const EMPTY_PDF: &[u8] = include_bytes!("../tests/fixtures/empty.pdf");
    const BASIC_DOCX: &[u8] = include_bytes!("../tests/fixtures/basic.docx");
    const NESTED_TABLES_DOC: &[u8] = include_bytes!("../tests/fixtures/nested_tables.doc");

    #[test]
    fn extensions_are_recognized_case_insensitively() {
        assert_eq!(Format::from_path(Path::new("a.md")), Some(Format::Markdown));
        assert_eq!(Format::from_path(Path::new("a.TXT")), Some(Format::PlainText));
        assert_eq!(Format::from_path(Path::new("a.Pdf")), Some(Format::Pdf));
        assert_eq!(Format::from_path(Path::new("a.docx")), Some(Format::Docx));
        assert_eq!(Format::from_path(Path::new("a.DOC")), Some(Format::Doc));
        assert_eq!(Format::from_path(Path::new("a.png")), None);
        assert_eq!(Format::from_path(Path::new("noext")), None);
    }

    /// 错误信息里的扩展名清单必须与实际识别逻辑同源，否则会漂移。
    #[test]
    fn supported_extensions_match_recognition() {
        for format in Format::ALL {
            let extension = format.extension();
            assert_eq!(Format::from_extension(extension), Some(format));
            assert!(
                Format::supported_extensions().contains(&format!(".{extension}")),
                "{extension} 应出现在支持清单里"
            );
        }
        assert_eq!(
            Format::supported_extensions(),
            ".md, .txt, .pdf, .docx, .doc"
        );
    }

    #[test]
    fn only_binary_formats_are_marked_extracted() {
        assert!(!Format::Markdown.is_extracted());
        assert!(!Format::PlainText.is_extracted());
        assert!(Format::Pdf.is_extracted());
        assert!(Format::Docx.is_extracted());
        assert!(Format::Doc.is_extracted());
    }

    /// 纯文本必须逐字节原样返回：历史行为如此，改动会让存量库内容与源文件不一致。
    #[test]
    fn plain_text_is_returned_verbatim() {
        let raw = "第一行\r\n全角ＡＢＣ　空格\u{0}保留\n".as_bytes();
        let extracted = extract(Path::new("a.txt"), Format::PlainText, raw).unwrap();
        match extracted {
            Extracted::Text(text) => assert_eq!(text, "第一行\r\n全角ＡＢＣ　空格\u{0}保留\n"),
            Extracted::NoText { reason } => panic!("不应判空: {reason}"),
        }
    }

    #[test]
    fn non_utf8_text_is_an_error() {
        let error = extract(Path::new("a.md"), Format::Markdown, &[0xff, 0xfe, 0x00]).unwrap_err();
        assert!(
            error.to_string().contains("could not read UTF-8 text file"),
            "{error}"
        );
    }

    /// 空文本文件不是「无文本」：历史上就是 0 chunks 正常入库。
    #[test]
    fn empty_text_file_still_yields_text() {
        let extracted = extract(Path::new("a.md"), Format::Markdown, b"   \n\t ").unwrap();
        assert!(matches!(extracted, Extracted::Text(_)));
    }

    #[cfg(feature = "pdf")]
    #[test]
    fn pdf_text_is_extracted() {
        let extracted = extract(Path::new("a.pdf"), Format::Pdf, MINIMAL_PDF).unwrap();
        let Extracted::Text(text) = extracted else {
            panic!("应抽出文本");
        };
        assert!(text.contains("sidemem PDF extraction fixture."), "{text}");
        assert!(text.contains("Second line with ASCII text 12345."), "{text}");
    }

    /// 只有空白的 PDF 必须判为「无文本」，否则库里会多出检索不到的空文档。
    #[cfg(feature = "pdf")]
    #[test]
    fn blank_pdf_is_reported_as_no_text() {
        let extracted = extract(Path::new("a.pdf"), Format::Pdf, EMPTY_PDF).unwrap();
        match extracted {
            Extracted::NoText { reason } => assert!(reason.contains("OCR"), "{reason}"),
            Extracted::Text(text) => panic!("空白 PDF 不应产出文本: {text:?}"),
        }
    }

    /// 损坏文件必须是 `Err` 而不是 panic：批量索引不能被一个坏文件打断。
    #[cfg(feature = "pdf")]
    #[test]
    fn corrupt_pdf_is_an_error_not_a_panic() {
        let error = extract(Path::new("a.pdf"), Format::Pdf, b"%PDF-1.4\nnot really a pdf").unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("could not extract text from"), "{message}");
    }

    #[cfg(feature = "docx")]
    #[test]
    fn docx_text_headings_and_tables_are_extracted() {
        let extracted = extract(Path::new("a.docx"), Format::Docx, BASIC_DOCX).unwrap();
        let Extracted::Text(text) = extracted else {
            panic!("应抽出文本");
        };
        // 标题样式被还原成 Markdown 标题，供下游切块提取标题元数据。
        assert!(text.contains("# 项目文档标题"), "{text}");
        assert!(text.contains("## 小节标题"), "{text}");
        assert!(text.contains("第一段：这是中文测试，包含标点。"), "{text}");
        // 表格单元格用 | 分隔，行内保持一行。
        assert!(text.contains("字段 | 说明"), "{text}");
        assert!(text.contains("retry | 重试次数"), "{text}");
        assert!(text.contains("结尾段落 with English words."), "{text}");
        // mc:Fallback 与 mc:Choice 内容重复，只能出现一次。
        assert_eq!(text.matches("文本框内容").count(), 1, "{text}");
    }

    #[cfg(feature = "docx")]
    #[test]
    fn non_zip_docx_is_an_error() {
        let error = extract(Path::new("a.docx"), Format::Docx, b"definitely not a zip").unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("not a valid .docx package"), "{message}");
    }

    #[cfg(feature = "doc")]
    #[test]
    fn legacy_doc_text_is_extracted() {
        let extracted = extract(Path::new("a.doc"), Format::Doc, NESTED_TABLES_DOC).unwrap();
        let Extracted::Text(text) = extracted else {
            panic!("应抽出文本");
        };
        assert!(text.contains("Outer cell text"), "{text}");
        assert!(text.contains("Inner cell text"), "{text}");
    }

    #[cfg(feature = "doc")]
    #[test]
    fn corrupt_doc_is_an_error_not_a_panic() {
        let error =
            extract(Path::new("a.doc"), Format::Doc, b"\xd0\xcf\x11\xe0not a compound file").unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("could not extract text from"), "{message}");
    }

    /// 归一化必须清掉 NUL 与分页符：NUL 会污染 SQLite TEXT 与 FTS5。
    #[cfg(any(feature = "pdf", feature = "docx", feature = "doc"))]
    #[test]
    fn normalize_strips_control_characters() {
        let dirty = "a\u{0}b\u{c}c\u{1}d\r\ne";
        let clean = normalize(dirty);
        assert!(!clean.contains('\u{0}'), "{clean:?}");
        assert!(!clean.contains('\u{1}'), "{clean:?}");
        assert!(!clean.contains('\u{c}'), "{clean:?}");
        assert!(!clean.contains('\r'), "{clean:?}");
        assert_eq!(clean, "ab\ncd\ne");
    }

    /// 康熙部首必须还原成常用字，否则中文 FTS 召回直接落空。
    #[cfg(any(feature = "pdf", feature = "docx", feature = "doc"))]
    #[test]
    fn normalize_maps_kangxi_radicals_to_common_characters() {
        // 实测样本：PDF 抽取出的「⾕歌」而不是「谷歌」。
        assert_eq!(normalize("⾕歌账号⻛控"), "谷歌账号风控");
        // 全角字母数字与表意空格。
        assert_eq!(normalize("ＡＢＣ　１２３"), "ABC 123");
    }

    /// CJK 部首补充（U+2E80–U+2EFF）没有 NFKC 兼容分解，只能靠 `radicals` 表。
    /// 实测一份真实中文 PDF 里有 18 处 `⻛` / `⺠`，不还原则「风控」永远命中不了。
    #[cfg(any(feature = "pdf", feature = "docx", feature = "doc"))]
    #[test]
    fn normalize_maps_radical_supplement_characters() {
        assert_eq!(normalize("⻛控⻛险"), "风控风险");
        assert_eq!(normalize("⺠主"), "民主");
    }

    /// 中文全角标点必须原样保留：整串 NFKC 会把它们变成 ASCII 标点。
    #[cfg(any(feature = "pdf", feature = "docx", feature = "doc"))]
    #[test]
    fn normalize_keeps_fullwidth_punctuation() {
        let chinese = "第一段：这是中文测试，包含标点。（括号）与「引号」！";
        assert_eq!(normalize(chinese), chinese);
    }

    #[cfg(any(feature = "pdf", feature = "docx", feature = "doc"))]
    #[test]
    fn normalize_collapses_blank_lines_and_trims_edges() {
        let messy = "\n\n第一段\n\n\n\n第二段   \n\n";
        assert_eq!(normalize(messy), "第一段\n\n第二段");
    }

    #[test]
    fn visible_chars_ignores_whitespace_and_control_characters() {
        assert_eq!(visible_chars("  \n\t "), 0);
        assert_eq!(visible_chars("ab\u{0}c"), 3);
        assert_eq!(visible_chars("中文"), 2);
    }

    #[cfg(any(feature = "pdf", feature = "doc"))]
    #[test]
    fn panics_are_converted_into_errors() {
        let error = catch_panic(|| -> Result<String> { panic!("boom") }).unwrap_err();
        assert!(error.to_string().contains("parser panicked: boom"), "{error}");
    }
}
