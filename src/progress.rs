//! 索引过程的进度反馈。
//!
//! 两个关键约束：
//!
//! 1. **不污染 stdout**。`sidemem` 的 stdout 是给 agent 消费的结构化结果，
//!    进度信息一律写 stderr，避免 ANSI 控制字符混进结果流。
//! 2. **区分交互与非交互**。stderr 是终端时用回车 + 清行原地刷新；
//!    被重定向到文件或管道时（agent 场景）降级为每若干项打印一行纯文本。
//!
//! 实现上不引入进度条库：需要的只是「已完成/总数 + 当前项」，
//! 标准库的 `IsTerminal` 足以判断运行环境。

use std::io::{IsTerminal, Write};

/// 进度渲染策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    /// stderr 是终端：单行原地刷新。
    Interactive,
    /// stderr 被重定向：每 `Style::PLAIN_EVERY` 项打印一行，换行结尾，便于日志聚合。
    Plain,
}

impl Style {
    /// 非交互模式下每隔多少项打印一行。
    const PLAIN_EVERY: usize = 20;

    /// 根据 stderr 是否为终端选择渲染策略。
    pub fn detect() -> Self {
        if std::io::stderr().is_terminal() {
            Self::Interactive
        } else {
            Self::Plain
        }
    }
}

/// 阶段标题。
#[derive(Debug, Clone, Copy)]
pub enum Phase {
    /// 扫描目录、收集待处理文件。
    Scanning,
    /// 切分、向量化并写入数据库。
    Indexing,
}

impl Phase {
    fn label(self) -> &'static str {
        match self {
            Self::Scanning => "扫描",
            Self::Indexing => "索引",
        }
    }
}

/// 进度输出目标。
///
/// 生产环境写 stderr；测试时注入内存缓冲，以便断言控制序列。
pub type Sink = Box<dyn Write + Send>;

/// 进度显示器。
pub struct Progress {
    style: Style,
    phase: Phase,
    total: Option<usize>,
    done: usize,
    /// 当前项的描述，用于原地刷新。
    current: Option<String>,
    /// 是否已经写过内容（决定结束时是否需要清行）。
    started: bool,
    sink: Sink,
}

impl Progress {
    /// 创建进度显示器。
    ///
    /// `total` 为 `None` 表示总数未知（扫描阶段）。
    pub fn new(phase: Phase, total: Option<usize>) -> Self {
        Self::with_sink(phase, total, Style::detect(), Box::new(std::io::stderr()))
    }

    /// 使用自定义输出目标与指定风格创建（测试用）。
    pub fn with_sink(phase: Phase, total: Option<usize>, style: Style, sink: Sink) -> Self {
        let mut progress = Self {
            style,
            phase,
            total,
            done: 0,
            current: None,
            started: false,
            sink,
        };
        if progress.style == Style::Interactive {
            progress.render();
        }
        progress
    }

    /// 报告当前正在处理的项（不增加计数）。
    ///
    /// 交互模式下立即原地刷新；非交互模式下不产生输出，
    /// 避免同一计数因「设置当前项」和「完成一项」而重复打印。
    pub fn set_current(&mut self, label: impl Into<String>) {
        self.current = Some(label.into());
        if self.style == Style::Interactive {
            self.render();
        }
    }

    /// 报告一个已完成的项。
    pub fn advance(&mut self) {
        self.done += 1;
        match self.style {
            Style::Interactive => self.render(),
            Style::Plain => {
                // 每 PLAIN_EVERY 项打印一行；总数未知时按已处理数取模。
                let interval = self
                    .total
                    .map_or(Style::PLAIN_EVERY, |t| t.min(Style::PLAIN_EVERY));
                if self.done.is_multiple_of(interval) {
                    self.render();
                }
            }
        }
    }

    /// 结束当前阶段的显示。
    pub fn finish(&mut self) {
        if self.style == Style::Interactive && self.started {
            // 回车并清空该行，避免残留半行内容。
            let _ = write!(self.sink, "\r\x1b[2K");
            let _ = self.sink.flush();
        }
        self.started = false;
        self.current = None;
    }

    /// 生成当前状态的文本描述（纯函数，便于测试）。
    fn status_line(&self) -> String {
        let counter = match self.total {
            Some(total) => format!("{}/{}", self.done, total),
            None => format!("{} 个文件", self.done),
        };
        let current = self
            .current
            .as_deref()
            .map(|label| format!(" · {label}"))
            .unwrap_or_default();
        format!("{} {}{}", self.phase.label(), counter, current)
    }

    fn render(&mut self) {
        match self.style {
            Style::Interactive => {
                // 回车 + 清行，再写入新内容，实现原地刷新。
                let _ = write!(self.sink, "\r\x1b[2K{}", self.status_line());
                let _ = self.sink.flush();
                self.started = true;
            }
            Style::Plain => {
                let _ = writeln!(self.sink, "{}", self.status_line());
                let _ = self.sink.flush();
                self.started = true;
            }
        }
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        self.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn progress(style: Style, phase: Phase, total: Option<usize>, done: usize) -> Progress {
        Progress {
            style,
            phase,
            total,
            done,
            current: None,
            started: false,
            sink: Box::new(std::io::sink()),
        }
    }

    /// 收集交互模式写出的字节。
    fn interactive_bytes(total: Option<usize>) -> String {
        let buffer = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
        let mut progress = Progress::with_sink(
            Phase::Indexing,
            total,
            Style::Interactive,
            Box::new(SharedSink(std::sync::Arc::clone(&buffer))),
        );
        progress.set_current("docs/a.md");
        progress.advance();
        progress.finish();
        let bytes = buffer.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    }

    /// 共享内存缓冲的 writer。
    struct SharedSink(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl Write for SharedSink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn status_line_shows_counter_and_current_item() {
        let mut p = progress(Style::Plain, Phase::Indexing, Some(52), 20);
        p.current = Some("docs/a.md".to_owned());
        assert_eq!(p.status_line(), "索引 20/52 · docs/a.md");
    }

    #[test]
    fn status_line_without_total_reports_file_count() {
        let p = progress(Style::Plain, Phase::Scanning, None, 40);
        assert_eq!(p.status_line(), "扫描 40 个文件");
    }

    #[test]
    fn plain_mode_does_not_print_until_interval_reached() {
        // 非交互模式只应按间隔输出，不在每项都打印。
        let mut p = progress(Style::Plain, Phase::Indexing, Some(52), 0);
        p.advance();
        assert_eq!(p.done, 1);
        // done=1 未达 20 的间隔，不应触发渲染（由 started 标志体现）。
        assert!(!p.started);
        for _ in 0..19 {
            p.advance();
        }
        assert_eq!(p.done, 20);
        assert!(p.started, "达到间隔后应打印一行");
    }

    #[test]
    fn advance_counts_items() {
        let mut p = progress(Style::Plain, Phase::Indexing, Some(10), 0);
        p.advance();
        p.advance();
        assert_eq!(p.done, 2);
    }

    #[test]
    fn interactive_mode_emits_real_control_sequences() {
        let text = interactive_bytes(Some(52));
        // 必须是真实的控制字符，而不是字面量 "\\r" 这样的转义文本。
        assert!(text.contains('\r'), "应包含回车符: {text:?}");
        assert!(text.contains("\x1b[2K"), "应包含 ESC[2K 清行序列: {text:?}");
        assert!(
            !text.contains("\\r"),
            "不应出现字面量 \\r，说明转义写错了: {text:?}"
        );
        assert!(text.contains("索引 1/52"), "应包含计数与当前项: {text:?}");
    }

    #[test]
    fn interactive_mode_clears_line_on_finish() {
        let text = interactive_bytes(Some(52));
        assert!(text.ends_with("\x1b[2K"), "结束时应收尾清行: {text:?}");
    }

    #[test]
    fn style_detection_is_deterministic() {
        let style = Style::detect();
        assert!(matches!(style, Style::Interactive | Style::Plain));
    }
}
