//! Restrained, scrollback-native Markdown and unified-diff styling for terminal output.
//!
//! Keeps `OutputStyle::Plain` completely free of ANSI escape sequences, preserves
//! every byte of ordinary prose without latency while streaming, and applies subtle
//! styling to headings, fenced code blocks, inline code/bold spans, and diffs.

use super::OutputStyle;

/// Tracks Markdown block and inline state across streamed assistant chunks.
#[derive(Debug, Default)]
pub(super) struct MarkdownStreamer {
    in_code_fence: bool,
    fence_marker: char,
    fence_is_diff: bool,
    at_line_start: bool,
    line_buffered: bool,
    buf: String,
    inline_mode: InlineMode,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum InlineMode {
    #[default]
    None,
    Backtick,
    StarPending,
    Bold,
    BoldClosingStar,
}

impl MarkdownStreamer {
    pub(super) const fn new() -> Self {
        Self {
            in_code_fence: false,
            fence_marker: '`',
            fence_is_diff: false,
            at_line_start: true,
            line_buffered: false,
            buf: String::new(),
            inline_mode: InlineMode::None,
        }
    }

    pub(super) fn reset(&mut self) {
        self.in_code_fence = false;
        self.fence_marker = '`';
        self.fence_is_diff = false;
        self.at_line_start = true;
        self.line_buffered = false;
        self.buf.clear();
        self.inline_mode = InlineMode::None;
    }

    /// Formats one complete assistant block (non-streamed) line by line.
    pub(super) fn render_block(text: &str, style: OutputStyle) -> Vec<String> {
        if style == OutputStyle::Plain {
            if text.is_empty() {
                return vec![String::new()];
            }
            return text
                .split_inclusive('\n')
                .map(|line| line.strip_suffix('\n').unwrap_or(line).to_owned())
                .collect();
        }
        if text.is_empty() {
            return vec![String::new()];
        }
        let mut state = Self::new();
        let mut lines = Vec::new();
        for raw in text.split_inclusive('\n') {
            let line = raw.strip_suffix('\n').unwrap_or(raw);
            lines.push(state.style_complete_line(line, style));
        }
        lines
    }

    /// Consumes a streamed text fragment and writes formatted bytes, emitting
    /// `indentation` at the start of every output line.
    pub(super) fn push_delta(
        &mut self,
        text: &str,
        style: OutputStyle,
        indentation: &str,
        mut emit: impl FnMut(&str) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        if style == OutputStyle::Plain {
            for ch in text.chars() {
                if self.at_line_start {
                    emit(indentation)?;
                    self.at_line_start = false;
                }
                let mut utf8 = [0_u8; 4];
                emit(ch.encode_utf8(&mut utf8))?;
                if ch == '\n' {
                    self.at_line_start = true;
                }
            }
            return Ok(());
        }

        for ch in text.chars() {
            if ch == '\n' {
                if self.line_buffered {
                    let line = std::mem::take(&mut self.buf);
                    self.line_buffered = false;
                    let styled = self.style_complete_line(&line, style);
                    emit(indentation)?;
                    emit(&styled)?;
                    emit("\n")?;
                } else {
                    if self.at_line_start {
                        emit(indentation)?;
                    }
                    self.flush_inline_literal(&mut emit)?;
                    emit("\n")?;
                }
                self.at_line_start = true;
                continue;
            }

            if self.line_buffered {
                self.buf.push(ch);
                continue;
            }

            if self.at_line_start {
                if self.in_code_fence || is_potential_block_start(ch) {
                    self.line_buffered = true;
                    self.buf.push(ch);
                    self.at_line_start = false;
                    continue;
                }
                emit(indentation)?;
                self.at_line_start = false;
            }

            self.push_inline_char(ch, style, &mut emit)?;
        }
        Ok(())
    }

    /// Flushes any trailing buffered characters at the end of a stream.
    /// Returns whether the stream ended mid-line (needing a trailing newline).
    pub(super) fn finish(
        &mut self,
        style: OutputStyle,
        indentation: &str,
        mut emit: impl FnMut(&str) -> std::io::Result<()>,
    ) -> std::io::Result<bool> {
        let mut need_newline = !self.at_line_start;
        if self.line_buffered {
            let line = std::mem::take(&mut self.buf);
            self.line_buffered = false;
            let styled = if style == OutputStyle::Plain {
                line
            } else {
                self.style_complete_line(&line, style)
            };
            emit(indentation)?;
            emit(&styled)?;
            need_newline = true;
        } else if !self.buf.is_empty() {
            if self.at_line_start {
                emit(indentation)?;
            }
            self.flush_inline_literal(&mut emit)?;
            need_newline = true;
        }
        self.at_line_start = true;
        self.inline_mode = InlineMode::None;
        Ok(need_newline)
    }

    fn push_inline_char(
        &mut self,
        ch: char,
        style: OutputStyle,
        emit: &mut impl FnMut(&str) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        match self.inline_mode {
            InlineMode::None => match ch {
                '`' => {
                    self.inline_mode = InlineMode::Backtick;
                    self.buf.push('`');
                }
                '*' => {
                    self.inline_mode = InlineMode::StarPending;
                    self.buf.push('*');
                }
                _ => {
                    let mut utf8 = [0_u8; 4];
                    emit(ch.encode_utf8(&mut utf8))?;
                }
            },
            InlineMode::Backtick => {
                if ch == '`' {
                    let content = self.buf.strip_prefix('`').unwrap_or(&self.buf).to_owned();
                    self.buf.clear();
                    self.inline_mode = InlineMode::None;
                    if content.is_empty() {
                        emit("``")?;
                    } else {
                        emit(&style_inline_code(&content, style))?;
                    }
                } else {
                    self.buf.push(ch);
                }
            }
            InlineMode::StarPending => {
                if ch == '*' {
                    self.buf.push('*');
                    self.inline_mode = InlineMode::Bold;
                } else {
                    let prefix = std::mem::take(&mut self.buf);
                    self.inline_mode = InlineMode::None;
                    emit(&prefix)?;
                    if ch == '`' {
                        self.inline_mode = InlineMode::Backtick;
                        self.buf.push('`');
                    } else {
                        let mut utf8 = [0_u8; 4];
                        emit(ch.encode_utf8(&mut utf8))?;
                    }
                }
            }
            InlineMode::Bold => {
                if ch == '*' {
                    self.inline_mode = InlineMode::BoldClosingStar;
                } else {
                    self.buf.push(ch);
                }
            }
            InlineMode::BoldClosingStar => {
                if ch == '*' {
                    let content = self.buf.strip_prefix("**").unwrap_or(&self.buf).to_owned();
                    self.buf.clear();
                    self.inline_mode = InlineMode::None;
                    if content.is_empty() || content.trim().is_empty() {
                        emit("**")?;
                        emit(&content)?;
                        emit("**")?;
                    } else {
                        emit("\x1b[1m")?;
                        emit(&content)?;
                        emit("\x1b[0m")?;
                    }
                } else {
                    self.buf.push('*');
                    self.buf.push(ch);
                    self.inline_mode = InlineMode::Bold;
                }
            }
        }
        Ok(())
    }

    fn flush_inline_literal(
        &mut self,
        emit: &mut impl FnMut(&str) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        if self.inline_mode == InlineMode::BoldClosingStar {
            self.buf.push('*');
        }
        if !self.buf.is_empty() {
            let pending = std::mem::take(&mut self.buf);
            emit(&pending)?;
        }
        self.inline_mode = InlineMode::None;
        Ok(())
    }

    fn style_complete_line(&mut self, line: &str, style: OutputStyle) -> String {
        let trimmed = line.trim_start();
        if self.in_code_fence {
            if is_closing_fence(trimmed, self.fence_marker) {
                self.in_code_fence = false;
                self.fence_is_diff = false;
                return format!("\x1b[2m{line}\x1b[0m");
            }
            if self.fence_is_diff
                && let Some(styled) = style_diff_line(line, style)
            {
                return styled;
            }
            return match style {
                OutputStyle::Ansi => format!("\x1b[36m{line}\x1b[0m"),
                OutputStyle::Monochrome => format!("\x1b[2m{line}\x1b[0m"),
                OutputStyle::Plain => line.to_owned(),
            };
        }

        if let Some((marker, info)) = opening_fence(trimmed) {
            self.in_code_fence = true;
            self.fence_marker = marker;
            self.fence_is_diff = info.eq_ignore_ascii_case("diff");
            return format!("\x1b[2m{line}\x1b[0m");
        }
        if is_heading(trimmed) {
            return match style {
                OutputStyle::Ansi => format!("\x1b[1;36m{line}\x1b[0m"),
                OutputStyle::Monochrome => format!("\x1b[1m{line}\x1b[0m"),
                OutputStyle::Plain => line.to_owned(),
            };
        }
        if is_horizontal_rule(trimmed) || trimmed.starts_with("> ") || trimmed == ">" {
            return format!("\x1b[2m{line}\x1b[0m");
        }
        style_inline_spans(line, style)
    }
}

/// Reports whether a notice body looks like `/diff` or unified diff output.
pub(super) fn is_diff_notice(text: &str) -> bool {
    text.lines().any(|line| {
        line.starts_with("diff --git ")
            || line.starts_with("@@ ")
            || line == "diffstat:"
            || line == "status:"
    })
}

/// Applies restrained unified-diff styling to one line, or returns `None` to
/// leave the line in the terminal's default foreground.
pub(super) fn style_diff_line(line: &str, style: OutputStyle) -> Option<String> {
    if style == OutputStyle::Plain {
        return None;
    }
    let escape = match style {
        OutputStyle::Ansi => {
            if line == "status:" || line == "diffstat:" {
                Some("\x1b[1;36m")
            } else if line.starts_with("diff --git ")
                || line.starts_with("index ")
                || line.starts_with("--- ")
                || line.starts_with("+++ ")
            {
                Some("\x1b[1m")
            } else if line.starts_with("@@ ") {
                Some("\x1b[36m")
            } else if line.starts_with('+') {
                Some("\x1b[32m")
            } else if line.starts_with('-') {
                Some("\x1b[31m")
            } else if line.starts_with("… (") {
                Some("\x1b[2m")
            } else {
                None
            }
        }
        OutputStyle::Monochrome => {
            if line == "status:"
                || line == "diffstat:"
                || line.starts_with("diff --git ")
                || line.starts_with("--- ")
                || line.starts_with("+++ ")
            {
                Some("\x1b[1m")
            } else if line.starts_with("@@ ") || line.starts_with("… (") {
                Some("\x1b[2m")
            } else {
                None
            }
        }
        OutputStyle::Plain => None,
    };
    escape.map(|code| format!("{code}{line}\x1b[0m"))
}

fn is_potential_block_start(ch: char) -> bool {
    matches!(ch, '#' | '`' | '~' | '>' | '-' | '_' | ' ')
}

fn opening_fence(trimmed: &str) -> Option<(char, &str)> {
    let marker = if trimmed.starts_with("```") {
        '`'
    } else if trimmed.starts_with("~~~") {
        '~'
    } else {
        return None;
    };
    let rest = trimmed.trim_start_matches(marker);
    if marker == '`' && rest.contains('`') {
        return None;
    }
    let info = rest.split_whitespace().next().unwrap_or("");
    Some((marker, info))
}

fn is_closing_fence(trimmed: &str, marker: char) -> bool {
    let count = trimmed.chars().take_while(|ch| *ch == marker).count();
    count >= 3 && trimmed[count * marker.len_utf8()..].trim().is_empty()
}

fn is_heading(trimmed: &str) -> bool {
    let hashes = trimmed.bytes().take_while(|byte| *byte == b'#').count();
    (1..=6).contains(&hashes) && trimmed.as_bytes().get(hashes) == Some(&b' ')
}

fn is_horizontal_rule(trimmed: &str) -> bool {
    let Some(first) = trimmed.chars().next() else {
        return false;
    };
    if !matches!(first, '-' | '*' | '_') {
        return false;
    }
    let mut count = 0_usize;
    for ch in trimmed.chars() {
        if ch == first {
            count += 1;
        } else if ch != ' ' {
            return false;
        }
    }
    count >= 3
}

fn style_inline_code(content: &str, style: OutputStyle) -> String {
    match style {
        OutputStyle::Ansi => format!("\x1b[36m{content}\x1b[0m"),
        OutputStyle::Monochrome => format!("\x1b[4m{content}\x1b[0m"),
        OutputStyle::Plain => format!("`{content}`"),
    }
}

fn style_inline_spans(line: &str, style: OutputStyle) -> String {
    if style == OutputStyle::Plain || (!line.contains('`') && !line.contains("**")) {
        return line.to_owned();
    }
    let mut out = String::with_capacity(line.len() + 16);
    let mut streamer = MarkdownStreamer::new();
    let mut emit = |chunk: &str| {
        out.push_str(chunk);
        Ok(())
    };
    for ch in line.chars() {
        let _ = streamer.push_inline_char(ch, style, &mut emit);
    }
    let _ = streamer.flush_inline_literal(&mut emit);
    out
}
