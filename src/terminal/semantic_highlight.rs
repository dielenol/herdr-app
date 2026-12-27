//! Paint-only annotations for agent transcripts. Match logical lines, then
//! project their styles back onto physical rows without changing VT cells.

use crate::settings;
use crate::vt::{self, Cell, Frame, Rgb, SourceColor};
use std::borrow::Borrow;
use std::rc::{Rc, Weak};

const MAX_ROWS: usize = vt::TRANSCRIPT_LOOKBACK as usize;
const MAX_DECISION_ROWS: usize = 24;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Kind {
    #[default]
    Plain,
    UserPrompt,
    AutoInjected,
    Decision,
    Choice,
    Warning,
    Summary,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Block {
    #[default]
    None,
    User(Message),
    Injected(Injection),
    // An otherwise ordinary bullet can precede Claude's output marker.
    Bullet {
        indent: usize,
    },
    Tool {
        indent: usize,
        blank: bool,
        body: bool,
        header: Option<ToolHeader>,
        fence: Option<Fence>,
    },
    Header {
        kind: Kind,
        indent: usize,
        prev: LineEnd,
    },
    Decision {
        blank: bool,
        intro: u8,
        indent: usize,
        item_indent: usize,
        prev: LineEnd,
    },
}

impl Block {
    fn end_header(&mut self) {
        if let Self::Header { kind, indent, .. } = *self {
            // Explicit decision tags allow two introductory lines after
            // the entire title, even if a code block intervenes.
            *self = if kind == Kind::Decision {
                Self::Decision {
                    blank: false,
                    intro: 2,
                    indent,
                    item_indent: indent,
                    prev: LineEnd::default(),
                }
            } else {
                Self::None
            };
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct LineEnd {
    used: u16,
    cols: u16,
}

impl LineEnd {
    // agy leaves a small margin and breaks at a word boundary with CRLF.
    fn word_wrapped(self, next_first_word: u16) -> bool {
        let margin = (self.cols / 16).min(4);
        self.cols >= 20
            && self.used > 0
            && next_first_word > 0
            && u32::from(self.used) + 1 + u32::from(next_first_word) + u32::from(margin)
                > u32::from(self.cols)
    }
}

// agy can wrap a collapsed command, including the hint itself, with CRLF.
// Keep only the preceding width and how much of the hint ends that line.
#[derive(Clone, Copy, Debug, PartialEq)]
struct ToolHeader {
    end: LineEnd,
    hint_prefix: u8,
}

impl ToolHeader {
    const HINT: &str = "(ctrl+o to expand)";

    fn pending(text: &str, end: LineEnd) -> Option<Self> {
        let text = text.trim_end();
        if text.ends_with(Self::HINT) {
            return None;
        }
        let hint_prefix = text
            .rfind('(')
            .map(|i| &text[i..])
            .filter(|suffix| Self::HINT.starts_with(suffix))
            .map_or(0, |suffix| suffix.len() as u8);
        Some(Self { end, hint_prefix })
    }

    fn completes_hint(self, text: &str) -> bool {
        self.hint_prefix != 0
            && text.trim_end() == Self::HINT[self.hint_prefix as usize..].trim_start()
    }
}

fn markdown_heading(text: &str) -> bool {
    let rest = text.trim_start_matches('#');
    (1..=6).contains(&(text.len() - rest.len()))
        && (rest.is_empty() || rest.starts_with(char::is_whitespace))
}

fn inline_link(text: &str) -> bool {
    text.starts_with('[')
        && text
            .split_once(']')
            .is_some_and(|(_, rest)| rest.starts_with('('))
}

fn horizontal_rule(text: &str) -> bool {
    let text = text.trim();
    let Some(marker @ ('─' | '━' | '═' | '-' | '=' | '*' | '_')) = text.chars().next() else {
        return false;
    };
    text.len() >= 3 * marker.len_utf8() && text.chars().all(|ch| ch == marker)
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Message {
    indent: usize,
    color: Option<SourceColor>,
}

impl Message {
    fn continues(self, next: Self) -> bool {
        next.indent > self.indent || self.color.is_some_and(prompt_blue) && self.color == next.color
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Fence {
    marker: char,
    length: usize,
}

impl Fence {
    fn parse(text: &str) -> Option<Self> {
        let marker = text.chars().next().filter(|c| matches!(c, '`' | '~'))?;
        let length = text.chars().take_while(|&c| c == marker).count();
        // A backtick fence's info string cannot itself contain a backtick.
        // A same-line code span must reach the inline/end-tag parser.
        (length >= 3 && (marker != '`' || !text[length..].contains('`')))
            .then_some(Self { marker, length })
    }

    fn closing_tail(self, text: &str) -> Option<&str> {
        let tail = text.trim_start_matches(self.marker);
        let length = text.len() - tail.len();
        let tail = tail.trim();
        (length >= self.length && (tail.is_empty() || Self::ends_message(tail))).then_some(tail)
    }

    fn closes(self, text: &str) -> bool {
        self.closing_tail(text).is_some()
    }

    // The CLI can hard-wrap the end tag immediately after the delimiter.
    fn ends_message(tail: &str) -> bool {
        !tail.is_empty() && "</hc>".starts_with(tail)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Scanner {
    block: Block,
    rows: usize,
    fence: Option<Fence>,
    // A tag (including </hc>) can straddle a wrap or the viewport boundary.
    partial: String,
    wrapped: usize,
    first_word: u16,
    end: LineEnd,
    first_fg: Option<SourceColor>,
    saw_tag: bool,
    tag_fg: Option<SourceColor>,
    injected_fg: Option<SourceColor>,
}

fn prompt(text: &str) -> Option<&str> {
    let rest = text.strip_prefix(['>', '›', '❯'])?;
    rest.starts_with(char::is_whitespace)
        .then(|| rest.trim_start())
}

fn injected_body(text: &str) -> Option<&str> {
    let tag = text.strip_prefix("<hc")?;
    let (attrs, body) = tag.split_once('>').unwrap_or((tag, ""));
    (attrs.starts_with(char::is_whitespace)
        && attrs
            .split_whitespace()
            .any(|attr| attr.starts_with("from=") || attr.starts_with("reach=")))
    .then_some(body)
}

fn after_bullet(text: &str) -> Option<&str> {
    let rest = text.strip_prefix(['•', '●', '⏺'])?;
    Some(rest.strip_prefix(['\u{fe0e}', '\u{fe0f}']).unwrap_or(rest))
}

fn tool_log(text: &str) -> bool {
    let Some(rest) = after_bullet(text) else {
        return false;
    };
    let rest = rest.trim();
    if tool_call(rest)
        || matches!(
            rest,
            "Bash"
                | "Read"
                | "Edit"
                | "Update"
                | "Write"
                | "Search"
                | "Grep"
                | "Glob"
                | "Task"
                | "Agent"
                | "Skill"
                | "WebFetch"
                | "WebSearch"
                | "MultiEdit"
                | "NotebookEdit"
                | "Run"
                | "run"
        )
    {
        return true;
    }
    // Prose often starts with the same past-tense verb as a tool log.
    // Match the payload of the action, or a standalone action header.
    let mut words = rest.split_whitespace();
    let action = words.next().unwrap_or_default();
    let arg = words.next().unwrap_or_default();
    let next = words.next();
    let count = arg.parse::<usize>().is_ok();
    let objects = |s: &str| {
        matches!(
            s.trim_end_matches(','),
            "file" | "files" | "search" | "searches" | "list" | "lists"
        )
    };
    match action {
        "Thought" | "Worked" => {
            arg.is_empty()
                || arg == "for" && next.is_some_and(|t| t.starts_with(|c: char| c.is_ascii_digit()))
        }
        "Ran" => {
            const PROSE: &[&str] = &[
                "into", "out", "in", "to", "through", "across", "over", "up", "down", "with",
                "for", "and", "a", "the",
            ];
            arg.is_empty()
                || arg.starts_with('(')
                || !PROSE.contains(&arg)
                    && arg
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_alphanumeric() || "_./~$'\"".contains(c))
                    && !rest.ends_with(['?', '!'])
                    && (!rest.ends_with('.') || rest.ends_with(" ."))
        }
        "Explored" | "Listed" | "Checked" | "Searched" => {
            arg.is_empty() || objects(arg) || count && next.is_some_and(objects)
        }
        "Edited" | "Updated" | "Created" | "Deleted" => {
            next.is_none() || count && next.is_some_and(objects)
                // Codex also names a single file followed by a diffstat.
                || action == "Edited" && rest.strip_suffix(')')
                    .and_then(|s| s.rsplit_once(" (+"))
                    .and_then(|(_, stat)| stat.split_once(" -"))
                    .is_some_and(|(added, removed)| added.parse::<u32>().is_ok() && removed.parse::<u32>().is_ok())
        }
        "Called" => {
            next.is_none()
                && arg
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
                || tool_call(rest.trim_start_matches("Called").trim_start())
        }
        _ => false,
    }
}

fn tool_call(text: &str) -> bool {
    let Some((name, args)) = text.strip_suffix(')').and_then(|s| s.split_once('(')) else {
        return false;
    };
    let mut bytes = name.bytes();
    if !bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        || !bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return false;
    }
    // The call must occupy the entire line, even with nested parentheses.
    let mut depth = 0usize;
    for b in args.bytes() {
        match b {
            b'(' => depth += 1,
            b')' if depth == 0 => return false,
            b')' => depth -= 1,
            _ => {}
        }
    }
    depth == 0
}

/// Markdown and rendered bullet/number prefixes are allowed, prose is not.
fn list_body(text: &str) -> Option<&str> {
    let digits = text.trim_start_matches(|c: char| c.is_ascii_digit());
    let rest = if digits.len() < text.len() {
        digits.strip_prefix(['.', ')'])?
    } else {
        after_bullet(text).or_else(|| text.strip_prefix(['-', '*', '+', '◦']))?
    };
    rest.starts_with(char::is_whitespace)
        .then(|| rest.trim_start())
}

fn labels() -> [(Kind, &'static [&'static str]); 3] {
    const DECISION: &[&str] = &[
        "[결정 필요]",
        "[승인 필요]",
        "[확인 필요]",
        "[선택 필요]",
        "[사용자 확인]",
        "[필독]",
        "사전 확인·승인 필요",
        "결정 필요:",
        "승인 필요:",
        "확인 필요:",
        "선택 필요:",
        "먼저 확정할 결정",
        "추천 진행 순서",
    ];
    const WARNING: &[&str] = &[
        "[주의]",
        "[차단]",
        "[위험]",
        "[보류]",
        "[실패]",
        "[미검증]",
        "[타 벤더 미검토·승인 대기]",
        "보류 (",
        "주의:",
        "차단:",
        "위험:",
        "실패:",
        "미검증:",
    ];
    const SUMMARY: &[&str] = &["[완료]", "[결론]", "[핵심 요약]", "[바로 실행 가능]"];
    [
        (Kind::Decision, DECISION),
        (Kind::Warning, WARNING),
        (Kind::Summary, SUMMARY),
    ]
}

fn label(text: &str) -> Option<Kind> {
    labels()
        .into_iter()
        .find_map(|(kind, names)| names.iter().any(|s| text.starts_with(s)).then_some(kind))
}

fn structural_start(ch: char) -> bool {
    matches!(
        ch,
        '`' | '~'
            | '>'
            | '›'
            | '❯'
            | '<'
            | '•'
            | '●'
            | '⏺'
            | '⎿'
            | '└'
            | '│'
            | '['
            | '#'
            | '+'
            | '-'
            | '*'
            | '◦'
            | '0'..='9'
    ) || !ch.is_ascii()
        && labels()
            .into_iter()
            .any(|(_, names)| names.iter().any(|s| s.starts_with(ch)))
}

fn content(text: &str) -> &str {
    let trimmed = text.trim_start_matches(|c: char| c == '│' || c.is_whitespace());
    list_body(trimmed).unwrap_or(trimmed)
}

fn tool_fence_text(plain: &str, diff: bool) -> &str {
    let plain = plain.trim_start();
    let marker = |ch| matches!(ch, '⎿' | '└') || diff && matches!(ch, '+' | '-');
    content(plain.strip_prefix(marker).unwrap_or(plain))
}

fn update_tool_fence(fence: &mut Option<Fence>, text: &str) {
    if fence.is_some_and(|open| open.closes(text)) {
        *fence = None;
    } else if fence.is_none() {
        *fence = Fence::parse(text);
    }
}

// Both VT readers emit one ASCII space per blank display column, including
// both columns of a hidden wide glyph. A wrap spacer contributes nothing.
fn leading_columns(text: &str) -> usize {
    text.chars().take_while(|c| c.is_whitespace()).count()
}

/// An injection owns its own code context. It must not open or close a
/// fence in the surrounding transcript, even if its end tag is missing.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Injection {
    message: Message,
    fence: Option<Fence>,
    prefix: usize,
    quoted_prefix: bool,
    ticks: usize,
}

impl Injection {
    const END: &[u8] = b"</hc>";

    fn scan_end(&mut self, text: &str, quoted: bool) -> bool {
        // The CLI can split any byte of the ASCII terminator across hard
        // line breaks. Discard padding, and never consume inline examples.
        let bytes = text.trim().as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            let b = bytes[i];
            if b == b'`' {
                let start = i;
                while bytes.get(i) == Some(&b'`') {
                    i += 1;
                }
                if self.ticks == 0 {
                    self.ticks = i - start;
                } else if self.ticks == i - start {
                    self.ticks = 0;
                }
                self.prefix = 0;
                continue;
            }
            if self.ticks == 0 {
                if b == b'<' {
                    // A quoted example can itself straddle a hard wrap.
                    self.quoted_prefix = quoted;
                }
                self.prefix = if b == Self::END[self.prefix] {
                    self.prefix + 1
                } else {
                    usize::from(b == b'<')
                };
                if self.prefix == Self::END.len() {
                    self.prefix = 0;
                    if !self.quoted_prefix || i + 1 == bytes.len() {
                        return true;
                    }
                }
            }
            i += 1;
        }
        false
    }

    // The message can start with code on the same line as its opening tag.
    fn consume(&mut self, text: &str, quoted: bool) -> (Kind, bool) {
        if let Some(fence) = Fence::parse(content(text)).filter(|_| self.ticks == 0) {
            self.prefix = 0;
            self.fence = Some(fence);
            return (Kind::Plain, false);
        }
        (Kind::AutoInjected, self.scan_end(text, quoted))
    }

    // Inside code, only a trailing tag is a potential recovery point.
    // Match a raw suffix here: backticks in the code are not inline spans.
    fn trailing_end(&mut self, text: &str) -> bool {
        let bytes = text.trim_end().as_bytes();
        if let Some(i) = bytes.iter().rposition(|&b| b == b'<') {
            let tail = &bytes[i..];
            self.prefix = if Self::END.starts_with(tail) {
                tail.len()
            } else {
                0
            };
        } else if self.prefix > 0 && Self::END[self.prefix..].starts_with(bytes) {
            self.prefix += bytes.len();
        } else {
            self.prefix = 0;
        }
        if self.prefix == Self::END.len() {
            self.prefix = 0;
            return true;
        }
        false
    }

    fn unquote<'a>(&self, mut inner: &'a str, nested: bool) -> &'a str {
        // Repeated quote bars belong to the CLI's layout. Preserve a lone
        // '>' that finishes a tag split across hard line breaks.
        while let Some(rest) = inner.strip_prefix(['│', '>']) {
            if inner.starts_with('>')
                && (!nested || rest.trim().is_empty() && self.prefix == Self::END.len() - 1)
            {
                break;
            }
            inner = rest.trim_start();
        }
        inner
    }

    // A bare end tag in XML is valid example code. Only recover an
    // unterminated injection at a new turn, and never borrow the closing
    // delimiter of that turn's independent named block.
    fn ends_before_new_turn(
        &self,
        fence: Fence,
        ahead: impl Iterator<Item = impl Borrow<vt::TranscriptLine>>,
    ) -> bool {
        let mut lines = logical_lines(ahead.take(vt::FENCE_LOOKAHEAD_ROWS));
        let Some((first, fg)) = lines.find(|(s, _)| !s.trim().is_empty()) else {
            return false;
        };
        let start = first.trim_start();
        let new_turn = after_bullet(start).is_some()
            || prompt(start).is_some()
            || label(start).is_some()
            || self.message.color.is_some() && self.message.color != fg;
        if !new_turn || leading_columns(&first) > self.message.indent {
            return false;
        }
        let mut independent = false;
        for (line, _) in std::iter::once((first, fg)).chain(lines) {
            let plain = line.trim_start();
            let nested = leading_columns(&line) > self.message.indent;
            let text = content(self.unquote(plain, nested));
            if let Some(tail) = fence.closing_tail(text) {
                // A matching fence with a tag belongs to this injection.
                // A later named block can only claim its own bare close.
                if !tail.is_empty() || !independent {
                    return false;
                }
                independent = false;
                continue;
            }
            if let Some(opener) = Fence::parse(text) {
                if opener.marker == fence.marker && opener.length >= fence.length {
                    independent = true;
                }
            }
        }
        true
    }

    fn body(
        &mut self,
        text: &str,
        current: Message,
        ahead: &mut impl Iterator<Item = impl Borrow<vt::TranscriptLine>>,
    ) -> Option<(Kind, bool)> {
        let plain = text.trim_start();
        let nested = current.indent > self.message.indent;
        let inner = self.unquote(plain, nested);
        let quoted = inner.len() != plain.len();
        let body = content(inner);
        if let Some(fence) = self.fence {
            if let Some(rest) = fence.closing_tail(body) {
                self.fence = None;
                self.prefix = 0;
                return Some((Kind::Plain, self.scan_end(rest, quoted)));
            }
            if self.trailing_end(inner) && self.ends_before_new_turn(fence, ahead) {
                return Some((Kind::AutoInjected, true));
            }
            return Some((Kind::Plain, false));
        }
        // In particular, an indented '>' can finish a split '</hc'.
        if self.prefix > 0 && inner.as_bytes().first() == Some(&Self::END[self.prefix]) {
            return Some((Kind::AutoInjected, self.scan_end(inner, quoted)));
        }
        if quoted {
            return Some(self.consume(inner, true));
        }
        if self.ticks > 0 && (nested || after_bullet(plain).is_none() && prompt(plain).is_none()) {
            return Some((Kind::AutoInjected, self.scan_end(plain, false)));
        }
        let ended_color = self.message.color.is_some() && current.color != self.message.color;
        if tool_log(plain)
            || prompt(plain).is_some()
            || !nested
                && !plain.is_empty()
                && (after_bullet(plain).is_some()
                    || injected_body(plain).is_some()
                    || ended_color
                        && (current.color.is_none()
                            || label(body).is_some()
                            || body.starts_with('#')))
        {
            return None;
        }
        Some(self.consume(text, false))
    }
}

impl Scanner {
    fn line(
        &mut self,
        text: &str,
        fg: Option<SourceColor>,
        height: usize,
        mut ahead: impl Iterator<Item = impl Borrow<vt::TranscriptLine>>,
    ) -> Kind {
        let plain = text.trim_start();
        let indent = leading_columns(text);
        let current = Message { indent, color: fg };
        // agy renders quote bars as cells. Don't count them as tool-output
        // indentation, but match labels and list items inside the quote.
        let trimmed = plain.trim_start_matches(|c: char| c == '│' || c.is_whitespace());
        let item = list_body(trimmed);
        let body = item.unwrap_or(trimmed);
        let input = prompt(plain);
        let fence_text = input.unwrap_or(body);
        // Classify a soft-wrapped logical line as a unit, even when the
        // opening prompt alone spans over 120 physical rows. Apply budgets
        // between logical lines. Unpainted tool output has no paint budget.
        self.rows += height;
        // The paint budget cannot transfer a still-open delimiter from an
        // injected message to the surrounding conversation.
        let owns_delimiter =
            matches!(self.block, Block::Injected(i) if i.fence.is_some() || i.prefix > 0);
        if self.rows > MAX_ROWS
            && !owns_delimiter
            && !matches!(self.block, Block::Tool { .. } | Block::Bullet { .. })
            || matches!(
                self.block,
                Block::Decision { .. }
                    | Block::Header {
                        kind: Kind::Decision,
                        ..
                    }
            ) && self.rows > MAX_DECISION_ROWS
        {
            self.block = Block::None;
        }
        if let Block::Bullet { indent } = self.block {
            self.block = Block::None;
            if plain.starts_with('⎿') {
                let mut fence = None;
                update_tool_fence(&mut fence, tool_fence_text(plain, false));
                self.block = Block::Tool {
                    indent,
                    blank: false,
                    body: true,
                    header: None,
                    fence,
                };
                return Kind::Plain;
            }
        }
        if let Block::Tool {
            indent: base,
            ref mut blank,
            ref mut body,
            ref mut header,
            ref mut fence,
        } = self.block
        {
            if plain.is_empty() {
                *blank = true;
                *header = None;
                return Kind::Plain;
            }
            let diff = plain.starts_with(['+', '-'])
                && matches!(fg.and_then(|c| c.index), Some(1 | 2 | 9 | 10));
            let marker = plain.starts_with(['⎿', '└']) || diff;
            let quote = plain.starts_with('│');
            // Treat wrapped lines as output until a collapse hint proves
            // they were part of the command. A gap or marker ends the run.
            if let Some(previous) = header.take().filter(|previous| {
                indent > base
                    && !marker
                    && !quote
                    && previous.end.word_wrapped(self.first_word)
                    && Fence::parse(content(plain)).is_none()
            }) {
                let next = ToolHeader::pending(plain, self.end);
                if next.is_none() || previous.completes_hint(plain) {
                    *body = false;
                    return Kind::Plain;
                }
                *header = next;
            }
            // A same-indent quote resumes after a gap only inside an
            // output fence. Never let that fence own an unquoted reply.
            let output = if *blank && !*body {
                marker || indent > base && quote
            } else {
                indent > base || marker || quote && (!*blank || fence.is_some())
            };
            if output {
                update_tool_fence(fence, tool_fence_text(plain, diff));
                *body = true;
                *blank = false;
                return Kind::Plain;
            }
            self.block = Block::None;
        }
        if let Block::Injected(mut injection) = self.block {
            if let Some((kind, closed)) = injection.body(text, current, &mut ahead) {
                self.injected_fg = injection.message.color;
                self.block = if closed {
                    Block::None
                } else {
                    Block::Injected(injection)
                };
                return if self.rows > MAX_ROWS {
                    Kind::Plain
                } else {
                    kind
                };
            }
            self.block = Block::None;
        }
        if let Some(fence) = self.fence {
            if fence.closes(fence_text) {
                self.fence = None;
            }
            return Kind::Plain;
        }
        if let Some(fence) = Fence::parse(fence_text) {
            // No word wrap can cross a code block.
            self.block.end_header();
            if let Block::Decision { prev, .. } = &mut self.block {
                *prev = LineEnd::default();
            }
            let tail = fence_text[fence.length..].trim();
            if Fence::ends_message(tail) {
                return Kind::Plain;
            }
            self.fence = Some(fence);
            if input.is_some() {
                self.block = Block::User(current);
                self.rows = height;
                return Kind::UserPrompt;
            }
            return Kind::Plain;
        }

        let log = tool_log(trimmed);
        let heading = body
            .trim_start_matches('#')
            .trim_start()
            .trim_start_matches("**")
            .trim_start();
        let kind = label(heading);
        if let Some(start) = injected_body(input.unwrap_or(plain)) {
            self.rows = height;
            let color = self.tag_fg.or(fg);
            self.injected_fg = color;
            let message = Message { indent, color };
            let mut injection = Injection {
                message,
                fence: None,
                prefix: 0,
                quoted_prefix: false,
                ticks: 0,
            };
            self.block = if injection.consume(start, false).1 {
                Block::None
            } else {
                Block::Injected(injection)
            };
            return Kind::AutoInjected;
        }
        if let Some(input) = input {
            if input.trim().is_empty() || input.starts_with("<hc ") {
                self.block = Block::None;
                return Kind::Plain;
            }
            self.block = Block::User(current);
            self.rows = height;
            return Kind::UserPrompt;
        }
        if log && kind.is_none() {
            self.block = Block::Tool {
                indent,
                blank: false,
                body: false,
                header: ToolHeader::pending(plain, self.end),
                fence: None,
            };
            self.rows = height;
            return Kind::Plain;
        }
        if let Block::User(message) = self.block {
            if !plain.is_empty() && after_bullet(plain).is_none() && message.continues(current) {
                return Kind::UserPrompt;
            }
        }
        if let Some(kind) = kind {
            let tagged = heading.starts_with('[');
            // If the VT split only the tag itself, its short tail isn't
            // evidence that the following introduction belongs to a title.
            let split_tag = height > 1
                && heading
                    .split_once(']')
                    .is_some_and(|(_, tail)| tail.trim().is_empty());
            self.block = if kind == Kind::Decision && (!tagged || split_tag) {
                Block::Decision {
                    blank: false,
                    intro: if tagged { 2 } else { 0 },
                    indent,
                    item_indent: indent,
                    prev: LineEnd::default(),
                }
            } else if tagged {
                Block::Header {
                    kind,
                    indent,
                    prev: self.end,
                }
            } else {
                Block::None
            };
            self.rows = height;
            return kind;
        }
        if matches!(self.block, Block::Decision { .. } | Block::Header { .. })
            && horizontal_rule(trimmed)
        {
            self.block = Block::None;
            return Kind::Plain;
        }
        if !log
            && !markdown_heading(body)
            && !trimmed.starts_with(['⏺', '●'])
            && !(indent == 0 && after_bullet(trimmed).is_some())
        {
            let bracketed = body.starts_with('[');
            if let Block::Header {
                kind,
                indent: base,
                prev,
            } = self.block
            {
                if (!bracketed || inline_link(body))
                    && item.is_none()
                    && indent == base
                    && prev.word_wrapped(self.first_word)
                {
                    self.block = Block::Header {
                        kind,
                        indent,
                        prev: self.end,
                    };
                    return kind;
                }
                self.block.end_header();
            }
            match self.block {
                Block::Decision { ref mut blank, .. } if !*blank && trimmed.is_empty() => {
                    *blank = true;
                    return Kind::Plain;
                }
                Block::Decision {
                    intro,
                    indent: base,
                    item_indent,
                    blank,
                    prev,
                } if !trimmed.is_empty() => {
                    let option = item.is_some() || indent > base;
                    let wrapped =
                        !blank && indent == item_indent && prev.word_wrapped(self.first_word);
                    let choice = if bracketed {
                        wrapped && inline_link(body)
                    } else {
                        option || wrapped || intro > 0 && trimmed.trim_end().chars().count() <= 100
                    };
                    if choice {
                        self.block = Block::Decision {
                            blank: false,
                            intro: if option {
                                0
                            } else if wrapped {
                                intro
                            } else {
                                intro - 1
                            },
                            indent: base,
                            item_indent: indent,
                            prev: self.end,
                        };
                        return Kind::Choice;
                    }
                }
                _ => {}
            }
        }
        // Decide on the next row, not by peeking below the viewport.
        // A normal list item inside a decision already returned Choice.
        self.block = if after_bullet(trimmed).is_some() {
            self.rows = height;
            Block::Bullet { indent }
        } else {
            Block::None
        };
        Kind::Plain
    }

    fn append(&mut self, line: &vt::TranscriptLine) {
        if self.wrapped == 0 {
            self.first_fg = line.first_fg;
            self.first_word = line.first_word;
        }
        self.end = LineEnd {
            used: line.used,
            cols: line.cols,
        };
        if !self.saw_tag && line.text.contains('<') {
            self.saw_tag = true;
            self.tag_fg = line.tag_fg;
        }
        self.partial.push_str(&line.text);
        self.wrapped += 1;
    }

    fn finish(&mut self, ahead: impl Iterator<Item = impl Borrow<vt::TranscriptLine>>) -> Kind {
        let mut text = std::mem::take(&mut self.partial);
        let height = std::mem::take(&mut self.wrapped);
        let fg = self.first_fg.take();
        let kind = self.line(&text, fg, height, ahead);
        self.first_word = 0;
        self.end = LineEnd::default();
        self.saw_tag = false;
        self.tag_fg = None;
        text.clear();
        self.partial = text;
        kind
    }
}

// Don't mistake the end of the read budget for the end of a wrapped line.
fn logical_lines(
    mut rows: impl Iterator<Item = impl Borrow<vt::TranscriptLine>>,
) -> impl Iterator<Item = (String, Option<SourceColor>)> {
    std::iter::from_fn(move || {
        let row = rows.next()?;
        let row = row.borrow();
        let fg = row.first_fg;
        let mut text = row.text.clone();
        let mut wraps = row.wraps;
        while wraps {
            let next = rows.next()?;
            text.push_str(&next.borrow().text);
            wraps = next.borrow().wraps;
        }
        Some((text, fg))
    })
}

const CHECKPOINT_STEP: u32 = 256;

/// One table per scrollback generation. Keep at most 512 anchors (more
/// than the 100,000-row setting permits), indexed by physical row.
#[derive(Default)]
pub(crate) struct CheckpointTable {
    anchors: Vec<Scanner>,
    last_partial_len: usize,
}

impl CheckpointTable {
    fn record(&mut self, row: u32, scanner: &mut Scanner) {
        if self.anchors.len() >= 512 || row != (self.anchors.len() as u32 + 1) * CHECKPOINT_STEP {
            return;
        }
        // A single pasted line can span many anchors. Store each part once,
        // avoiding quadratic copies of the same growing logical line.
        let text = std::mem::take(&mut scanner.partial);
        let mut anchor = scanner.clone();
        let start = if scanner.wrapped > CHECKPOINT_STEP as usize {
            self.last_partial_len
        } else {
            0
        };
        anchor.partial.push_str(&text[start..]);
        self.last_partial_len = text.len();
        scanner.partial = text;
        self.anchors.push(anchor);
    }

    fn resume(&self, row: u32, previous: Option<&Checkpoint>) -> (u32, Scanner) {
        let count = (row / CHECKPOINT_STEP).min(self.anchors.len() as u32);
        let boundary = count * CHECKPOINT_STEP;
        if let Some(p) = previous.filter(|p| (boundary..=row).contains(&p.row)) {
            return (p.row, p.scanner.clone());
        }
        let saved = &self.anchors[..count as usize];
        let mut scanner = saved.last().cloned().unwrap_or_default();
        if scanner.wrapped > CHECKPOINT_STEP as usize {
            let parts = scanner.wrapped.div_ceil(CHECKPOINT_STEP as usize);
            scanner.partial = saved[saved.len() - parts..]
                .iter()
                .map(|s| s.partial.as_str())
                .collect();
        }
        (boundary, scanner)
    }
}

/// State immediately before the 120-row paint window. The highlighter and
/// the VT share this immutable checkpoint through the captured History, so
/// even a first paint during synchronized output uses the original prefix.
#[derive(Default)]
pub(crate) struct Checkpoint {
    row: u32,
    fingerprint: Option<vt::TranscriptLine>,
    scanner: Scanner,
    #[cfg(test)]
    advanced: u32,
}

impl Checkpoint {
    pub(crate) fn matches(&self, source: &vt::Scrollback<'_>) -> bool {
        self.row == 0 || source.line(self.row - 1).as_ref() == self.fingerprint.as_ref()
    }

    pub(crate) fn capture(
        source: &vt::Scrollback<'_>,
        row: u32,
        previous: Option<&Self>,
        table: &mut CheckpointTable,
    ) -> Option<Self> {
        let (first, mut scanner) = table.resume(row, previous);
        for y in first..row {
            // Indentation and the original first ink suffice for ordinary
            // text. Wrap detection also needs the full widths of ordinary
            // rows following a tag or a choice. A tool continuation can
            // have a collapse hint at the very end of the line.
            let brief = scanner.wrapped == 0
                && !matches!(
                    scanner.block,
                    Block::Injected(_)
                        | Block::Decision { .. }
                        | Block::Header { .. }
                        | Block::Tool {
                            header: Some(_),
                            ..
                        }
                );
            let line = if brief {
                source.prefix(y, structural_start)?
            } else {
                source.line(y)?
            };
            scanner.append(&line);
            if !line.wraps {
                // Only a broken injection inside example code needs lookahead.
                scanner.finish((y + 1..).map_while(|next| source.line(next)));
            }
            table.record(y + 1, &mut scanner);
        }
        Some(Self {
            row,
            fingerprint: if row == 0 {
                None
            } else {
                Some(source.line(row - 1)?)
            },
            scanner,
            #[cfg(test)]
            advanced: row - first,
        })
    }

    pub(crate) fn has_fenced_injection(&self) -> bool {
        matches!(
            self.scanner.block,
            Block::Injected(Injection { fence: Some(_), .. })
        ) || self.scanner.partial.contains(['`', '~'])
    }
}

fn visible_line(row: &[Cell], wraps: bool) -> vt::TranscriptLine {
    let mut decoded = vt::TranscriptRow::new(row.len() as u16, wraps);
    let mut x = 0;
    while x < row.len() {
        let cell = &row[x];
        let start = x;
        x += if cell.wide { 2 } else { 1 };
        if cell.spacer_head {
            continue;
        }
        if let Some(ch) = cell
            .text
            .chars()
            .next()
            .filter(|ch| !ch.is_whitespace() || !cell.text.trim().is_empty())
        {
            decoded.ink(start as u16, x as u16, ch, || cell.source_fg);
            decoded.line.text.push_str(&cell.text);
        } else {
            decoded.blank(cell.wide);
        }
    }
    decoded.line
}

struct Classified {
    cells: Weak<Vec<Cell>>,
    wraps: bool,
    kind: Kind,
    prompt: Option<SourceColor>,
}

/// Cache a classification only while all of its inputs are identical.
#[derive(Default)]
pub(super) struct Highlighter {
    history: Option<Rc<vt::History>>,
    kinds: Vec<Classified>,
    below: Rc<vt::Lookahead>,
}

impl Highlighter {
    pub(super) fn styles(
        &mut self,
        frame: &Frame,
        transcript: Option<&vt::Transcript>,
        is_agent: bool,
        settings: &settings::Settings,
    ) -> Vec<Option<Style>> {
        let Some(context) = transcript
            .filter(|_| is_agent && !frame.alt_screen && settings.terminal_semantic_highlight)
        else {
            *self = Self::default();
            return Vec::new();
        };
        self.scan(frame, context);
        let colors = settings::theme();
        let mut palette = [None; Kind::Summary as usize + 1];
        self.kinds
            .iter()
            .map(|row| {
                if row.kind == Kind::Plain {
                    return None;
                }
                let slot = &mut palette[row.kind as usize];
                let mut style = *slot.get_or_insert_with(|| {
                    Style::new(row.kind, frame.bg, &colors, settings.minimum_contrast)
                });
                if row.kind == Kind::AutoInjected {
                    style.prompt = row.prompt.filter(|c| prompt_blue(*c));
                }
                Some(style)
            })
            .collect()
    }

    fn scan(&mut self, frame: &Frame, context: &vt::Transcript) {
        if self
            .history
            .as_ref()
            .is_some_and(|old| Rc::ptr_eq(old, &context.above))
            && self.kinds.len() == frame.rows.len()
            && self.kinds.iter().enumerate().all(|(y, old)| {
                old.wraps == context.wraps[y] && old.cells.as_ptr() == Rc::as_ptr(&frame.rows[y])
            })
            && context.below.reuse(&self.below)
        {
            return;
        }

        self.history = Some(context.above.clone());
        self.below.clone_from(&context.below);
        self.kinds.clear();
        let visible: Vec<_> = frame
            .rows
            .iter()
            .zip(&context.wraps)
            .map(|(cells, &wraps)| visible_line(cells, wraps))
            .collect();
        let mut lines = context
            .above
            .lines
            .iter()
            .chain(&visible)
            .enumerate()
            .peekable();
        let mut state = context.above.checkpoint.scanner.clone();
        while let Some((index, line)) = lines.next() {
            state.append(line);
            let mut continued = 0;
            if line.wraps {
                if lines.peek().is_some() {
                    continue;
                }
                let start = state.partial.len();
                for next in context.below.iter().take(vt::TRANSCRIPT_PREFIX_ROWS) {
                    continued += 1;
                    state.append(next);
                    if state.partial.len() - start >= vt::TRANSCRIPT_PREFIX_BYTES {
                        let end = state
                            .partial
                            .floor_char_boundary(start + vt::TRANSCRIPT_PREFIX_BYTES);
                        state.partial.truncate(end);
                        break;
                    }
                    if !next.wraps {
                        break;
                    }
                }
            }
            let kind = state.finish(
                lines
                    .clone()
                    .map(|(_, l)| l)
                    .chain(context.below.iter().skip(continued)),
            );
            if let Some(y) = index.checked_sub(context.above.lines.len()) {
                for i in self.kinds.len()..=y {
                    self.kinds.push(Classified {
                        cells: Rc::downgrade(&frame.rows[i]),
                        wraps: context.wraps[i],
                        kind,
                        prompt: state.injected_fg,
                    });
                }
            }
        }
    }
}

// SGR 36/96 and explicit syntax colors are not the user's blue. Only the
// blue slots and a blue actually used by this prompt may be demoted.
fn prompt_blue(source: SourceColor) -> bool {
    let Rgb(r, g, b) = source.rgb;
    !matches!(source.index, Some(6 | 14))
        && b.saturating_sub(r) >= 24
        && b.saturating_sub(g) >= 16
        && g >= r.saturating_sub(8)
}

fn mix(a: Rgb, b: Rgb, amount: f32) -> Rgb {
    let channel = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * amount).round() as u8;
    Rgb(channel(a.0, b.0), channel(a.1, b.1), channel(a.2, b.2))
}

/// Preserve the hue as far as possible, including on light themes. For
/// unreachable thresholds return the endpoint with the greater contrast.
fn readable(color: Rgb, bg: Rgb, minimum: f32) -> Rgb {
    if vt::contrast(color, bg) >= minimum {
        return color;
    }
    let endpoint = if bg.luminance() < 0.179 {
        Rgb(255, 255, 255)
    } else {
        Rgb(0, 0, 0)
    };
    let (mut low, mut high) = (0., 1.);
    for _ in 0..8 {
        let middle = (low + high) / 2.;
        if vt::contrast(mix(color, endpoint, middle), bg) >= minimum {
            high = middle;
        } else {
            low = middle;
        }
    }
    mix(color, endpoint, high)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Style {
    kind: Kind,
    pub stripe: Rgb,
    pub tint: f32,
    foreground: Rgb,
    tinted_bg: Rgb,
    accent: gpui::Hsla,
    minimum: f32,
    prompt: Option<SourceColor>,
}

pub(super) fn search_highlight(accent: gpui::Hsla, selected: bool) -> gpui::Hsla {
    accent.opacity(if selected { 0.55 } else { 0.28 })
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Ink {
    pub rgb: Rgb,
    pub alpha: f32,
}

impl Ink {
    pub(super) fn original(cell: &Cell) -> Self {
        Self {
            rgb: cell.fg,
            alpha: if cell.faint { 0.6 } else { 1. },
        }
    }

    fn readable_on(mut self, bg: Rgb, minimum: f32) -> Self {
        // Leave a little room for 8-bit framebuffer rounding.
        let minimum = minimum.max(4.7);
        self.rgb = readable(self.rgb, bg, minimum);
        // SGR 2 normally uses 60% opacity. Raise it only as far as needed
        // when even a fully covered stroke would otherwise be unreadable.
        if self.alpha < 1. && vt::contrast(mix(bg, self.rgb, self.alpha), bg) < minimum {
            let (mut low, mut high) = (self.alpha, 1.);
            for _ in 0..8 {
                let mid = (low + high) * 0.5;
                if vt::contrast(mix(bg, self.rgb, mid), bg) >= minimum {
                    high = mid;
                } else {
                    low = mid;
                }
            }
            self.alpha = high;
        }
        self
    }
}

impl Style {
    fn new(kind: Kind, bg: Rgb, colors: &settings::Theme, minimum: f32) -> Self {
        let token = |key: &str| settings::rgb(&colors[key]);
        let light = bg.luminance() >= 0.179;
        let blues = [token("ansi4"), token("ansi12")];
        let accent = match kind {
            Kind::UserPrompt => blues[0],
            Kind::AutoInjected => {
                let violet = mix(token("ansi5"), token("muted"), 0.42);
                // Warm palettes can have a pink magenta and a tan muted
                // color. Cool just those palettes toward their light blue.
                if violet.0 > violet.2 {
                    mix(violet, blues[1], 0.43)
                } else {
                    violet
                }
            }
            Kind::Decision | Kind::Choice => mix(
                token("working"),
                token(if light { "ansi3" } else { "ansi11" }),
                0.38,
            ),
            Kind::Warning => mix(token("blocked"), token("ansi1"), 0.22),
            // Some themes use blue for "done". Keep summaries green.
            Kind::Summary => {
                let done = token("done");
                mix(
                    token(if light { "ansi2" } else { "ansi10" }),
                    done,
                    if done.1 > done.2 { 0.7 } else { 0.18 },
                )
            }
            Kind::Plain => unreachable!(),
        };
        let stripe = readable(accent, bg, 3.);
        let tint = if light { 0.065 } else { 0.085 }
            * match kind {
                Kind::Choice => 0.55,
                Kind::AutoInjected | Kind::UserPrompt => 0.72,
                _ => 1.,
            };
        let minimum = minimum.max(4.5);
        let tinted_bg = mix(bg, stripe, tint);
        let foreground = readable(accent, tinted_bg, minimum);
        Self {
            kind,
            stripe,
            tint,
            foreground,
            tinted_bg,
            accent: settings::parse_hex(&colors["accent"])
                .unwrap_or_else(|| settings::color("accent")),
            minimum,
            prompt: None,
        }
    }

    fn can_recolor(self, cell: &Cell) -> bool {
        if matches!(self.kind, Kind::UserPrompt | Kind::Choice)
            || cell.selection_bg.is_some()
            || cell.inverse
            || vt::preserves_graphics_color(&cell.text)
        {
            return false;
        }
        cell.fg_is_default
            || self.kind == Kind::AutoInjected
                && cell.source_fg.is_some_and(|source| {
                    prompt_blue(source)
                        && (matches!(source.index, Some(4 | 12)) || Some(source) == self.prompt)
                })
    }

    /// Search is painted after backgrounds and selection. Match that order
    /// for both active and inactive hits, using logical columns even for RTL.
    pub(super) fn paint_color(self, cell: &Cell, column: usize, spans: &[vt::SearchSpan]) -> Ink {
        let mut ink = Ink::original(cell);
        if !self.can_recolor(cell) {
            return ink;
        }
        if !spans.is_empty() {
            let mut bg = cell.painted_bg().unwrap_or(self.tinted_bg);
            let mut matched = false;
            for selected in [false, true] {
                for span in spans {
                    if span.selected == selected
                        && (span.start as usize..=span.end as usize).contains(&column)
                    {
                        let color = search_highlight(self.accent, selected).to_rgb();
                        let byte = |c: f32| (c * 255.).round() as u8;
                        bg = mix(
                            bg,
                            Rgb(byte(color.r), byte(color.g), byte(color.b)),
                            color.a,
                        );
                        matched = true;
                    }
                }
            }
            if matched {
                return ink.readable_on(bg, self.minimum);
            }
        }
        ink.rgb = self.foreground;
        if cell.faint {
            return ink.readable_on(cell.painted_bg().unwrap_or(self.tinted_bg), self.minimum);
        }
        if let Some(bg) = cell.bg {
            ink.rgb = readable(ink.rgb, bg, self.minimum);
        }
        ink
    }

    #[cfg(test)]
    pub(super) fn color(self, cell: &Cell) -> Rgb {
        self.paint_color(cell, 0, &[]).rgb
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vt::Vt;
    use Kind::*;

    fn agent_vt(cols: u16, rows: u16) -> Vt {
        let mut vt = Vt::new(cols, rows);
        vt.set_agent(true);
        vt
    }

    fn classify(lines: &[&str]) -> Vec<Kind> {
        let mut scanner = Scanner::default();
        let rows: Vec<_> = lines
            .iter()
            .map(|s| vt::TranscriptLine {
                text: s.to_string(),
                ..Default::default()
            })
            .collect();
        rows.iter()
            .enumerate()
            .map(|(i, line)| scanner.line(&line.text, None, 1, rows[i + 1..].iter()))
            .collect()
    }

    fn scan(vt: &mut Vt, highlighter: &mut Highlighter) -> Vec<Kind> {
        let (frame, transcript) = vt.captured_frame();
        highlighter
            .styles(
                &frame,
                transcript.as_ref(),
                true,
                &settings::Settings::default(),
            )
            .into_iter()
            .map(|s| s.map_or(Plain, |s| s.kind))
            .collect()
    }

    fn check_cached(vt: &mut Vt, highlighter: &mut Highlighter, expected: &[Kind]) {
        assert_eq!(scan(vt, highlighter), expected);
        assert_eq!(scan(vt, highlighter), expected);
        assert_eq!(scan(vt, &mut Highlighter::default()), expected);
        vt.invalidate_history();
        assert_eq!(
            scan(vt, &mut Highlighter::default()),
            expected,
            "fresh VT history"
        );
    }

    const RESPONSE: &str = "• [결정 필요] 실행?\r\n  1. 승인\r\n› 직접 입력\r\n[주의] 위험";
    const RESPONSE_KINDS: [Kind; 4] = [Decision, Choice, UserPrompt, Warning];

    fn check_later_response(vt: &mut Vt, h: &mut Highlighter) {
        vt.write(&b"\r\nline".repeat(250));
        vt.write(format!("\r\n{RESPONSE}").as_bytes());
        let result = scan(vt, h);
        assert_eq!(result[result.len() - 4..], RESPONSE_KINDS);
    }

    #[test]
    fn tool_output_owns_both_delimiters_across_the_paint_limit() {
        for prefix in ["  ", "│ "] {
            for count in [117, 118, 119, 250] {
                let mut vt = agent_vt(50, 4);
                vt.write(format!("• Ran cat README.md\r\n{prefix}```sh\r\n").as_bytes());
                vt.write(format!("{prefix}echo 1\r\n").repeat(count).as_bytes());
                vt.write(format!("{prefix}```\r\n{RESPONSE}").as_bytes());
                let mut h = Highlighter::default();
                check_cached(&mut vt, &mut h, &RESPONSE_KINDS);
                vt.scroll_to_top();
                check_cached(&mut vt, &mut h, &[Plain; 4]);
                vt.scroll_to_row(count);
                check_cached(&mut vt, &mut h, &[Plain, Plain, Plain, Decision]);
                vt.scroll_to_bottom();
                check_cached(&mut vt, &mut h, &RESPONSE_KINDS);
                check_later_response(&mut vt, &mut h);
            }
        }
    }

    #[test]
    fn tagged_xml_close_protects_examples_with_other_or_shorter_fences() {
        for (outer, nested) in [
            ("```", "~~~sh"),
            ("````", "```sh"),
            ("~~~", "```sh"),
            ("```", "```sh"),
        ] {
            let mut vt = agent_vt(50, 10);
            vt.write(format!("› <hc from=x>{outer}xml\r\n</hc>\r\n> example\r\n{nested}\r\n[주의] 예시\r\n{outer}</hc>\r\n{RESPONSE}").as_bytes());
            let mut h = Highlighter::default();
            check_cached(
                &mut vt,
                &mut h,
                &[
                    AutoInjected,
                    Plain,
                    Plain,
                    Plain,
                    Plain,
                    Plain,
                    Decision,
                    Choice,
                    UserPrompt,
                    Warning,
                ],
            );
            check_later_response(&mut vt, &mut h);
            vt.scroll_to_top();
            assert_eq!(scan(&mut vt, &mut h)[6..], RESPONSE_KINDS);
        }
    }

    #[test]
    fn missing_injected_fence_recovers_at_normalized_trailing_end_tags() {
        for last in [
            "  </hc>",
            "  │ </hc>",
            "echo 1</hc>",
            "</h\r\n  c>",
            "  > echo</\r\n  > h\r\n  > c>",
        ] {
            for color in ["\x1b[34m", ""] {
                let mut vt = agent_vt(50, 4);
                vt.write(
                    format!("{color}› <hc from=x>```sh\r\n  echo 1\r\n{last}\x1b[0m\r\n{RESPONSE}")
                        .as_bytes(),
                );
                let mut h = Highlighter::default();
                check_cached(&mut vt, &mut h, &RESPONSE_KINDS);
                vt.scroll_to_top();
                assert_eq!(scan(&mut vt, &mut h)[0], AutoInjected);
                vt.scroll_to_bottom();
                check_later_response(&mut vt, &mut h);
            }
        }
        for turn in ["› 직접 입력", "[주의] 실제", "응답"] {
            let mut vt = agent_vt(50, 4);
            vt.write(
                format!("\x1b[34m› <hc from=x>```sh\r\n  │ 끝</hc>\r\n\x1b[0m{turn}\r\n[완료]")
                    .as_bytes(),
            );
            assert_eq!(scan(&mut vt, &mut Highlighter::default())[3], Summary);
        }
    }

    #[test]
    fn resizing_away_and_back_invalidates_edited_history_and_prefix() {
        for (initial, extra) in [(150, 1), (150, 122), (600, 122), (600, 386)] {
            let mut vt = agent_vt(50, 3);
            vt.write(&b"same\r\n".repeat(initial));
            vt.write(b"```sh\r\n");
            vt.write(&b"same\r\n".repeat(extra - 1));
            vt.write("[주의] 실제\r\n› 지시\r\n[필독] 실제".as_bytes());
            let mut h = Highlighter::default();
            check_cached(&mut vt, &mut h, &[Plain; 3]);
            assert_eq!(vt.viewport_top_screen_row(), Some((initial + extra) as u32));
            let rows = 3 + extra as u16;
            vt.resize(50, rows, 8, 16);
            assert_eq!(vt.viewport_top_screen_row(), Some(initial as u32));
            vt.write(format!("\x1b[H\x1b[2Knormal\x1b[{rows};1H").as_bytes());
            vt.resize(50, 3, 8, 16);
            assert_eq!(vt.viewport_top_screen_row(), Some((initial + extra) as u32));
            check_cached(&mut vt, &mut h, &[Warning, UserPrompt, Decision]);
            vt.write(&b"\r\nsame".repeat(250));
            vt.write("\r\n[주의] 실제\r\n› 지시\r\n[필독] 실제".as_bytes());
            check_cached(&mut vt, &mut h, &[Warning, UserPrompt, Decision]);
        }
    }

    #[test]
    fn resizing_invalidates_the_next_capture_but_keeps_an_existing_held_frame() {
        let mut vt = agent_vt(50, 3);
        vt.write(b"```sh\r\n");
        vt.write(&b"same\r\n".repeat(700));
        vt.write("[주의]\r\n› 지시\r\n[필독]\x1b[?2026h".as_bytes());
        let (frozen, context) = vt.captured_frame();
        let mut h = Highlighter::default();
        vt.resize(50, 4, 8, 16);
        vt.write(b"\x1b[?2026l\x1b[3J");
        vt.resize(50, 3, 8, 16);
        check_cached(&mut vt, &mut h, &[Warning, UserPrompt, Decision]);
        h.scan(&frozen, context.as_ref().unwrap());
        assert_eq!(h.kinds.len(), 3);
        assert!(h.kinds.iter().all(|r| r.kind == Plain));
    }

    #[test]
    fn checkpoints_join_partial_rows_without_losing_the_first_prefix() {
        let mut vt = agent_vt(10, 4);
        vt.write(format!("› <hc from=x>{}</hc>\r\n[완료]", "a".repeat(9300)).as_bytes());
        let mut h = Highlighter::default();
        let _ = scan(&mut vt, &mut h);
        for top in [909, 888, 841, 700, 389, 899] {
            vt.scroll_to_row(top);
            assert_eq!(scan(&mut vt, &mut h), [AutoInjected; 4]);
            let cp = &h.history.as_ref().unwrap().checkpoint;
            assert!(cp.advanced < CHECKPOINT_STEP);
            assert!(cp.scanner.partial.starts_with("› <hc from=x>"));
            assert_eq!(cp.scanner.partial.chars().count(), cp.row as usize * 10);
        }
    }

    #[test]
    fn returning_from_the_top_rechecks_pruning_and_palette_epochs() {
        let mut vt = agent_vt(50, 3);
        vt.write(b"```sh\r\n");
        vt.write(&b"same\r\n".repeat(900));
        vt.write("[주의]\r\n› 지시\r\n[필독]".as_bytes());
        let mut h = Highlighter::default();
        assert_eq!(scan(&mut vt, &mut h), [Plain; 3]);
        vt.scroll_to_top();
        let _ = scan(&mut vt, &mut h);
        vt.scroll_to_bottom();
        assert_eq!(scan(&mut vt, &mut h), [Plain; 3]);
        assert!(h.history.as_ref().unwrap().checkpoint.advanced < CHECKPOINT_STEP);
        vt.write(b"\x1b]4;4;#e32024\x07");
        let _ = scan(&mut vt, &mut h);
        let cp = &h.history.as_ref().unwrap().checkpoint;
        assert_eq!(cp.advanced, cp.row);
        vt.scroll_to_top();
        let _ = scan(&mut vt, &mut h);
        vt.write(b"\x1b[3J");
        vt.write(&b"\r\nsame".repeat(899));
        vt.write("\r\n[주의]\r\n› 지시\r\n[필독]".as_bytes());
        vt.scroll_to_bottom();
        check_cached(&mut vt, &mut h, &[Warning, UserPrompt, Decision]);
    }

    #[test]
    fn natural_english_verbs_are_distinct_from_cli_log_headers() {
        for text in [
            "• Ran into a problem.",
            "• Ran out of space.",
            "• Checked and found two options.",
            "• Thought about the choices.",
            "• Worked on this yesterday.",
        ] {
            assert_eq!(
                classify(&[text, "  [결정 필요] 실행?", "  1. 승인", "  [주의] 위험"]),
                [Plain, Decision, Choice, Warning],
                "{text}"
            );
        }
        for text in [
            "• Ran cargo test --locked",
            "• Ran (cd src && ls)",
            "• Explored files",
            "• Explored 2 files",
            "• Thought for 1m 20s",
            "• Worked for 1m",
            "• Edited 1 file",
            "• Called mcp__tool",
            "⏺ Bash(ls)",
            "● Read",
        ] {
            assert_eq!(
                classify(&[text, "  [결정 필요] 예시", "[주의] 실제"]),
                [Plain, Plain, Warning],
                "{text}"
            );
            assert_eq!(
                classify(&[
                    text,
                    "",
                    "  [보류] 응답",
                    "  [결정 필요] 실행?",
                    "  1. 승인",
                    "  [주의] 위험"
                ]),
                [Plain, Plain, Warning, Decision, Choice, Warning],
                "{text}"
            );
        }
    }

    #[test]
    fn text_and_emoji_bullet_selectors_survive_viewport_and_history() {
        for selector in ['\u{fe0e}', '\u{fe0f}'] {
            for (header, body, top, next) in [
                ("[결정 필요] 실행?", "  1. 승인", Decision, Choice),
                ("Bash(ls)", "  [주의] 예시", Plain, Plain),
            ] {
                let mut vt = agent_vt(50, 2);
                vt.write(format!("⏺{selector} {header}\r\n{body}\r\n[완료] 실제").as_bytes());
                let mut h = Highlighter::default();
                vt.scroll_to_top();
                check_cached(&mut vt, &mut h, &[top, next]);
                vt.scroll_to_bottom();
                check_cached(&mut vt, &mut h, &[next, Summary]);
            }
        }
    }

    #[test]
    fn agy_blank_separator_restores_quoted_decision_and_all_choices() {
        for label in ["[결정 필요]", "[필독]"] {
            let header = format!("│ {label} 배포 일정 선택");
            assert_eq!(
                classify(&["• Ran cargo test --locked", &header, "│ 1. 예시"]),
                [Plain; 3]
            );
            assert_eq!(
                classify(&[
                    "• Ran cargo test --locked",
                    "",
                    &header,
                    "두 방법 중 하나를 골라 주세요.",
                    "1. 오늘",
                    "2. 내일"
                ]),
                [Plain, Plain, Decision, Choice, Choice, Choice]
            );
        }
    }

    // A fresh highlighter still uses the checkpoint prefix optimization.
    // Compare the entire state at each row against unabridged VT reads too.
    fn check_checkpoint_replay(vt: &mut Vt) {
        let (frame, transcript) = vt.captured_frame();
        let transcript = transcript.unwrap();
        let source = vt.captured_scrollback();
        let mut full = Scanner::default();
        let mut table = CheckpointTable::default();
        let mut previous = None;
        for y in 0..transcript.above.top + frame.rows.len() as u32 {
            let line = source.line(y).unwrap();
            if let Some(i) = y.checked_sub(transcript.above.top) {
                let i = i as usize;
                assert_eq!(visible_line(&frame.rows[i], transcript.wraps[i]), line);
            }
            full.append(&line);
            if !line.wraps {
                full.finish((y + 1..).map_while(|row| source.line(row)));
            }
            let cached =
                Checkpoint::capture(&source, y + 1, previous.as_ref(), &mut table).unwrap();
            assert_eq!(cached.scanner, full, "after physical row {y}");
            previous = Some(cached);
        }
    }

    // agy writes real CRLFs, with the same margin on both sides of a wrap.
    // Compare a whole frame with each smaller viewport as the text moves
    // through scrollback, including a new capture with no cached history.
    fn check_agy(cols: u16, rows: &[(&str, Kind)]) {
        let text = rows.iter().map(|r| r.0).collect::<Vec<_>>().join("\r\n");
        let expected: Vec<_> = rows.iter().map(|r| r.1).collect();
        let mut vt = agent_vt(cols, rows.len() as u16);
        vt.write(text.as_bytes());
        let context = vt.captured_frame().1.unwrap();
        assert_eq!(context.above.top, 0);
        assert!(!context.wraps.contains(&true));
        check_cached(&mut vt, &mut Highlighter::default(), &expected);

        let mut vt = agent_vt(cols, 3);
        let start = CHECKPOINT_STEP as usize + MAX_ROWS - 2;
        vt.write(&b"ordinary text\r\n".repeat(start));
        vt.write(text.as_bytes());
        check_checkpoint_replay(&mut vt);
        let mut h = Highlighter::default();
        for (i, window) in expected.windows(3).enumerate() {
            vt.scroll_to_row(start + i);
            check_cached(&mut vt, &mut h, window);
        }
    }

    fn check_scroll_both_ways(cols: u16, text: &str, expected: &[Kind]) {
        let mut vt = agent_vt(cols, 3);
        vt.write(text.as_bytes());
        let bottom = expected.len() - 3;
        assert_eq!(vt.viewport_top_screen_row(), Some(bottom as u32));
        let mut h = Highlighter::default();
        for top in (0..=bottom).chain((0..bottom).rev()) {
            vt.scroll_to_row(top);
            assert_eq!(scan(&mut vt, &mut h), &expected[top..top + 3], "top {top}");
            check_checkpoint_replay(&mut vt);
        }
        for (top, window) in expected.windows(3).enumerate() {
            vt.scroll_to_row(top);
            vt.invalidate_history();
            assert_eq!(
                scan(&mut vt, &mut Highlighter::default()),
                window,
                "cold top {top}"
            );
        }
    }

    fn check_fence_boundary(rows: &[(&str, Kind)]) {
        check_agy(80, rows);
        // Leave the entire example behind two checkpoint boundaries.
        let mut vt = agent_vt(80, 4);
        for (line, _) in rows {
            vt.write(line.as_bytes());
            vt.write(b"\r\n");
        }
        vt.write(&b"line\r\n".repeat(520));
        vt.write(
            "• [완료] 실제\r\n› 직접 입력\r\n> <hc from=x>자동</hc>\r\n[주의] 실제".as_bytes(),
        );
        check_cached(
            &mut vt,
            &mut Highlighter::default(),
            &[Summary, UserPrompt, AutoInjected, Warning],
        );
    }

    #[test]
    fn quoted_fence_keeps_outdented_reply_examples_until_its_close() {
        check_fence_boundary(&[
            ("  [필독] 예시", Decision),
            ("  │ ```text", Plain),
            ("• [완료] 예시", Plain),
            ("  │ ```", Plain),
            ("  1. 지금", Choice),
            ("  2. 나중에", Choice),
            ("› 직접 입력", UserPrompt),
            ("> <hc from=x>자동</hc>", AutoInjected),
            ("[주의] 실제", Warning),
        ]);
    }

    #[test]
    fn indented_quotes_resume_tool_output_after_a_gap() {
        for (quote, reply, kind) in [
            ("  │ [필독] 예시", "[필독] 실제", Decision),
            ("  │ [주의] 예시", "• [완료] 실제", Summary),
        ] {
            check_fence_boundary(&[
                ("• Ran cat task.txt", Plain),
                ("", Plain),
                (quote, Plain),
                ("│ ```sh", Plain),
                ("› 직접 입력", UserPrompt),
                ("> <hc from=x>자동</hc>", AutoInjected),
                (reply, kind),
            ]);
        }
        for tool in ["● Ran (git diff)", "● Edited 1 file (main.js)"] {
            for (reply, kind) in [
                ("  [보류] 실제", Warning),
                ("  [차단] 실제", Warning),
                ("  • [바로 실행 가능] 실제", Summary),
                ("  [결정 필요] 실제", Decision),
            ] {
                assert_eq!(classify(&[tool, "", reply]), [Plain, Plain, kind]);
            }
        }
    }

    #[test]
    fn repeated_output_markers_at_tool_indent_survive_gaps() {
        check_fence_boundary(&[
            ("• Ran git diff", Plain),
            ("", Plain),
            ("\x1b[32m+ [완료] 예시\x1b[0m", Plain),
            ("", Plain),
            ("\x1b[31m- [주의] 예시\x1b[0m", Plain),
            ("\x1b[32m+ ```sh\x1b[0m", Plain),
            ("• [완료] 실제", Summary),
            ("› 직접 입력", UserPrompt),
            ("> <hc from=x>자동</hc>", AutoInjected),
            ("[필독] 실제", Decision),
        ]);
        for marker in ["└ file2", "⎿ file2"] {
            check_fence_boundary(&[
                ("• Edited 2 files (+9 -2)", Plain),
                ("  └ file1", Plain),
                ("", Plain),
                (marker, Plain),
                ("  [결정 필요] 예시", Plain),
                ("  ```sh", Plain),
                ("• [완료] 실제", Summary),
            ]);
        }
    }

    #[test]
    fn output_markers_after_empty_tool_headers_own_example_fences() {
        for marker in [
            "  ⎿  output",
            "  └ file",
            "  \x1b[32m+ [완료] 추가\x1b[0m",
            "\x1b[31m- [주의] 삭제\x1b[0m",
        ] {
            let mut vt = agent_vt(174, 4);
            vt.write(
                format!("⏺ Bash(cat task.md)\r\n\r\n{marker}\r\n  [결정 필요] 예시\r\n  ```sh\r\n")
                    .as_bytes(),
            );
            vt.write(&b"line\r\n".repeat(500));
            vt.write(
                "• [완료] 실제\r\n› 사용자가 입력\r\n> <hc from=x>문장</hc>\r\n[결정 필요] 실제"
                    .as_bytes(),
            );
            let mut h = Highlighter::default();
            let tail = [Summary, UserPrompt, AutoInjected, Decision];
            check_cached(&mut vt, &mut h, &tail);
            vt.scroll_to_row(1);
            check_cached(&mut vt, &mut h, &[Plain; 4]);
            vt.scroll_to_bottom();
            check_cached(&mut vt, &mut h, &tail);
        }
    }

    #[test]
    fn decision_tree_rows_and_claude_markers_are_viewport_independent() {
        for marker in ["└", "⎿"] {
            check_scroll_both_ways(64,
                &format!("intro\r\n  [결정 필요] 어떤 경로?\r\n  • 첫 번째 폴더\r\n    {marker} src\r\n  2. 두 번째 폴더"),
                &[Plain, Decision, Choice, Choice, Choice]);
        }
        check_scroll_both_ways(
            64,
            "• 프로젝트 구조\r\n  └ src\r\n\r\n  [결정 필요] 실행?",
            &[Plain, Plain, Plain, Decision],
        );
        check_scroll_both_ways(
            64,
            "intro\r\nabc\r\n⏺ Custom\r\n  ⎿  output\r\n  [결정 필요] 예시\r\n[완료]",
            &[Plain, Plain, Plain, Plain, Plain, Summary],
        );
        for tool in [
            "• Edited src/core/combat.gd (+6 -3)",
            "• Edited 2 files (+9 -2)",
        ] {
            assert!(tool_log(tool));
            check_scroll_both_ways(
                64,
                &format!(
                    "intro\r\nabc\r\n{tool}\r\n  └ file1\r\n\r\n  [보류] 예시\r\n• [완료] 실제"
                ),
                &[Plain, Plain, Plain, Plain, Plain, Plain, Summary],
            );
        }
    }

    #[test]
    fn custom_tools_under_decisions_keep_their_output_marker() {
        for bullet in ["⏺", "●"] {
            for gap in ["", "\r\n"] {
                let text = format!(
                    "  [결정 필요] 선택\r\n{gap}  {bullet} Custom\r\n    ⎿  ```sh\r\n       echo 1\r\n       ```"
                );
                let mut expected = vec![Plain; text.lines().count()];
                expected[0] = Decision;
                check_scroll_both_ways(80, &text, &expected);
                check_tool_reply(80, &text);
            }
        }
        assert_eq!(
            classify(&["  [결정 필요] 선택", "  ⏺ [주의] 위험", "  ● [완료] 실제"]),
            [Decision, Warning, Summary]
        );
        for bullet in ["•", "◦", "-", "*", "+", "1."] {
            assert_eq!(
                classify(&["  [결정 필요] 선택", &format!("  {bullet} A")]),
                [Decision, Choice]
            );
        }
    }

    // Check the last four output rows and the reply both immediately and
    // after the example has moved past one or two history checkpoints.
    fn check_tool_reply(cols: u16, text: &str) {
        for gap in [0, 260, 520] {
            let mut vt = agent_vt(cols, 4);
            vt.write(text.as_bytes());
            let mut h = Highlighter::default();
            check_cached(&mut vt, &mut h, &[Plain; 4]);
            vt.write(&b"\r\nline".repeat(gap));
            vt.write(
                "\r\n• [완료] 실제\r\n› 직접 입력\r\n> <hc from=x>자동</hc>\r\n[결정 필요] 실행?"
                    .as_bytes(),
            );
            check_cached(
                &mut vt,
                &mut h,
                &[Summary, UserPrompt, AutoInjected, Decision],
            );
        }
    }

    #[test]
    fn collapse_hints_in_output_require_a_wrapped_command() {
        for cols in [174, 212] {
            check_tool_reply(
                cols,
                "• Ran cat transcript.txt\r\n  ```text (ctrl+o to expand)\r\n\r\n  sample\r\n  ```",
            );
            check_tool_reply(
                cols,
                "• Ran cat transcript.txt\r\n  sample log (ctrl+o to expand)\r\n\r\n  [필독] 예시",
            );
            // Even at a word-wrap boundary, a fence starts output.
            let head = format!("• Ran cat {}", "a".repeat(usize::from(cols) - 13));
            check_tool_reply(
                cols,
                &format!("{head}\r\n  ```text (ctrl+o to expand)\r\n\r\n  [필독] 예시\r\n  ```"),
            );
        }
    }

    #[test]
    fn first_tool_output_marker_survives_a_long_logical_line() {
        for cols in [174, 212] {
            for height in [119, 120, 121, 280] {
                let value = "a".repeat((height - 1) * usize::from(cols) + 3);
                check_tool_reply(
                    cols,
                    &format!(
                        "⏺ Custom\r\n  ⎿  {{\"value\":\"{value}\"}}\r\n  [필독] 예시\r\n  ```sh"
                    ),
                );
            }
        }
    }

    #[test]
    fn quoted_tool_fences_survive_gaps_at_the_tool_indent() {
        for text in [
            "• Ran cat example.md\r\n│ ```sh\r\n│ echo 1\r\n\r\n│ ```",
            "⏺ Custom\r\n  ⎿  output\r\n│ ```sh\r\n\r\n│ ```",
            "• Ran cat example.md\r\n│ ```sh\r\n\r\n│ echo 2\r\n│ ```",
        ] {
            check_tool_reply(80, text);
        }
        check_agy(
            80,
            &[
                ("• Ran cat example.md", Plain),
                ("│ ~~~~sh", Plain),
                ("│ ~~~", Plain),
                ("│ ```", Plain),
                ("", Plain),
                ("│ [필독] 예시", Plain),
                ("│ ~~~~", Plain),
                ("", Plain),
                ("│ [결정 필요] 실제", Decision),
            ],
        );
    }

    #[test]
    fn marked_tool_fences_end_before_quoted_decisions() {
        for start in MARKED_TOOL_FENCES {
            for count in [1, MAX_ROWS + 1, 521] {
                let output = "\r\n     echo hi".repeat(count);
                check_marked_tool_fence(
                    &format!("{start}{output}\r\n     ```\r\n\r\n│ [결정 필요] 실제\r\n│ 1. 승인\r\n│ 2. 취소\r\n[완료] 실제"),
                    &[Decision, Choice, Choice, Summary],
                );
            }
        }
    }

    #[test]
    fn marked_tool_fences_own_quoted_closes_after_blank_lines() {
        for start in MARKED_TOOL_FENCES {
            for gap in [0, MAX_ROWS + 1, 521] {
                let lines = "\r\nline".repeat(gap);
                check_marked_tool_fence(
                    &format!("{start}\r\n│ echo 1\r\n\r\n│ ```{lines}\r\n• [완료] 실제\r\n› 직접 입력\r\n> <hc from=x>자동</hc>\r\n  [결정 필요] 실행?\r\n  1. 승인"),
                    &[Summary, UserPrompt, AutoInjected, Decision, Choice],
                );
            }
        }
    }

    const MARKED_TOOL_FENCES: [&str; 8] = [
        "⏺ Custom\r\n  ⎿  ```sh",
        "⏺ Bash(cat task.md)\r\n  ⎿  ```sh",
        "• Ran cat task.md\r\n  └ ```sh",
        "⏺ Custom\r\n  ⎿  │ ```sh",
        "• Ran cat task.md\r\n\r\n  └ ```sh",
        "• Ran git diff\r\n\x1b[32m+```sh\x1b[0m",
        "• Ran git diff\r\n\x1b[32m+ ```sh\x1b[0m",
        "• Ran git diff\r\n\x1b[31m-```sh\x1b[0m",
    ];

    fn check_marked_tool_fence(text: &str, expected: &[Kind]) {
        let mut vt = agent_vt(80, expected.len() as u16);
        vt.write(text.as_bytes());
        let mut h = Highlighter::default();
        check_cached(&mut vt, &mut h, expected);
        assert_eq!(h.history.as_ref().unwrap().checkpoint.scanner.fence, None);
        check_checkpoint_replay(&mut vt);
        vt.scroll_to_top();
        check_cached(&mut vt, &mut h, &vec![Plain; expected.len()]);
        vt.scroll_to_bottom();
        check_cached(&mut vt, &mut h, expected);
    }

    #[test]
    fn markdown_links_continue_word_wrapped_headers() {
        for cols in [80, 174, 212] {
            let title = format!("  [결정 필요] {}", "a".repeat(usize::from(cols) - 20));
            let link = "  [문서](./README.md) 확인";
            check_agy(
                cols,
                &[
                    (&title, Decision),
                    (link, Decision),
                    ("", Plain),
                    ("  1. 지금", Choice),
                    ("  2. 나중에", Choice),
                ],
            );
            let tail = "a".repeat(usize::from(cols) - 14);
            check_agy(
                cols,
                &[
                    (&format!("  [차단] {tail}"), Warning),
                    (link, Warning),
                    (&format!("  [완료] {tail}"), Summary),
                    (link, Summary),
                    (&title, Decision),
                    ("  [참고] 메모", Plain),
                    ("  [결정 필요] 선택", Decision),
                    (link, Plain),
                    (&title, Decision),
                    ("  [주의](./README.md)", Warning),
                ],
            );
        }
    }

    #[test]
    fn markdown_links_continue_word_wrapped_nested_choices() {
        for cols in [80, 174, 212] {
            let nested = format!("    • {}", "a".repeat(usize::from(cols) - 11));
            let link = "    [문서](./README.md) 확인";
            check_agy(
                cols,
                &[
                    ("  [결정 필요] 선택", Decision),
                    ("  1. 먼저 확인", Choice),
                    (&nested, Choice),
                    (link, Choice),
                    ("  2. 나중에", Choice),
                ],
            );
            check_agy(
                cols,
                &[
                    ("  [결정 필요] 선택", Decision),
                    ("    • 짧게", Choice),
                    (link, Plain),
                    ("  [결정 필요] 선택", Decision),
                    (&nested, Choice),
                    ("", Plain),
                    (link, Plain),
                    ("  [결정 필요] 선택", Decision),
                    (&nested, Choice),
                    ("    [참고] 메모", Plain),
                    ("  [결정 필요] 선택", Decision),
                    (&nested, Choice),
                    ("  [문서](./README.md) 확인", Plain),
                ],
            );
        }
    }

    #[test]
    fn markdown_links_continue_only_word_wrapped_choices() {
        for cols in [80, 174] {
            let option = format!("  1. {}", "a".repeat(usize::from(cols) - 10));
            let link = "  [문서](./README.md) 확인";
            check_agy(
                cols,
                &[
                    ("  [결정 필요] 선택", Decision),
                    (&option, Choice),
                    (link, Choice),
                    ("  2. B", Choice),
                    ("  [결정 필요] 선택", Decision),
                    ("  1. A", Choice),
                    ("  [문서](./README.md)", Plain),
                    ("  [결정 필요] 선택", Decision),
                    ("  1. A", Choice),
                    ("  [참고] 메모", Plain),
                    ("  [결정 필요] 선택", Decision),
                    (&option, Choice),
                    ("  [참고] 메모", Plain),
                    ("  [결정 필요] 선택", Decision),
                    (&option, Choice),
                    ("  [주의](./README.md)", Warning),
                ],
            );
        }
    }

    #[test]
    fn collapsed_command_continuation_is_not_the_tool_body() {
        for (cols, count) in [(174, 142), (212, 180)] {
            let head = format!("● Ran (git diff --check -- {}", "a".repeat(count));
            check_agy(
                cols,
                &[
                    (&head, Plain),
                    ("  src/vt.rs) (ctrl+o to expand)", Plain),
                    ("", Plain),
                    ("  [차단] 문제", Warning),
                    ("  [결정 필요] 조치", Decision),
                    ("  1. A", Choice),
                    ("  2. B", Choice),
                ],
            );
        }
        assert_eq!(
            classify(&[
                "● Ran (cat example)",
                "  ⎿  (ctrl+o to expand)",
                "",
                "  [주의] 예시",
                "● [완료] 실제"
            ]),
            [Plain, Plain, Plain, Plain, Summary]
        );
    }

    #[test]
    fn collapsed_command_hint_can_wrap_between_words() {
        for (count, prefix, rest) in [
            (138, "(ctrl+o to", "  expand)"),
            (141, "(ctrl+o", "  to expand)"),
        ] {
            let head = format!("● Ran (git diff -- {}) {prefix}", "a".repeat(count));
            check_agy(
                174,
                &[
                    (&head, Plain),
                    (rest, Plain),
                    ("", Plain),
                    ("  [차단] 실제", Warning),
                    ("  [결정 필요] 다음 진행 방향", Decision),
                    ("", Plain),
                    ("  1. 지금", Choice),
                    ("  2. 나중에", Choice),
                    ("  ──────", Plain),
                    ("  [완료] 실제", Summary),
                ],
            );
        }
        // Matching fragments without a word wrap are just output.
        check_agy(
            174,
            &[
                ("● Ran (git diff) (ctrl+o to", Plain),
                ("  expand)", Plain),
                ("", Plain),
                ("  [차단] 예시", Plain),
                ("• [완료] 실제", Summary),
            ],
        );
    }

    #[test]
    fn collapsed_command_can_span_three_lines() {
        let head = format!("● Ran (git diff -- {}", "a".repeat(150));
        let middle = format!("  {}", "b".repeat(165));
        check_agy(
            174,
            &[
                (&head, Plain),
                (&middle, Plain),
                ("  src/vt.rs) (ctrl+o to expand)", Plain),
                ("", Plain),
                ("  [차단] 실제", Warning),
            ],
        );
        // Without a hint, wrapped output still owns indented examples.
        // A later hint in ordinary output cannot undo that decision.
        check_agy(
            174,
            &[
                (&head, Plain),
                (&middle, Plain),
                ("", Plain),
                ("  [차단] 예시", Plain),
                (&head, Plain),
                (&middle, Plain),
                ("  ok", Plain),
                ("  output (ctrl+o to expand)", Plain),
                ("", Plain),
                ("  [차단] 예시", Plain),
                ("• [완료] 실제", Summary),
            ],
        );
    }

    #[test]
    fn issue_references_continue_wrapped_choices_but_headings_end_them() {
        let option = format!("  1. {}", "a".repeat(70));
        check_agy(
            80,
            &[
                ("  [결정 필요] 선택", Decision),
                ("", Plain),
                (&option, Choice),
                ("  #1659 이슈를 닫습니다.", Choice),
                ("  2. 이슈를 유지합니다.", Choice),
                ("  ──────", Plain),
                ("  [필독] 선택", Decision),
                (&option, Choice),
                ("  ## 제목", Plain),
                ("  2. 다음", Plain),
                (&format!("  [보류] {}", "a".repeat(66)), Warning),
                ("  #1659 참조", Warning),
            ],
        );
    }

    #[test]
    fn decision_choices_resume_after_an_immediate_code_fence() {
        check_scroll_both_ways(64,
            "  [결정 필요] 아래 명령을 실행할까요?\r\n  ```sh\r\n  cargo test\r\n  ```\r\n  1. 지금\r\n  2. 나중에",
            &[Decision, Plain, Plain, Plain, Choice, Choice]);
    }

    #[test]
    fn narrow_rows_do_not_extend_short_headers_and_choices() {
        for (start, row, n, first) in [
            ("  [보류]", "  ok", 128, &[Warning][..]),
            ("[필독]\r\n1. A", "일반", 25, &[Decision, Choice][..]),
        ] {
            let mut vt = agent_vt(8, (first.len() + n) as u16);
            vt.write(start.as_bytes());
            vt.write(format!("\r\n{row}").repeat(n).as_bytes());
            let mut expected = vec![Plain; first.len() + n];
            expected[..first.len()].copy_from_slice(first);
            check_cached(&mut vt, &mut Highlighter::default(), &expected);
        }
    }

    #[test]
    fn hard_wrap_margin_scales_with_grid_width() {
        for (cols, margin) in [(24, 1), (48, 3), (80, 4), (174, 4), (212, 4)] {
            // Six cells in the next word and one separating space.
            let used = cols - margin - 7;
            let head = format!("  [보류] {}", "x".repeat(used as usize - 9));
            let long = format!("{head}x");
            check_agy(
                cols,
                &[
                    (&head, Warning),
                    ("  다음줄", Plain),
                    (&long, Warning),
                    ("  다음줄", Warning),
                    ("  [필독]", Decision),
                    (&format!("  1. {}", "a".repeat(used as usize - 4)), Choice),
                    ("  다음줄", Choice),
                    ("  2. 끝", Choice),
                ],
            );
        }
    }

    #[test]
    fn hidden_wide_indent_is_the_same_on_screen_and_in_scrollback() {
        for first in [
            "\x1b[8m\u{3000}\x1b[0m",
            "\u{3000}",
            "  ",
            "\x1b[8m한\x1b[0m",
        ] {
            for next in [first, "  "] {
                let text = format!("{first}[보류] 12345678901234\r\n{next}이어짐\r\nend\r\nend");
                check_scroll_both_ways(24, &text, &[Warning, Warning, Plain, Plain]);
            }
        }
    }

    #[test]
    fn hidden_last_cell_is_not_a_wide_wrap_spacer() {
        check_scroll_both_ways(8, "    [필\x1b[8mX\x1b[0m독]\r\n1. A\r\n2. B", &[Plain; 4]);
        check_scroll_both_ways(
            8,
            "    [필독]\r\n1. A\r\n2. B",
            &[Decision, Decision, Choice, Choice],
        );
    }

    #[test]
    fn agy_collapsed_tools_then_indented_headers_and_wrapped_choices() {
        check_agy(174, &[
            ("> <hc from=\"t591\" reach=\"hc send t591\">두 작업의 진행 상황을 알려 주세요.</hc>", AutoInjected),
            ("▸ Thought", Plain),
            ("○ Thought", Plain),
            ("● Explored 1 file (main.js)", Plain),
            ("● Ran (git status --short)", Plain),
            ("● Edited 1 file (main.js)", Plain),
            ("● Ran (git diff --check) (ctrl+o to expand)", Plain),
            ("", Plain),
            ("  [보류] usage-limits와 터미널 색 구분 작업은 범위가 달라서 이번 반영을 어디까지 진행할지 먼저 결정해야 합니다. 두 작업을 함께 진행하면 한 번 더 검토가 필요할 수 있어", Warning),
            ("  R1에서 작업 범위를 먼저 확인하겠습니다.", Warning),
            ("  ──────", Plain),
            ("  • [바로 실행 가능] usage-limits", Summary),
            ("  • [보류] 터미널 색 구분", Warning),
            ("  • [주의] / [미검증]", Warning),
            ("  ──────", Plain),
            ("  [결정 필요] 다음 진행 방향", Decision),
            ("", Plain),
            ("  1. usage-limits만 먼저 반영하고 터미널 색 구분은 별도 작업 단위로 분리합니다. 이번 요청에서 수정한 설정과 검사 관련 파일 세 개(main.js, zones.check.cjs,", Choice),
            ("  windows.check.cjs)은 함께 반영합니다.", Choice),
            ("  2. 터미널 색 구분만 반영합니다.", Choice),
            ("  3. 두 변경을 한 번에 적용합니다. 두 탭에서 같은 결과를 확인해야 합니다. 터미널에서 긴 선택지가 줄을 바꾸거나 도구 실행 결과가 출력된 뒤에도 모든 태그와 선택지 강조가", Choice),
            ("  유지되는지 확인합니다.", Choice),
        ]);
    }

    #[test]
    fn agy_wrapped_bullets_stop_at_the_rendered_rule() {
        check_agy(174, &[
            ("  [완료] 터미널 색 구분 적용", Summary),
            ("  [필독] 확인한 항목", Decision),
            ("  • 터미널 색 구분 적용 후에도 에이전트의 긴 응답이 두 줄로 나뉘면 첫 번째 선택지에만 강조가 남았습니다. 두 번째 이후의 선택지도 마찬가지였습니다. 이제 선택지 강조가 끊기지", Choice),
            ("  않고, 뒤따르는 항목도 같은 색으로 보입니다.", Choice),
            ("  • 실행 로그를 접은 뒤 바로 이어지는 답변의 두 칸 들여쓰기를 도구 본문으로 인식했습니다. 일부 태그가 화면에 표시되지 않았습니다. 이제 빈 줄이 있는 경우에는 다음 응답의", Choice),
            ("  제목을 강조합니다.", Choice),
            ("  • 화면 위로 올라간 대화는 마지막 체크포인트부터 다시 읽습니다. 가로 폭을 줄이고 위아래로 스크롤할 때 선택지와 제목이 여러 줄로 나뉘더라도 처음부터 읽은 경우와 비교해", Choice),
            ("  차이가 없습니다.", Choice),
            ("  ──────", Plain),
            ("  반영 내역 요약", Plain),
        ]);
    }

    #[test]
    fn agy_narrow_headers_keep_their_kind_across_word_wraps() {
        check_agy(80, &[
            ("  [보류] 릴리스에 포함할 변경을 하나만 고른 뒤에 다음 배포 작업을 진행할 수", Warning),
            ("  있습니다.", Warning),
            ("  [완료] 현재 터미널에서 한글과 영문이 섞인 목록의 80열 고정 폭 줄바꿈을", Summary),
            ("  검증했습니다.", Summary),
            ("  • [바로 실행 가능] 로컬 저장소의 변경 파일과 테스트, 빌드 결과를 모두 확인하고", Summary),
            ("  보고합니다.", Summary),
            ("  [결정 필요] 설치를 진행하기 전 아래 두 가지 방법 중 원하는 배포 시점을 선택해", Decision),
            ("  주세요.", Decision),
            ("  1. 지금", Choice),
            ("  2. 다음 주", Choice),
            ("  정리", Plain),
        ]);
    }

    #[test]
    fn agy_tool_bodies_protect_cli_examples_across_blanks() {
        check_agy(
            48,
            &[
                ("• Edited 2 files (+9 -2)", Plain),
                ("  └ file1", Plain),
                ("", Plain),
                ("  └ file2", Plain),
                ("• [완료]", Summary),
                ("⏺ Bash(ls)", Plain),
                ("  ⎿  output", Plain),
                ("", Plain),
                ("  [결정 필요] 예시", Plain),
                ("⏺ [주의]", Warning),
            ],
        );
    }

    #[test]
    fn agy_rules_end_headers_and_choices_even_at_the_right_edge() {
        for marker in ['─', '━', '═', '-', '=', '*', '_'] {
            let rule = format!("  │ {marker}{marker}{marker}  ");
            assert_eq!(
                classify(&["  [필독]", &rule, "  1. 다음"]),
                [Decision, Plain, Plain]
            );
        }
        for text in ["──", "━─━", "- - -", "___xyz", "abc"] {
            assert!(!horizontal_rule(text));
        }
        check_agy(
            24,
            &[
                ("  [완료] 123456789012", Summary),
                ("  ──────", Plain),
                ("  [결정 필요] 1234567", Decision),
                ("  ──────", Plain),
                ("  1. 다음", Plain),
                ("  [필독]", Decision),
                ("  1. 12345678901234567", Choice),
                ("  ──────", Plain),
                ("  2. 다음", Plain),
            ],
        );
    }

    #[test]
    fn agy_wrapping_does_not_spend_intro_lines_or_cross_a_blank() {
        check_agy(
            24,
            &[
                ("  [필독]", Decision),
                ("  설명 12345678901234", Choice),
                ("  다음 줄", Choice),
                ("  둘째", Choice),
                ("  셋째", Plain),
                ("  [결정 필요]", Decision),
                ("  1. 12345678901234567", Choice),
                ("", Plain),
                ("  정리", Plain),
                ("  [보류] 123456789012", Warning),
                ("", Plain),
                ("  다음 단락", Plain),
                ("  [필독]", Decision),
                ("  1. 12345678901234567", Choice),
                ("  ```", Plain),
                ("  ```", Plain),
                ("  정리", Plain),
            ],
        );
    }

    #[test]
    fn agy_word_width_uses_the_first_and_last_physical_rows() {
        let mut vt = agent_vt(24, 6);
        vt.write(format!(
            "  │ 한글e\u{301}  다음\x1b[8mX\x1b[0m\r\n  [보류] {}\r\n  │ 한글 abcdefghijklmnop\r\n  정리",
            "a".repeat(34)
        ).as_bytes());
        check_checkpoint_replay(&mut vt);
        let source = vt.captured_scrollback();
        let first = source.line(0).unwrap();
        assert_eq!((first.cols, first.used, first.first_word), (24, 15, 5));
        assert_eq!(source.line(2).unwrap().used, 19);
        assert_eq!(source.line(3).unwrap().first_word, 4);
        assert_eq!(source.line(4).unwrap().used, 1);
        check_cached(
            &mut vt,
            &mut Highlighter::default(),
            &[Plain, Warning, Warning, Warning, Warning, Plain],
        );
    }

    #[test]
    fn the_opening_logical_line_keeps_one_style_even_past_120_physical_rows() {
        let mut vt = agent_vt(10, 4);
        vt.write(format!("› <hc from=x>{}</hc>\r\n[완료]", "a".repeat(1310)).as_bytes());
        let mut h = Highlighter::default();
        vt.scroll_to_row(119);
        check_cached(&mut vt, &mut h, &[AutoInjected; 4]);
        vt.scroll_to_bottom();
        check_cached(
            &mut vt,
            &mut h,
            &[AutoInjected, AutoInjected, AutoInjected, Summary],
        );
    }

    #[test]
    fn reverse_scroll_replays_at_most_one_checkpoint_interval() {
        let mut vt = agent_vt(96, 24);
        vt.write(&b"same\r\n".repeat(3023));
        let mut h = Highlighter::default();
        let _ = scan(&mut vt, &mut h);
        for top in [2999, 2998, 2910, 2681, 2680, 2679, 2450, 2679, 2999, 3000] {
            vt.scroll_to_row(top);
            let _ = scan(&mut vt, &mut h);
            let history = h.history.as_ref().unwrap();
            assert_eq!(history.top, top as u32);
            assert!(
                history.checkpoint.advanced <= 256,
                "{}",
                history.checkpoint.advanced
            );
        }
    }

    #[test]
    fn a_missing_injection_end_still_expires_outside_a_fence() {
        let mut vt = agent_vt(50, 3);
        vt.write("› <hc from=x>지시\r\n".as_bytes());
        vt.write(&b"line\r\n".repeat(MAX_ROWS - 1));
        vt.write("[주의] 실제\r\n[결정 필요] 실제\r\n  1. 선택".as_bytes());
        check_cached(
            &mut vt,
            &mut Highlighter::default(),
            &[Warning, Decision, Choice],
        );
    }

    #[test]
    fn incremental_and_cold_scans_agree_across_the_injected_fence_boundary() {
        let mut vt = agent_vt(50, 4);
        vt.write(&b"before\r\n".repeat(130));
        vt.write("› <hc from=x>```xml\r\n".as_bytes());
        vt.write(&b"text\r\n".repeat(124));
        vt.write("</hc>\r\n> example\r\n[주의] 예시\r\nbody\r\n```</hc>\r\n[완료] 실제".as_bytes());
        let mut h = Highlighter::default();
        vt.scroll_to_row(249);
        check_cached(&mut vt, &mut h, &[Plain; 4]);
        vt.scroll_to_row(255);
        check_cached(&mut vt, &mut h, &[Plain; 4]);
        assert_eq!(h.history.as_ref().unwrap().checkpoint.advanced, 6);
        vt.set_agent(false);
        vt.set_agent(true);
        check_cached(&mut vt, &mut h, &[Plain; 4]);
        assert_eq!(h.history.as_ref().unwrap().checkpoint.advanced, 135);
        vt.scroll_to_bottom();
        check_cached(&mut vt, &mut h, &[Plain, Plain, Plain, Summary]);
    }

    #[test]
    fn checkpoints_preserve_a_partial_logical_line_at_two_columns() {
        let mut vt = agent_vt(2, 9);
        vt.write(b"```sh\r\n");
        vt.write(&b"x\r\n".repeat(118));
        vt.write("[주의]\r\n```\r\n[완료]".as_bytes());
        let mut h = Highlighter::default();
        vt.scroll_to_row(121);
        let expected = [
            Plain, Plain, Plain, Plain, Plain, Plain, Summary, Summary, Summary,
        ];
        check_cached(&mut vt, &mut h, &expected);
        let checkpoint = &h.history.as_ref().unwrap().checkpoint;
        assert_eq!(
            (checkpoint.row, checkpoint.scanner.partial.as_str()),
            (1, "``")
        );
        vt.scroll_to_row(120);
        assert_eq!(scan(&mut vt, &mut h)[5..], [Plain, Plain, Summary, Summary]);
        vt.scroll_to_bottom();
        check_cached(
            &mut vt,
            &mut h,
            &[
                Plain, Plain, Plain, Plain, Plain, Summary, Summary, Summary, Summary,
            ],
        );
    }

    #[test]
    fn long_history_injections_and_tool_output_replay_the_actual_boundaries() {
        for (opening, end, expected) in [
            ("› <hc from=x>```xml", "```</hc>", Plain),
            ("• Ran cat example\r\n  ```sh", "  output", Warning),
        ] {
            let mut vt = agent_vt(44, 3);
            vt.write(format!("{opening}\r\n").as_bytes());
            vt.write(&b"line\r\n".repeat(250));
            vt.write(format!("[주의] 예시\r\n{end}\r\n[완료] 실제").as_bytes());
            let mut h = Highlighter::default();
            check_cached(&mut vt, &mut h, &[expected, Plain, Summary]);
            vt.scroll_to_row(149);
            assert_eq!(scan(&mut vt, &mut h), [Plain; 3]);
            let cp = &h.history.as_ref().unwrap().checkpoint;
            assert_eq!((cp.row, cp.advanced), (29, 29));
            vt.scroll_to_bottom();
            check_cached(&mut vt, &mut h, &[expected, Plain, Summary]);
            let cp = &h.history.as_ref().unwrap().checkpoint;
            assert_eq!(cp.advanced, cp.row - 29);
        }
    }

    #[test]
    fn pruned_history_invalidates_the_checkpoint_even_with_repeated_rows() {
        let mut vt = agent_vt(80, 3);
        vt.write(b"```sh\r\n");
        vt.write(&b"same\r\n".repeat(2000));
        vt.write("[주의]\r\n› 직접 입력\r\n[필독]".as_bytes());
        let mut h = Highlighter::default();
        check_cached(&mut vt, &mut h, &[Plain; 3]);
        vt.set_scrollback_lines(500);
        let expected = [Warning, UserPrompt, Decision];
        check_cached(&mut vt, &mut h, &expected);
        let cp = &h.history.as_ref().unwrap().checkpoint;
        assert!(cp.row > 0 && cp.row == cp.advanced);
        vt.write(b"\r\n```sh\r\n");
        vt.write(&b"same\r\n".repeat(230));
        vt.write("[주의]\r\n› 직접 입력\r\n[필독]".as_bytes());
        check_cached(&mut vt, &mut h, &[Plain; 3]);
        vt.write(&b"\r\nsame".repeat(1200));
        vt.write("\r\n[주의]\r\n› 직접 입력\r\n[필독]".as_bytes());
        check_cached(&mut vt, &mut h, &expected);
        let cp = &h.history.as_ref().unwrap().checkpoint;
        assert!(cp.row > 0 && cp.row == cp.advanced);
    }

    #[test]
    fn first_paint_during_hold_keeps_the_pre_reset_checkpoint() {
        let mut vt = agent_vt(48, 3);
        vt.write(b"```rust\r\n");
        vt.write(&b"same\r\n".repeat(200));
        vt.write("[주의]\r\n› 직접 입력\r\n[필독]\x1b[?2026h".as_bytes());
        vt.write(b"\x1b[3J");
        let mut h = Highlighter::default();
        check_cached(&mut vt, &mut h, &[Plain; 3]);
        let (held, context) = vt.captured_frame();
        vt.write(b"\x1b[?2026l");
        assert!(vt.shows_change());
        check_cached(&mut vt, &mut h, &[Warning, UserPrompt, Decision]);
        h.scan(&held, context.as_ref().unwrap());
        assert!(h.kinds.iter().all(|r| r.kind == Plain));
    }

    #[test]
    fn ten_thousand_history_rows_advance_one_row_per_scroll() {
        check_incremental_scroll(10_000);
    }

    #[test]
    fn ninety_five_thousand_history_rows_advance_one_row_per_scroll() {
        check_incremental_scroll(95_000);
    }

    fn check_incremental_scroll(top: u32) {
        use std::time::Instant;
        let mut vt = agent_vt(96, 24);
        vt.set_scrollback_lines(100_000);
        vt.write(&b"hello from the terminal\r\n".repeat(top as usize + 23));
        let mut h = Highlighter::default();
        let start = Instant::now();
        let _ = scan(&mut vt, &mut h);
        let cold = start.elapsed();
        let history = h.history.as_ref().unwrap();
        assert_eq!(
            (history.top, history.checkpoint.advanced),
            (top, top - vt::TRANSCRIPT_LOOKBACK)
        );
        let mut ticks = Vec::new();
        for step in 1..=100 {
            vt.write(b"hello from the terminal\r\n");
            let start = Instant::now();
            let _ = scan(&mut vt, &mut h);
            ticks.push(start.elapsed());
            let history = h.history.as_ref().unwrap();
            assert_eq!(history.top, top + step);
            assert_eq!(history.checkpoint.advanced, 1);
        }
        ticks.sort_unstable();
        eprintln!("R6SPEED 96x24 + {top}, 100 frames, capture+styles: cold {cold:?}, p50 {:?}, p95 {:?}, max {:?}", ticks[49], ticks[94], ticks[99]);
    }

    #[test]
    fn inline_backticks_in_prompts_and_injections_do_not_open_fences() {
        for (head, kind) in [
            ("› <hc from=x>```foo```</hc>", AutoInjected),
            ("› ```foo``` 설명", UserPrompt),
            ("› <hc from=x>```foo `bar` baz```</hc>", AutoInjected),
            ("› ```foo` 설명", UserPrompt),
        ] {
            let mut vt = agent_vt(66, 5);
            vt.write(
                format!(
                    "{head}\r\n• [결정 필요] 배포?\r\n  1. 승인\r\n› 직접 입력\r\n• [완료] 실제"
                )
                .as_bytes(),
            );
            check_cached(
                &mut vt,
                &mut Highlighter::default(),
                &[kind, Decision, Choice, UserPrompt, Summary],
            );
        }
        assert_eq!(
            classify(&["~~~foo`bar", "[주의] 예시", "~~~", "[주의] 실제"]),
            [Plain, Plain, Plain, Warning]
        );
    }

    #[test]
    fn independent_unnamed_pairs_preserve_the_warning_between_them() {
        let example = "```\r\n• [결정 필요] 예시\r\n  1. 선택\r\n› 예시\r\n```\r\n• [주의] 실제";
        let second = "```\r\n[완료] 예시\r\n```\r\n[필독] 실제";
        let expected = [
            Plain, Plain, Plain, Plain, Plain, Warning, Plain, Plain, Plain, Decision,
        ];
        for lines in [0, 140] {
            let mut vt = agent_vt(66, 10);
            vt.write(&b"hello\r\n".repeat(lines));
            vt.write(format!("{example}\r\n{second}").as_bytes());
            check_cached(&mut vt, &mut Highlighter::default(), &expected);
        }
        let mut vt = agent_vt(64, 8);
        vt.write(&b"hello\r\n".repeat(140));
        vt.write(format!("{example}\r\n\r\n\r\n").as_bytes());
        let mut h = Highlighter::default();
        vt.scroll_to_row(140);
        check_cached(&mut vt, &mut h, &expected[..8]);
        vt.write(second.as_bytes());
        vt.scroll_to_row(140);
        check_cached(&mut vt, &mut h, &expected[..8]);
        vt.scroll_to_bottom();
        check_cached(
            &mut vt,
            &mut h,
            &[Plain, Warning, Plain, Plain, Plain, Plain, Plain, Decision],
        );
    }

    #[test]
    fn assistant_variation_selectors_and_prose_are_not_tool_calls() {
        for bullet in ["•", "●", "⏺"] {
            let head = format!("{bullet}\u{fe0f} [결정 필요] 직접 선택");
            assert_eq!(classify(&[&head, "  1. 적용"]), [Decision, Choice]);
            let call = format!("{bullet}\u{fe0f} Bash(ls)");
            assert_eq!(classify(&[&call, "  [주의] 예시"]), [Plain, Plain]);
        }
        for head in [
            "⏺ Bash 스크립트에 변경이 필요합니다.",
            "● API(v2) 변경을 확인했습니다.",
            "⏺ Bash scripts need an update.",
            "⏺ Bash(ls) is an example (only)",
            "● Read the instructions first.",
        ] {
            assert_eq!(
                classify(&[
                    head,
                    "",
                    "  [결정 필요] 적용?",
                    "  1. 승인",
                    "  [주의] 위험"
                ]),
                [Plain, Plain, Decision, Choice, Warning],
                "{head}"
            );
        }
        for head in [
            "⏺ Bash(echo $(pwd))",
            "● Read",
            "• Ran tests",
            "• Explored files",
            "• Thought for 1s",
            "• Edited src/vt.rs",
        ] {
            assert_eq!(classify(&[head, "  [주의] 예시"]), [Plain, Plain]);
        }
    }

    #[test]
    fn repeated_quote_bars_keep_injected_fences_and_end_fragments_together() {
        for bar in ["│", ">", "│ >"] {
            let mut vt = agent_vt(50, 7);
            vt.write(format!("› <hc from=x>\r\n  {bar} ```xml\r\n  {bar} ```sh\r\n  {bar} </hc>\r\n  {bar} [주의] 예시\r\n  {bar} ```</hc>\r\n• [결정 필요] 실제").as_bytes());
            check_cached(
                &mut vt,
                &mut Highlighter::default(),
                &[AutoInjected, Plain, Plain, Plain, Plain, Plain, Decision],
            );
            for split in 1.."</hc>".len() {
                let (a, b) = "</hc>".split_at(split);
                let mut vt = agent_vt(50, 6);
                vt.write(format!("› <hc from=x>\r\n  {bar} </hc> 는 예시\r\n  {bar} 끝{a}\r\n  {bar} {b}\r\n[주의] 실제\r\n[결정 필요] 실제").as_bytes());
                check_cached(
                    &mut vt,
                    &mut Highlighter::default(),
                    &[
                        AutoInjected,
                        AutoInjected,
                        AutoInjected,
                        AutoInjected,
                        Warning,
                        Decision,
                    ],
                );
            }
        }
    }

    #[test]
    fn injected_code_owns_its_close_past_the_paint_limit() {
        let wrapped = "wrapped line ".repeat(6);
        for (count, body) in [
            (118, "line"),
            (119, "line"),
            (250, "line"),
            (60, wrapped.as_str()),
        ] {
            let mut vt = agent_vt(66, 30);
            vt.write("› <hc from=x>```sh\r\n".as_bytes());
            vt.write(format!("{body}\r\n").repeat(count).as_bytes());
            vt.write("```\r\n</hc>\r\n• [결정 필요] 실제\r\n› 직접 입력\r\n[완료]".as_bytes());
            let mut h = Highlighter::default();
            assert_eq!(scan(&mut vt, &mut h)[27..], [Decision, UserPrompt, Summary]);
            vt.scroll_to_top();
            assert_eq!(scan(&mut vt, &mut h)[0], AutoInjected);
            vt.scroll_to_bottom();
            assert_eq!(scan(&mut vt, &mut h)[27..], [Decision, UserPrompt, Summary]);
        }
    }

    #[test]
    fn injection_recovery_cannot_borrow_a_new_named_blocks_close() {
        let mut vt = agent_vt(50, 4);
        vt.write("› <hc from=x>```xml\r\n</hc>\r\n• [결정 필요] 실제\r\n  1. 선택\r\n```sh\r\ncode\r\nxxx\r\n[완료] 실제".as_bytes());
        let mut h = Highlighter::default();
        vt.scroll_to_top();
        let expected = [AutoInjected, AutoInjected, Decision, Choice];
        check_cached(&mut vt, &mut h, &expected);
        vt.write(b"\x1b[3;1H```");
        check_cached(&mut vt, &mut h, &expected);
        vt.scroll_to_bottom();
        check_cached(&mut vt, &mut h, &[Plain, Plain, Plain, Summary]);
    }

    #[test]
    fn ordinary_assistant_bullets_do_not_hide_indented_decisions() {
        for head in [
            "⏺ 두 가지를 정해야 합니다.",
            "● 질문이 있습니다.",
            "• 일반 설명",
            "⏺ Readiness check",
            "● 일반 (예시)",
        ] {
            let mut vt = agent_vt(48, 6);
            vt.write(format!("{head}\r\n\r\n  [결정 필요] 실행 여부\r\n  1. 승인\r\n  [주의] 주의사항\r\n› 다음").as_bytes());
            check_cached(
                &mut vt,
                &mut Highlighter::default(),
                &[Plain, Plain, Decision, Choice, Warning, UserPrompt],
            );
        }
    }

    #[test]
    fn tool_headers_require_an_action_call_or_immediate_output_marker() {
        for head in [
            "⏺ Bash(ls)",
            "● Read",
            "• Ran tests",
            "⏺ mcp__foo(arg)",
            "● Grep",
            "⏺ Updated files",
            "⏺ NotebookEdit",
        ] {
            assert_eq!(classify(&[head, "  [결정 필요] 예시"]), [Plain; 2]);
            assert_eq!(
                classify(&[head, "", "  [결정 필요] 실행?", "  1. 승인"]),
                [Plain, Plain, Decision, Choice]
            );
            let mut vt = agent_vt(48, 6);
            vt.write(
                format!("{head}\r\n  ⎿  output\r\n\r\n  [결정 필요] 예시\r\n  1. 승인\r\n› 다음")
                    .as_bytes(),
            );
            check_cached(
                &mut vt,
                &mut Highlighter::default(),
                &[Plain, Plain, Plain, Plain, Plain, UserPrompt],
            );
        }
        for head in ["⏺ Custom", "● 알 수 없는 도구", "• Other"] {
            assert_eq!(
                classify(&[head, "  ⎿  output", "", "  [결정 필요] 예시", "[완료] 실제"]),
                [Plain, Plain, Plain, Plain, Summary]
            );
            for marker in ["  ⎿  output", "  └ file", "└ output"] {
                assert_eq!(
                    classify(&[head, "", marker, "  [결정 필요] 실제"]),
                    [Plain, Plain, Plain, Decision]
                );
            }
            for marker in ["  └ file", "└ output"] {
                assert_eq!(
                    classify(&[head, marker, "", "  [결정 필요] 실제"]),
                    [Plain, Plain, Plain, Decision]
                );
            }
        }
    }

    #[test]
    fn a_quoted_injection_ends_only_at_a_trailing_unquoted_tag() {
        for bar in [">", "│"] {
            assert_eq!(
                classify(&[
                    "› <hc from=x>",
                    &format!("  {bar} </h"),
                    "  c> 는 예시",
                    "  [주의] 예시</hc>",
                    "[완료] 실제"
                ]),
                [
                    AutoInjected,
                    AutoInjected,
                    AutoInjected,
                    AutoInjected,
                    Summary
                ]
            );
            for split in 1..="</hc>".len() {
                let (first, last) = "</hc>".split_at(split);
                let rest = if last.is_empty() {
                    String::new()
                } else {
                    format!("\r\n  {last}")
                };
                let text = format!("› <hc from=x>지시\r\n  {bar} </hc> 는 예시\r\n  {bar} `</hc>`\r\n  {bar} 끝{first}{rest}\r\n[결정 필요] 실제\r\n  1. 승인\r\n[완료] 실제\r\n일반 출력");
                let mut expected = vec![AutoInjected; 4 + usize::from(!last.is_empty())];
                expected.extend([Decision, Choice, Summary, Plain]);
                let mut vt = agent_vt(48, expected.len() as u16);
                vt.write(text.as_bytes());
                check_cached(&mut vt, &mut Highlighter::default(), &expected);
            }
        }
    }

    #[test]
    fn named_fences_inside_injected_code_cannot_close_it_or_block_recovery() {
        for nested in ["  ```sh", "  ~~~sh", "  ```</hc> 예시"] {
            assert_eq!(
                classify(&[
                    "› <hc from=x>```txt",
                    nested,
                    "  [주의] 예시",
                    "  ```</hc>",
                    "• [결정 필요] 실제",
                    "› 지시"
                ]),
                [AutoInjected, Plain, Plain, Plain, Decision, UserPrompt]
            );
        }
        assert_eq!(
            classify(&[
                "› <hc from=x>```txt",
                "</hc>",
                "• [완료] 실제",
                "```sh",
                "[주의] 예시"
            ]),
            [AutoInjected, AutoInjected, Summary, Plain, Plain]
        );
    }

    #[test]
    fn short_history_injection_recovery_observes_the_closing_fence_below() {
        let mut vt = agent_vt(50, 4);
        vt.write(
            "› <hc from=x>```xml\r\n</hc>\r\n> example\r\n[주의] 예시\r\nxxx\r\n• [완료] 실제"
                .as_bytes(),
        );
        let mut h = Highlighter::default();
        vt.scroll_to_top();
        check_cached(
            &mut vt,
            &mut h,
            &[AutoInjected, AutoInjected, UserPrompt, Warning],
        );
        assert!(!vt.shows_change());
        vt.write(b"\x1b[3;1H```</hc>");
        assert_eq!(vt.viewport_top_screen_row(), Some(0));
        assert!(vt.shows_change());
        check_cached(&mut vt, &mut h, &[AutoInjected, Plain, Plain, Plain]);
        assert!(!vt.shows_change());
        vt.scroll_to_row(1);
        check_cached(&mut vt, &mut h, &[Plain; 4]);
        vt.scroll_to_bottom();
        check_cached(&mut vt, &mut h, &[Plain, Plain, Plain, Summary]);
        vt.scroll_to_top();
        check_cached(&mut vt, &mut h, &[AutoInjected, Plain, Plain, Plain]);
        vt.write(b"\x1b[?2026h\x1b[3;1H\x1b[2Kxxx");
        check_cached(&mut vt, &mut h, &[AutoInjected, Plain, Plain, Plain]);
        vt.write(b"\x1b[?2026l");
        assert!(vt.shows_change());
        check_cached(
            &mut vt,
            &mut h,
            &[AutoInjected, AutoInjected, UserPrompt, Warning],
        );
    }

    #[test]
    fn ordinary_transcripts_do_not_prefetch_hidden_rows() {
        for prefix in [0, 140] {
            for text in [
                "intro\r\nfirst\r\nsecond\r\n⏺ Custom",
                "⏺ 질문이 있습니다.\r\n\r\n  [결정 필요]\r\n  1. 승인",
                "› <hc from=x>\r\nmessage\r\n</hc>\r\n[완료]",
            ] {
                let mut vt = agent_vt(50, 4);
                vt.write(&b"ordinary\r\n".repeat(prefix));
                vt.write(format!("{text}\r\nxxx\r\nlast").as_bytes());
                vt.scroll_to_row(prefix);
                let (frame, transcript) = vt.captured_frame();
                let transcript = transcript.unwrap();
                assert_eq!(transcript.below.len(), 0);
                Highlighter::default().scan(&frame, &transcript);
                vt.write(b"\x1b[3;1H```</hc>");
                assert!(!vt.shows_change());
            }
        }
    }

    #[test]
    fn faint_semantic_ink_keeps_contrast_without_recoloring_protected_cells() {
        let mut vt = agent_vt(48, 3);
        vt.write("\x1b[2m[주의] STATUS\r\n[완료] STATUS\r\n[결정 필요] STATUS".as_bytes());
        let (frame, context) = vt.captured_frame();
        let styles = Highlighter::default().styles(
            &frame,
            context.as_ref(),
            true,
            &settings::Settings::default(),
        );
        for (row, style) in frame.rows.iter().zip(styles) {
            let style = style.unwrap();
            let cell = row.iter().find(|c| c.text == "S").unwrap();
            assert!(cell.faint);
            for bg in [None, Some(Rgb(20, 40, 65)), Some(Rgb(253, 253, 250))] {
                let c = Cell { bg, ..cell.clone() };
                let ink = style.paint_color(&c, 0, &[]);
                let bg = bg.unwrap_or(style.tinted_bg);
                assert!(vt::contrast(mix(bg, ink.rgb, ink.alpha), bg) >= 4.5);
            }
            for c in [
                Cell {
                    fg_is_default: false,
                    fg: Rgb(220, 35, 76),
                    ..cell.clone()
                },
                Cell {
                    selection_bg: Some(Rgb(44, 78, 120)),
                    ..cell.clone()
                },
                Cell {
                    inverse: true,
                    ..cell.clone()
                },
            ] {
                assert_eq!(style.paint_color(&c, 0, &[]), Ink::original(&c));
            }
        }
    }

    #[test]
    fn clipped_dialogue_followed_by_an_unnamed_pair_retains_the_actual_turn() {
        for gap in ["", "\r\n"] {
            let mut vt = agent_vt(48, 8);
            vt.write(b"```sh\r\n");
            vt.write(&b"echo\r\n".repeat(125));
            vt.write(format!("```\r\n• [결정 필요] 실제\r\n  1. 선택{gap}\r\n› 직접 입력\r\n```\r\n[주의] 예시\r\n```\r\n• [완료] 실제").as_bytes());
            let mut h = Highlighter::default();
            let expected = if gap.is_empty() {
                [
                    Plain, Decision, Choice, UserPrompt, Plain, Plain, Plain, Summary,
                ]
            } else {
                [
                    Decision, Choice, Plain, UserPrompt, Plain, Plain, Plain, Summary,
                ]
            };
            check_cached(&mut vt, &mut h, &expected);
            vt.scroll_to_row(124);
            assert_eq!(scan(&mut vt, &mut h)[3..5], [Decision, Choice]);
            vt.scroll_to_bottom();
            check_cached(&mut vt, &mut h, &expected);
        }
    }

    #[test]
    fn clipped_fences_ignore_unrelated_or_shorter_language_markers() {
        for (outer, inner) in [("```", "~~~sh"), ("~~~", "```rust"), ("````", "```sh")] {
            let mut vt = agent_vt(48, 7);
            vt.write(&b"ok\r\n".repeat(140));
            vt.write(format!("{outer}\r\n{inner}\r\n[주의] 예시\r\n{outer}\r\n• [결정 필요] 실제\r\n› 직접 입력\r\n• [완료] 실제").as_bytes());
            check_cached(
                &mut vt,
                &mut Highlighter::default(),
                &[Plain, Plain, Plain, Plain, Decision, UserPrompt, Summary],
            );
        }
    }

    #[test]
    fn injected_first_line_fences_and_every_split_of_the_closing_tag() {
        let end = "</hc>";
        for open in ["검사\r\n  ```sh", "```sh", "  ~~~xml"] {
            let fence = if open.contains('~') { "~~~" } else { "```" };
            for split in 0..=end.len() {
                let (a, b) = end.split_at(split);
                let rest = if b.is_empty() {
                    String::new()
                } else {
                    format!("\r\n  {b}")
                };
                let input = format!("\x1b[34m› <hc from=x>{open}\r\n  echo 1\r\n  {fence}{a}{rest}\x1b[0m\r\n• [결정 필요] 실제\r\n› 직접 입력\r\n• [완료] 실제");
                let mut expected = vec![AutoInjected];
                if open.contains('\n') {
                    expected.push(Plain);
                }
                expected.extend([Plain, Plain]);
                if !b.is_empty() {
                    expected.push(AutoInjected);
                }
                expected.extend([Decision, UserPrompt, Summary]);
                let mut vt = agent_vt(60, expected.len() as u16);
                vt.write(input.as_bytes());
                check_cached(&mut vt, &mut Highlighter::default(), &expected);
            }
        }
    }

    #[test]
    fn injected_partial_ends_take_priority_over_quotes_and_color_changes() {
        for reset in ["", "\x1b[0m"] {
            let mut vt = agent_vt(48, 5);
            let blue = if reset.is_empty() { "" } else { "\x1b[34m" };
            vt.write(format!("{blue}› <hc from=x>작업</hc\r\n{reset}  >\r\n[결정 필요] 실제\r\n  1. A\r\n[완료]").as_bytes());
            check_cached(
                &mut vt,
                &mut Highlighter::default(),
                &[AutoInjected, AutoInjected, Decision, Choice, Summary],
            );
        }
        for split in 1.."</hc>".len() {
            let (a, b) = "</hc>".split_at(split);
            let mut vt = agent_vt(48, 5);
            vt.write(
                format!("› <hc from=x>```sh\r\n  ```{a}\r\n  {b}\r\n[결정 필요] 실제\r\n[완료]")
                    .as_bytes(),
            );
            check_cached(
                &mut vt,
                &mut Highlighter::default(),
                &[AutoInjected, Plain, AutoInjected, Decision, Summary],
            );
        }
    }

    #[test]
    fn injected_multiline_inline_and_fenced_examples_do_not_end_the_message() {
        for ticks in ["`", "``"] {
            let mut vt = agent_vt(50, 4);
            vt.write(format!("› <hc from=x>예시 {ticks}이런\r\n  </hc>{ticks} 태그\r\n  [필독] 예시</hc>\r\n[완료]").as_bytes());
            check_cached(
                &mut vt,
                &mut Highlighter::default(),
                &[AutoInjected, AutoInjected, AutoInjected, Summary],
            );
        }
        let mut vt = agent_vt(48, 6);
        vt.write(
            "› <hc from=x>\r\n```xml\r\n</hc>\r\n[주의] 예시\r\n```</hc>\r\n• [필독] 실제"
                .as_bytes(),
        );
        check_cached(
            &mut vt,
            &mut Highlighter::default(),
            &[AutoInjected, Plain, Plain, Plain, Plain, Decision],
        );
    }

    #[test]
    fn clipped_split_end_cannot_reopen_a_fence_after_the_injection_leaves_history() {
        let mut vt = agent_vt(48, 3);
        vt.write("› <hc from=x>```sh\r\n  echo test\r\n  ```</h\r\n  c>\r\n".as_bytes());
        vt.write(&b"text\r\n".repeat(118));
        vt.write("[결정 필요] 실제\r\n› 직접 입력\r\n[완료] 실제".as_bytes());
        assert_eq!(vt.viewport_top_screen_row(), Some(122));
        check_cached(
            &mut vt,
            &mut Highlighter::default(),
            &[Decision, UserPrompt, Summary],
        );
        assert_eq!(
            classify(&["› <hc from=x>예시 `미완성", "› 직접 입력", "[완료]"]),
            [AutoInjected, UserPrompt, Summary]
        );
    }

    #[test]
    fn injected_standalone_end_inside_xml_stays_code_across_the_viewport() {
        let mut vt = agent_vt(40, 4);
        vt.write(
            "› <hc from=x>\r\n```xml\r\n</hc>\r\n[주의] 예시\r\n```</hc>\r\n[완료] 실제".as_bytes(),
        );
        let mut h = Highlighter::default();
        vt.scroll_to_top();
        check_cached(&mut vt, &mut h, &[AutoInjected, Plain, Plain, Plain]);
        vt.scroll_to_bottom();
        check_cached(&mut vt, &mut h, &[Plain, Plain, Plain, Summary]);
    }

    #[test]
    fn a_single_clipped_pair_can_quote_an_entire_decision_exchange() {
        for suffix in ["", "\r\n```sh\r\ntrue\r\n```"] {
            let mut vt = agent_vt(44, 7);
            vt.write(&b"ok\r\n".repeat(140));
            vt.write(format!("```\r\n[결정 필요] 예시\r\n  1. 예시\r\n[주의] 예시\r\n> 테스트\r\n```\r\n[완료] 실제{suffix}").as_bytes());
            vt.scroll_to_row(140);
            check_cached(
                &mut vt,
                &mut Highlighter::default(),
                &[Plain, Plain, Plain, Plain, Plain, Plain, Summary],
            );
        }
    }

    #[test]
    fn clipped_close_cannot_borrow_a_later_named_blocks_delimiter() {
        let mut vt = agent_vt(44, 7);
        vt.write(b"```sh\r\n");
        vt.write(&b"echo\r\n".repeat(125));
        vt.write("```\r\n• [결정 필요] 실제\r\n  1. 첫번째\r\n```sh\r\n[주의] 예시\r\n```\r\n• [완료] 실제".as_bytes());
        let mut h = Highlighter::default();
        assert_eq!(vt.viewport_top_screen_row(), Some(126));
        check_cached(
            &mut vt,
            &mut h,
            &[Plain, Decision, Choice, Plain, Plain, Plain, Summary],
        );
        vt.scroll_to_row(125);
        check_cached(
            &mut vt,
            &mut h,
            &[Plain, Plain, Decision, Choice, Plain, Plain, Plain],
        );
        vt.scroll_to_bottom();
        check_cached(
            &mut vt,
            &mut h,
            &[Plain, Decision, Choice, Plain, Plain, Plain, Summary],
        );
    }

    #[test]
    fn clipped_fences_close_at_the_nearest_match_after_a_prompt_example() {
        let mut vt = agent_vt(50, 9);
        vt.write(&b"ok\r\n".repeat(140));
        vt.write("[주의] 실제\r\n```\r\n[결정 필요] 예시\r\n> 테스트\r\n```\r\n[완료] 실제\r\n```sh\r\nX\r\n```".as_bytes());
        let mut h = Highlighter::default();
        check_cached(
            &mut vt,
            &mut h,
            &[
                Warning, Plain, Plain, Plain, Plain, Summary, Plain, Plain, Plain,
            ],
        );
        vt.scroll_to_row(139);
        check_cached(
            &mut vt,
            &mut h,
            &[
                Plain, Warning, Plain, Plain, Plain, Plain, Summary, Plain, Plain,
            ],
        );
    }

    #[test]
    fn clipped_fence_lookahead_joins_wrapped_delimiters_across_the_bottom() {
        let mut vt = agent_vt(2, 9);
        vt.write(&b"x\r\n".repeat(140));
        vt.write("```\r\n[주의]\r\n```\r\n[완료]".as_bytes());
        let mut h = Highlighter::default();
        vt.scroll_to_row(140);
        check_cached(
            &mut vt,
            &mut h,
            &[
                Plain, Plain, Plain, Plain, Plain, Plain, Plain, Plain, Summary,
            ],
        );
        vt.scroll_to_row(138);
        check_cached(&mut vt, &mut h, &[Plain; 9]);
        vt.scroll_to_bottom();
        check_cached(
            &mut vt,
            &mut h,
            &[
                Plain, Plain, Plain, Plain, Plain, Summary, Summary, Summary, Summary,
            ],
        );
    }

    #[test]
    fn tool_output_survives_blanks_and_quote_bars_until_an_actual_response() {
        let mut vt = agent_vt(56, 6);
        vt.write("• Ran cat example.md\r\n  ⎿  output\r\n\r\n  <hc from=x>example\r\n  [결정 필요] 예시\r\n[주의] 실제".as_bytes());
        check_cached(
            &mut vt,
            &mut Highlighter::default(),
            &[Plain, Plain, Plain, Plain, Plain, Warning],
        );
        for gap in ["", "  ⎿  output\r\n\r\n  "] {
            let mut vt = agent_vt(56, 5);
            vt.write(format!("• Ran cat task.txt\r\n{gap}│ [필독] 예시\r\n│ ```sh\r\n• [완료] 실제\r\n› 직접 입력").as_bytes());
            check_cached(
                &mut vt,
                &mut Highlighter::default(),
                &[Plain, Plain, Plain, Summary, UserPrompt],
            );
        }
        // An indented quote resumes output even after several blank rows.
        check_scroll_both_ways(
            56,
            "• Ran cat task.txt\r\n\r\n\r\n  │ [필독] 예시\r\n│ ```sh\r\n• [완료] 실제\r\n› 직접 입력",
            &[Plain, Plain, Plain, Plain, Plain, Summary, UserPrompt],
        );
        assert_eq!(
            classify(&[
                "  [필독]",
                "  │ ```",
                "  • [완료] 예시",
                "  │ ```",
                "  1. 지금"
            ]),
            [Decision, Plain, Plain, Plain, Choice]
        );
        let mut vt = agent_vt(56, 3);
        vt.write("• Ran cargo test --locked\r\n\r\n│ [결정 필요] 실제 인용".as_bytes());
        check_cached(
            &mut vt,
            &mut Highlighter::default(),
            &[Plain, Plain, Decision],
        );
        assert_eq!(
            classify(&["• Explored", "", "[주의] 실제", "│ [결정 필요]"]),
            [Plain, Plain, Warning, Decision]
        );
    }

    #[test]
    fn below_viewport_wrap_changes_schedule_a_redraw() {
        let mut vt = agent_vt(5, 3);
        vt.write("first\r\ntwo\r\n[주의X\r\n".as_bytes());
        vt.scroll_to_top();
        let mut h = Highlighter::default();
        check_cached(&mut vt, &mut h, &[Plain; 3]);
        assert!(!vt.shows_change());
        vt.write(b"\x1b[2;1H]");
        assert_eq!(vt.viewport_top_screen_row(), Some(0));
        assert!(vt.shows_change());
        check_cached(&mut vt, &mut h, &[Plain, Plain, Warning]);
        assert!(!vt.shows_change());
        vt.write(b"\x1b[3;1Hx");
        assert!(!vt.shows_change(), "past the wrapped label");
    }

    #[test]
    fn only_referenced_fence_rows_below_the_viewport_schedule_a_redraw() {
        // An ordinary opener is known from the prefix. Only an ambiguous
        // injected example still needs to read the off-screen closing row.
        for (delimiter, depends) in [("```", false), ("text", false), ("<hc from=x>```xml", true)] {
            let mut vt = agent_vt(44, 4);
            vt.write(&b"ok\r\n".repeat(140));
            let third = if depends {
                "</hc>"
            } else {
                "[결정 필요] 예시"
            };
            vt.write(
                format!("[주의]\r\n{delimiter}\r\n{third}\r\n> 테스트\r\nxxx\r\nlast").as_bytes(),
            );
            vt.scroll_to_row(140);
            let mut h = Highlighter::default();
            let before = match delimiter {
                "```" => [Warning, Plain, Plain, Plain],
                "text" => [Warning, Plain, Decision, UserPrompt],
                _ => [Warning, AutoInjected, AutoInjected, UserPrompt],
            };
            check_cached(&mut vt, &mut h, &before);
            assert!(!vt.shows_change());
            vt.write(b"\x1b[3;1H```");
            assert_eq!(vt.viewport_top_screen_row(), Some(140));
            assert_eq!(vt.shows_change(), depends);
            let after = if depends {
                [Warning, AutoInjected, Plain, Plain]
            } else {
                before
            };
            check_cached(&mut vt, &mut h, &after);
            assert!(!vt.shows_change());
            vt.write(b"\x1b[4;1Htext");
            assert!(!vt.shows_change(), "past the closest matching delimiter");
            vt.write(b"\x1b[3;1Hxxx");
            assert_eq!(vt.shows_change(), depends);
            check_cached(&mut vt, &mut h, &before);
        }
    }

    #[test]
    fn injected_requires_a_leading_tag_with_a_sender_or_route() {
        for symbol in ["> ", "› ", "❯ ", ""] {
            for tag in [
                r#"<hc from="t1">작업</hc>"#,
                r#"<hc reach="hc send x">task</hc>"#,
            ] {
                assert_eq!(
                    classify(&[&format!("  {symbol}{tag}"), "after"]),
                    [AutoInjected, Plain]
                );
            }
        }
        assert_eq!(
            classify(&[
                r#"> 예: <hc from="t1"> 태그"#,
                "  다음 문장",
                "일반 작업",
                "› <hcl> from=x",
                "❯ [주의] 설명"
            ]),
            [UserPrompt, UserPrompt, Plain, UserPrompt, UserPrompt]
        );
        for text in [
            "일반 <hc from=x>",
            "│ <hc from=x>",
            "<hc>",
            "<hc id=x>from=x",
            "<hc otherfrom=x>",
            "<hcx from=x>",
            ">x",
            "›",
            "❯  ",
        ] {
            assert_eq!(classify(&[text]), [Plain], "{text}");
        }
    }

    #[test]
    fn injected_includes_indented_paragraphs_and_ends_at_close_prompt_or_log() {
        assert_eq!(
            classify(&[
                "› <hc from=x>",
                "  첫 문단",
                "",
                "   ",
                "[결정 필요] 본문",
                "마지막</hc> 끝",
                "  일반 출력"
            ]),
            [
                AutoInjected,
                AutoInjected,
                AutoInjected,
                AutoInjected,
                AutoInjected,
                AutoInjected,
                Plain
            ]
        );
        for stop in [
            "• Thought for 1s",
            "  • Ran ls",
            "• Explored",
            "● Read",
            "⏺ Bash(ls)",
        ] {
            assert_eq!(
                classify(&["<hc reach=x>", stop, "작업"]),
                [AutoInjected, Plain, Plain],
                "{stop}"
            );
        }
        assert_eq!(
            classify(&["<hc from=x>", "❯ 직접 입력", "작업"]),
            [AutoInjected, UserPrompt, Plain]
        );
        let mut scanner = Scanner::default();
        scanner.line(
            "<hc from=x>",
            None,
            1,
            std::iter::empty::<&vt::TranscriptLine>(),
        );
        for _ in 1..MAX_ROWS {
            assert_eq!(
                scanner.line(
                    "자동 입력",
                    None,
                    1,
                    std::iter::empty::<&vt::TranscriptLine>()
                ),
                AutoInjected
            );
        }
        assert_eq!(
            scanner.line("종료", None, 1, std::iter::empty::<&vt::TranscriptLine>()),
            Plain
        );
    }

    #[test]
    fn semantic_tags_survive_quotes_bullets_bold_and_headings() {
        for (kind, labels) in [
            (
                Decision,
                &[
                    "[결정 필요]",
                    "[승인 필요]",
                    "[확인 필요]",
                    "[선택 필요]",
                    "[사용자 확인]",
                    "[필독]",
                ][..],
            ),
            (
                Warning,
                &[
                    "[주의]",
                    "[차단]",
                    "[위험]",
                    "[보류]",
                    "[실패]",
                    "[미검증]",
                    "[타 벤더 미검토·승인 대기]",
                ][..],
            ),
            (
                Summary,
                &["[완료]", "[결론]", "[핵심 요약]", "[바로 실행 가능]"][..],
            ),
        ] {
            for label in labels {
                for prefix in [
                    "",
                    "  │ ",
                    "│ │  ",
                    "### ",
                    "**",
                    "1. ",
                    "  - **",
                    "• ",
                    "│ 1) **",
                ] {
                    let line = format!("{prefix}{label}** 선택지");
                    assert_eq!(classify(&[&line]), [kind], "{line}");
                }
                assert_eq!(classify(&[&format!("본문에서 {label} 언급")]), [Plain]);
            }
        }
    }

    #[test]
    fn legacy_labels_are_anchored_and_do_not_color_ordinary_prose() {
        for heading in [
            "사전 확인·승인 필요",
            "확인 필요: A",
            "결정 필요: B",
            "승인 필요: 실행",
            "선택 필요: 항목",
            "추천 진행 순서",
            "먼저 확정할 결정 3가지",
        ] {
            assert_eq!(
                classify(&[heading, "  - 선택지", "평범한 설명", "  본문"]),
                [Decision, Choice, Plain, Plain]
            );
            assert_eq!(classify(&[&format!("본문 {heading}")]), [Plain]);
        }
        for heading in [
            "보류 (M5-B 승인 대기)",
            "주의: 작업",
            "차단: A",
            "위험: B",
            "실패: C",
            "미검증: 테스트",
        ] {
            assert_eq!(
                classify(&[&format!("  - {heading}"), "  본문"]),
                [Warning, Plain]
            );
        }
        assert_eq!(
            classify(&["[결론] 마무리", "  - 정상 내역", "[주의]", "본문"]),
            [Summary, Plain, Warning, Plain]
        );
        let mut lines = vec!["사전 확인·승인 필요"];
        lines.extend(["  - 설명"; 60]);
        let kinds = classify(&lines);
        assert!(kinds[MAX_DECISION_ROWS..].iter().all(|&k| k == Plain));
    }

    #[test]
    fn decision_intro_is_short_and_bounded_and_options_stop_at_section_boundaries() {
        for tag in [
            "[결정 필요]",
            "[승인 필요]",
            "[확인 필요]",
            "[선택 필요]",
            "[사용자 확인]",
            "[필독]",
        ] {
            assert_eq!(
                classify(&[
                    tag,
                    "설명 한 줄",
                    "둘째 줄",
                    "1. 선택 A",
                    "   내용",
                    "",
                    "- 선택 B",
                    "정리"
                ]),
                [Decision, Choice, Choice, Choice, Choice, Plain, Choice, Plain]
            );
            assert_eq!(
                classify(&[tag, "설명", "둘째", "셋째", "1. 선택"]),
                [Decision, Choice, Choice, Plain, Plain]
            );
        }
        assert_eq!(
            classify(&[
                "│ [결정 필요]",
                "│ 설명",
                "│ 1. 하나",
                "│ 2. 둘",
                "",
                "",
                "  - 다음 내용"
            ]),
            [Decision, Choice, Choice, Choice, Plain, Plain, Plain]
        );
        for stop in [
            "# 다음 단락",
            "  ## 제목",
            "• Thought",
            "• Ran",
            "● Run",
            "⏺ Activity",
            "• Explored",
        ] {
            assert_eq!(
                classify(&["[결정 필요]", stop, "  - 작업"]),
                [Decision, Plain, Plain],
                "{stop}"
            );
        }
        assert_eq!(
            classify(&["[필독]", "› 입력", "  한 줄"]),
            [Decision, UserPrompt, UserPrompt]
        );
        assert_eq!(
            classify(&["[선택 필요]", &"긴".repeat(101), "1. 다음"]),
            [Decision, Plain, Plain]
        );
    }

    #[test]
    fn fences_exclude_tags_prompts_and_quotes_including_across_the_viewport() {
        for fence in ["```", "~~~"] {
            let start = format!("│ {fence}rust");
            let end = format!("│ {fence}");
            assert_eq!(
                classify(&[
                    &start,
                    "[주의]",
                    "> <hc from=x>",
                    "❯ 입력",
                    "│ [결정 필요]",
                    &end,
                    "[완료]"
                ]),
                [Plain, Plain, Plain, Plain, Plain, Plain, Summary]
            );
        }
        let mut vt = agent_vt(30, 3);
        vt.write("```sh\r\n[승인 필요]\r\n> <hc from=x>\r\n```\r\n[주의]".as_bytes());
        assert_eq!(
            scan(&mut vt, &mut Highlighter::default()),
            [Plain, Plain, Warning]
        );
    }

    #[test]
    fn real_wraps_join_both_halves_of_a_tag_and_wide_characters() {
        let mut vt = agent_vt(8, 6);
        vt.write("> <hc from=x>한글</hc>\r\n[결정 필요]\r\n끝".as_bytes());
        let mut highlighter = Highlighter::default();
        assert_eq!(
            scan(&mut vt, &mut highlighter),
            [
                AutoInjected,
                AutoInjected,
                AutoInjected,
                Decision,
                Decision,
                Choice
            ]
        );
        vt.select_all();
        let before = vt.selection_text().unwrap();
        let _ = scan(&mut vt, &mut highlighter);
        assert_eq!(vt.selection_text().unwrap(), before);
        assert!(before.contains("> <hc from=x>한글</hc>"));
        assert!(before.contains("[결정 필요]"));
    }

    #[test]
    fn scrollback_restores_injected_messages_and_decisions_and_resets_on_scroll() {
        let mut vt = agent_vt(38, 4);
        vt.write(
            "첫 줄\r\n› <hc from=x>\r\n단락\r\n\r\n  둘째\r\n</hc>\r\n│ [결정 필요]\r\n설명\r\n1. 첫째\r\n  - 둘째\r\n[완료]".as_bytes(),
        );
        let mut highlighter = Highlighter::default();
        assert_eq!(
            scan(&mut vt, &mut highlighter),
            [Choice, Choice, Choice, Summary]
        );
        vt.scroll_to_row(2);
        assert_eq!(scan(&mut vt, &mut highlighter), [AutoInjected; 4]);
        vt.scroll_to_top();
        assert_eq!(
            scan(&mut vt, &mut highlighter),
            [Plain, AutoInjected, AutoInjected, AutoInjected]
        );
        vt.scroll_to_bottom();
        assert_eq!(
            scan(&mut vt, &mut highlighter),
            [Choice, Choice, Choice, Summary]
        );
        let mut narrow = agent_vt(8, 3);
        narrow.write("› <hc from=x>한글</hc>\r\n마침".as_bytes());
        assert_eq!(
            scan(&mut narrow, &mut highlighter),
            [AutoInjected, AutoInjected, Plain]
        );
    }

    #[test]
    fn user_prompt_continues_across_soft_wrap_indent_and_matching_blue_text() {
        let mut vt = agent_vt(12, 5);
        vt.write("\x1b[34m❯ 가나다라 마바\r\n파란 입력\x1b[0m\r\n  다음 줄\r\n• Ran ls".as_bytes());
        assert_eq!(
            scan(&mut vt, &mut Highlighter::default()),
            [UserPrompt, UserPrompt, UserPrompt, UserPrompt, Plain]
        );
    }

    #[test]
    fn lookback_keeps_blue_user_continuations_and_ignores_invisible_tags() {
        let mut vt = agent_vt(36, 2);
        vt.write("\x1b[34m> 입력\r\n파란 둘째 줄\r\n파란 셋째 줄\x1b[0m\r\n일반 출력".as_bytes());
        let mut h = Highlighter::default();
        assert_eq!(scan(&mut vt, &mut h), [UserPrompt, Plain]);
        vt.write(b"\r\n\x1b[8m<hc from=hidden>\x1b[0m\r\ntext\r\nmore");
        assert_eq!(scan(&mut vt, &mut h), [Plain, Plain]);
    }

    #[test]
    fn synchronized_output_does_not_expose_in_progress_styles() {
        let mut vt = agent_vt(40, 3);
        let mut h = Highlighter::default();
        vt.write("[결정 필요]\r\n  1. 선택\r\n[완료]".as_bytes());
        let before = scan(&mut vt, &mut h);
        assert_eq!(before, [Decision, Choice, Summary]);
        vt.write(b"\x1b[?2026h\x1b[H\x1b[2K<hc from=worker>");
        assert_eq!(scan(&mut vt, &mut h), before);
        vt.write(b"\x1b[?2026l");
        assert_eq!(scan(&mut vt, &mut h), [AutoInjected; 3]);
    }

    #[test]
    fn injection_fences_and_adjacent_end_tags_never_leak_out() {
        assert_eq!(
            classify(&[
                "› <hc from=x>작업",
                "  ```sh",
                "  echo '</hc>'",
                "</hc>",
                "• [완료] 실제"
            ]),
            [AutoInjected, Plain, Plain, AutoInjected, Summary]
        );
        let mut vt = agent_vt(44, 5);
        vt.write(
            "› <hc from=x>작업\r\n  ```sh\r\n  ```</hc>\r\n• [결정 필요] 실제\r\n› 직접 입력"
                .as_bytes(),
        );
        let mut h = Highlighter::default();
        assert_eq!(
            scan(&mut vt, &mut h),
            [AutoInjected, Plain, Plain, Decision, UserPrompt]
        );
        for _ in 0..250 {
            vt.write(b"\r\nline");
            let _ = scan(&mut vt, &mut h);
        }
        vt.write("\r\n[필독]\r\n› 직접 입력".as_bytes());
        let final_rows = scan(&mut vt, &mut h);
        assert_eq!(&final_rows[3..], &[Decision, UserPrompt]);
        assert_eq!(final_rows, scan(&mut vt, &mut Highlighter::default()));
        assert_eq!(
            classify(&[
                "<hc from=x>",
                "  ```sh",
                "echo '</hc>'",
                "  [주의] 예시",
                "  ```",
                "  [완료] 끝</hc>",
                "[주의] 실제"
            ]),
            [
                AutoInjected,
                Plain,
                Plain,
                Plain,
                Plain,
                AutoInjected,
                Warning
            ]
        );
    }

    #[test]
    fn clipped_fence_looks_forward_without_reclassifying_previous_messages() {
        let mut vt = agent_vt(44, 6);
        vt.write(&b"ok\r\n".repeat(140));
        vt.write("• [주의] 실제\r\n> 직접 입력\r\n```\r\n[결정 필요] 코드 예시\r\n> <hc from=x>코드</hc>\r\nx\r\n```\r\n[완료] 실제".as_bytes());
        let mut h = Highlighter::default();
        for (top, expected) in [
            (140, [Warning, UserPrompt, Plain, Plain, Plain, Plain]),
            (142, [Plain, Plain, Plain, Plain, Plain, Summary]),
            (140, [Warning, UserPrompt, Plain, Plain, Plain, Plain]),
        ] {
            vt.scroll_to_row(top);
            assert_eq!(scan(&mut vt, &mut h), expected);
            assert_eq!(scan(&mut vt, &mut Highlighter::default()), expected);
        }
        let mut vt = agent_vt(44, 6);
        vt.write(&b"ok\r\n".repeat(140));
        vt.write(
            "• [주의] 실제\r\n> 직접 입력\r\n```\r\n[결정 필요] 코드 예시\r\nx\r\ny".as_bytes(),
        );
        let _ = scan(&mut vt, &mut h);
        let old_top = vt.viewport_top_screen_row();
        vt.write("\x1b[5;1H\x1b[2K```\r\n\x1b[2K[완료] 실제".as_bytes());
        assert_eq!(vt.viewport_top_screen_row(), old_top);
        let result = scan(&mut vt, &mut h);
        assert_eq!(result, [Warning, UserPrompt, Plain, Plain, Plain, Summary]);
        assert_eq!(result, scan(&mut vt, &mut Highlighter::default()));
    }

    #[test]
    fn clipped_code_can_contain_an_example_prompt_just_before_the_close() {
        let mut vt = agent_vt(44, 6);
        vt.write(&b"ok\r\n".repeat(140));
        vt.write(
            "[주의] 실제\r\n```\r\n[결정 필요] 예시\r\n> 테스트\r\n```\r\n[완료] 실제".as_bytes(),
        );
        assert_eq!(
            scan(&mut vt, &mut Highlighter::default()),
            [Warning, Plain, Plain, Plain, Plain, Summary]
        );
    }

    #[test]
    fn tool_output_examples_do_not_change_prompt_or_fence_state() {
        for tool in [
            "• Ran cat task.txt",
            "• Explored",
            "• Edited foo",
            "● run",
            "⏺ Bash(ls)",
        ] {
            for sample in [
                "  <hc from=x>예시",
                "  > 테스트 예시",
                "  │ ```sh",
                "  [주의] 예시",
                "  • [완료] 예시",
                "│ ```",
            ] {
                assert_eq!(
                    classify(&[
                        tool,
                        sample,
                        "  [결정 필요] 예시",
                        "• [완료] 실제 완료",
                        "› 직접 입력"
                    ]),
                    [Plain, Plain, Plain, Summary, UserPrompt],
                    "{tool} {sample}"
                );
            }
            assert_eq!(
                classify(&[tool, "  <hc from=x>예시", "> 새 지시", "[결정 필요] 실제"]),
                [Plain, Plain, UserPrompt, Decision]
            );
        }
    }

    #[test]
    fn injection_end_ignores_quotes_and_inline_examples_and_accumulates_fragments() {
        let mut vt = agent_vt(48, 5);
        vt.write("\x1b[34m› <hc from=x>내용 `</hc>`\r\n  > </hc> 는 예시\r\n  [결정 필요] 예시</hc>\x1b[0m\r\n[결정 필요] 실제\r\n  1. A".as_bytes());
        assert_eq!(
            scan(&mut vt, &mut Highlighter::default()),
            [AutoInjected, AutoInjected, AutoInjected, Decision, Choice]
        );
        assert_eq!(
            classify(&["› <hc from=x>작업</", "  h", "  c>", "[완료] 실제"]),
            [AutoInjected, AutoInjected, AutoInjected, Summary]
        );
        assert_eq!(
            classify(&[
                "› <hc from=x>작업<",
                "  /",
                "  h",
                "  c",
                "  >",
                "• [결정 필요] 실제"
            ]),
            [
                AutoInjected,
                AutoInjected,
                AutoInjected,
                AutoInjected,
                AutoInjected,
                Decision
            ]
        );
        assert_eq!(
            classify(&[
                "› <hc from=x>작업",
                "  [결정 필요] 예시",
                "• [결정 필요] 실제",
                "  1. A"
            ]),
            [AutoInjected, AutoInjected, Decision, Choice]
        );
    }

    #[test]
    fn actual_palette_and_tag_color_control_injection_recoloring() {
        let s = settings::Settings::default();
        let mut h = Highlighter::default();
        let mut vt = agent_vt(46, 2);
        vt.write(b"\x1b[34m> <hc from=x>hi \x1b[94merr\x1b[0m</hc>");
        let _ = scan(&mut vt, &mut h);
        vt.write(b"\x1b]4;12;rgb:ff/20/20\x07");
        let (frame, context) = vt.captured_frame();
        let style = h.styles(&frame, context.as_ref(), true, &s)[0].unwrap();
        let err = frame.rows[0]
            .iter()
            .find(|c| c.source_fg.is_some_and(|f| f.index == Some(12)))
            .unwrap();
        assert_eq!(err.source_fg.unwrap().rgb, Rgb(255, 32, 32));
        assert_eq!(style.color(err), err.fg);
        let mut vt = agent_vt(46, 2);
        vt.write(b"> \x1b[38;2;85;165;240m<hc from=x>auto\r\nmore</hc>\x1b[0m\r\nend");
        vt.scroll_to_top();
        let (frame, context) = vt.captured_frame();
        let styles = h.styles(&frame, context.as_ref(), true, &s);
        assert!(frame.rows[0][0].source_fg.is_none());
        let tag = &frame.rows[0][2];
        let lavender = styles[0].unwrap().color(tag);
        assert_ne!(lavender, tag.fg);
        assert_eq!(styles[1].unwrap().color(&frame.rows[1][0]), lavender);
        vt.scroll_to_bottom();
        let (frame, context) = vt.captured_frame();
        let style = h.styles(&frame, context.as_ref(), true, &s)[0].unwrap();
        assert_eq!(style.color(&frame.rows[0][0]), lavender);
    }

    #[test]
    fn search_foregrounds_preserve_ansi_selection_inverse_and_unmodified_rows() {
        let mut vt = agent_vt(40, 2);
        vt.write("[주의] \x1b[31mERROR\x1b[0;7mR\x1b[0m default".as_bytes());
        let spans = [vt::SearchSpan {
            row: 0,
            start: 0,
            end: 24,
            selected: true,
        }];
        let mut h = Highlighter::default();
        for selected in [false, true] {
            if selected {
                vt.select_at(
                    Some(vt::CellPosition { row: 0, col: 7 }),
                    Some(vt::CellPosition { row: 0, col: 15 }),
                    "cell",
                )
                .unwrap();
            }
            let (frame, context) = vt.captured_frame();
            let style = h.styles(
                &frame,
                context.as_ref(),
                true,
                &settings::Settings::default(),
            )[0]
            .unwrap();
            let row = &frame.rows[0];
            assert_eq!(row[7].selection_bg.is_some(), selected);
            assert!(row[12].inverse);
            for col in [7, 12, 14] {
                let cell = &row[col];
                if selected || col != 14 {
                    assert_eq!(style.paint_color(cell, col, &spans), Ink::original(cell));
                }
                for kind in [UserPrompt, Choice] {
                    let style = Style::new(kind, frame.bg, &settings::theme(), 1.);
                    assert_eq!(style.paint_color(cell, col, &spans), Ink::original(cell));
                }
            }
        }
    }

    #[test]
    fn narrow_wraps_follow_a_bounded_logical_prefix_past_two_rows() {
        for (cols, text, expected) in [
            (8, "[타 벤더 미검토·승인 대기] 정리", Warning),
            (3, "› <hc from=x>내용</hc>", AutoInjected),
            (3, "[결정 필요] 내용", Decision),
        ] {
            let mut vt = agent_vt(cols, 3);
            vt.write(format!("a\r\nb\r\n{text}\r\nz").as_bytes());
            let mut h = Highlighter::default();
            vt.scroll_to_top();
            let context = vt.captured_frame().1.unwrap();
            assert!(context.below.len() > 2 && context.below.len() <= vt::TRANSCRIPT_PREFIX_ROWS);
            assert_eq!(scan(&mut vt, &mut h), [Plain, Plain, expected], "{text}");
            vt.scroll_to_row(1);
            assert_eq!(scan(&mut vt, &mut h), [Plain, expected, expected], "{text}");
        }
    }

    #[test]
    fn deccolm_history_uses_the_actual_grid_width_in_both_directions() {
        for (mode, cols, count) in [("h", 132, 95), ("l", 80, 60)] {
            let mut vt = agent_vt(96, 3);
            vt.write(
                format!(
                    "\x1b[?40h\x1b[?3{mode}> <hc from=x>{}</hc>\r\n[주의]\r\n[결정 필요]\r\n  1. A",
                    "M".repeat(count)
                )
                .as_bytes(),
            );
            vt.scroll_to_top();
            let mut h = Highlighter::default();
            assert_eq!(vt.cols, 96);
            assert_eq!(vt.frame().rows[0].len(), cols);
            assert_eq!(vt.viewport_row(0).unwrap().len(), cols);
            assert_eq!(scan(&mut vt, &mut h), [AutoInjected, Warning, Decision]);
            vt.scroll_to_bottom();
            assert_eq!(scan(&mut vt, &mut h), [Warning, Decision, Choice]);
            let above = vt.captured_frame().1.unwrap().above;
            assert_eq!(above.lines.last().unwrap().text.chars().count(), cols);
            assert!(above
                .lines
                .last()
                .unwrap()
                .text
                .trim_end()
                .ends_with("</hc>"));
        }
    }

    #[test]
    fn prompt_fence_pairs_with_its_indented_close() {
        let mut vt = agent_vt(48, 7);
        vt.write("› ```sh\r\n  ls\r\n  ```\r\n• [결정 필요] 승인?\r\n› 지시\r\n> <hc from=x>내용</hc>\r\n[주의]".as_bytes());
        assert_eq!(
            scan(&mut vt, &mut Highlighter::default()),
            [
                UserPrompt,
                Plain,
                Plain,
                Decision,
                UserPrompt,
                AutoInjected,
                Warning
            ]
        );
        assert_eq!(
            classify(&["› ~~~sh", "[결정 필요]", "~~~", "[완료]"]),
            [UserPrompt, Plain, Plain, Summary]
        );
    }

    #[test]
    fn history_cut_inside_fence_does_not_consume_the_next_response() {
        let mut vt = agent_vt(36, 3);
        let mut h = Highlighter::default();
        vt.write(b"```rust\r\n");
        vt.write(&b"code\r\n".repeat(118));
        vt.write("```\r\n[결정 필요]\r\n  1. 선택\r\n[주의]\r\n> 끝".as_bytes());
        vt.scroll_to_row(120);
        assert_eq!(scan(&mut vt, &mut h), [Decision, Choice, Warning]);
        vt.scroll_to_row(121);
        assert_eq!(scan(&mut vt, &mut h), [Choice, Warning, UserPrompt]);
        assert_eq!(
            scan(&mut vt, &mut Highlighter::default()),
            [Choice, Warning, UserPrompt]
        );
        vt.write("\r\n```\r\n[필독]\r\n```\r\n[완료]".as_bytes());
        vt.scroll_to_bottom();
        assert_eq!(scan(&mut vt, &mut h), [Plain, Plain, Summary]);
    }

    #[test]
    fn cold_scroll_can_start_on_the_closing_delimiter() {
        let mut vt = agent_vt(40, 4);
        vt.write(b"```sh\r\n");
        vt.write(&b"echo example\r\n".repeat(125));
        vt.write("```\r\n[주의]\r\n› 직접 입력\r\n[완료]".as_bytes());
        assert_eq!(
            scan(&mut vt, &mut Highlighter::default()),
            [Plain, Warning, UserPrompt, Summary]
        );
    }

    #[test]
    fn injection_keeps_indented_quotes_and_stops_at_a_split_or_missing_close() {
        let mut vt = agent_vt(40, 6);
        vt.write(format!("\x1b[34m› <hc from=x>\r\n  {}</h\r\n  c>\x1b[0m\r\n• [결정 필요] 승인?\r\n  1. A\r\n  2. B", "x".repeat(35)).as_bytes());
        let mut h = Highlighter::default();
        assert!(!vt.captured_frame().1.unwrap().wraps[1]);
        assert_eq!(
            scan(&mut vt, &mut h),
            [
                AutoInjected,
                AutoInjected,
                AutoInjected,
                Decision,
                Choice,
                Choice
            ]
        );
        let mut vt = agent_vt(40, 4);
        vt.write(
            "\x1b[34m› <hc from=x>\r\n  > example\r\n  [주의] 정리</hc>\x1b[0m\r\n[완료]"
                .as_bytes(),
        );
        assert_eq!(
            scan(&mut vt, &mut h),
            [AutoInjected, AutoInjected, AutoInjected, Summary]
        );
        vt.write(
            "\r\n\x1b[34m› <hc from=x>\r\n  [주의] 본문\x1b[0m\r\n• [결정 필요] 승인?\r\n  1. A"
                .as_bytes(),
        );
        assert_eq!(
            scan(&mut vt, &mut h),
            [AutoInjected, AutoInjected, Decision, Choice]
        );
        assert_eq!(
            classify(&["<hc from=x>", "  body</h", "  c>", "[결정 필요]"]),
            [AutoInjected, AutoInjected, AutoInjected, Decision]
        );
    }

    #[test]
    fn synchronized_capture_uses_the_completed_rows_and_releases_even_when_empty() {
        let mut vt = agent_vt(36, 3);
        let mut h = Highlighter::default();
        vt.write("› user\r\n  more\r\n[완료]".as_bytes());
        assert_eq!(scan(&mut vt, &mut h), [UserPrompt, UserPrompt, Summary]);
        vt.write("\x1b[H\x1b[2K[주의]\x1b[?2026h".as_bytes());
        assert_eq!(scan(&mut vt, &mut h), [Warning, Plain, Summary]);
        vt.write(b"\x1b[?2026l");
        assert!(vt.shows_change());
        assert_eq!(scan(&mut vt, &mut h), [Warning, Plain, Summary]);
        assert!(!vt.shows_change());
    }

    #[test]
    fn first_paint_during_hold_uses_only_the_captured_history_and_wraps() {
        let mut vt = agent_vt(20, 3);
        vt.write("ordinary\r\n[주의]\r\n[완료]\x1b[?2026h".as_bytes());
        vt.write(b"\r\n<hc from=x>\r\nlong content wrapped across rows\r\nlast");
        let mut h = Highlighter::default();
        let (frame, transcript) = vt.captured_frame();
        assert_eq!(transcript.as_ref().unwrap().above.top, 0);
        assert_eq!(transcript.as_ref().unwrap().wraps, [false; 3]);
        assert_eq!(scan(&mut vt, &mut h), [Plain, Warning, Summary]);
        vt.write(b"\x1b[?2026l");
        assert!(vt.shows_change());
        assert_eq!(scan(&mut vt, &mut h), [AutoInjected; 3]);
        let before = h.styles(
            &frame,
            transcript.as_ref(),
            true,
            &settings::Settings::default(),
        );
        assert_eq!(before[1].unwrap().kind, Warning);
        assert_eq!(before[2].unwrap().kind, Summary);
    }

    #[test]
    fn source_colors_survive_contrast_selection_and_osc_palette_changes() {
        let saved = settings::get();
        for minimum in [7., 10.] {
            let settings = settings::Settings {
                theme: "graphite".into(),
                minimum_contrast: minimum,
                ..Default::default()
            };
            settings::set(settings.clone());
            let mut vt = agent_vt(36, 4);
            vt.write(b"\x1b[34m> user\r\nsecond\r\nthird\r\n  more");
            let mut h = Highlighter::default();
            assert_eq!(scan(&mut vt, &mut h), [UserPrompt; 4]);
            vt.select_at(Some(vt::CellPosition { row: 1, col: 0 }), None, "cell")
                .unwrap();
            assert!(vt.frame().rows[1][0].selection_bg.is_some());
            assert_eq!(scan(&mut vt, &mut h), [UserPrompt; 4]);

            let mut vt = agent_vt(36, 2);
            vt.write(b"\x1b[34m> user\r\n> <hc from=x>auto</hc>");
            let (frame, context) = vt.captured_frame();
            let styles = h.styles(&frame, context.as_ref(), true, &settings);
            let user = styles[0].unwrap().color(&frame.rows[0][0]);
            let injected = styles[1].unwrap().color(&frame.rows[1][0]);
            assert_ne!(user, injected);
            assert!(vt::contrast(injected, styles[1].unwrap().tinted_bg) >= minimum);
        }
        let mut vt = agent_vt(36, 3);
        vt.write(
            b"\x1b]4;1;rgb:20/50/ff\x07\x1b[31m> user\r\nsecond\r\nthird\x1b[0m\r\n  more\r\nlast",
        );
        let mut h = Highlighter::default();
        vt.scroll_to_top();
        assert_eq!(scan(&mut vt, &mut h), [UserPrompt; 3]);
        let original = vt.frame().rows[0][0].source_fg.unwrap();
        assert_eq!(
            original,
            SourceColor {
                index: Some(1),
                rgb: Rgb(32, 80, 255)
            }
        );
        vt.scroll_to_bottom();
        assert_eq!(
            vt.captured_frame().1.unwrap().above.lines[0].first_fg,
            Some(original)
        );
        assert_eq!(scan(&mut vt, &mut h), [UserPrompt, UserPrompt, Plain]);
        settings::set((*saved).clone());
    }

    #[test]
    fn injected_color_does_not_replace_cyan_or_a_different_blue() {
        let saved = settings::get();
        for theme in ["graphite", "ink", "paper"] {
            let s = settings::Settings {
                theme: theme.into(),
                ..Default::default()
            };
            settings::set(s.clone());
            let mut vt = agent_vt(60, 2);
            vt.write(b"\x1b[38;2;85;165;240m> <hc from=x>auto\r\nB\x1b[36mc\x1b[96mC\x1b[38;2;10;30;220mx\x1b[34mb\x1b[94mB");
            let (frame, context) = vt.captured_frame();
            let style =
                Highlighter::default().styles(&frame, context.as_ref(), true, &s)[1].unwrap();
            for (x, c) in frame.rows[1].iter().take(6).enumerate() {
                assert_eq!(
                    style.color(c) != c.fg,
                    matches!(x, 0 | 4 | 5),
                    "{theme} at {x}"
                );
            }
        }
        settings::set((*saved).clone());
    }

    #[test]
    fn wrapped_tag_at_bottom_uses_the_following_screen_rows() {
        for (label, kind) in [
            ("› <hc from=x>내용</hc>", AutoInjected),
            ("[결정 필요] 내용", Decision),
        ] {
            let mut vt = agent_vt(8, 3);
            vt.write(format!("one\r\ntwo\r\n{label}\r\nend").as_bytes());
            vt.scroll_to_top();
            let mut h = Highlighter::default();
            assert_eq!(scan(&mut vt, &mut h), [Plain, Plain, kind]);
            vt.scroll_to_row(1);
            assert_eq!(scan(&mut vt, &mut h), [Plain, kind, kind]);
        }
    }

    #[test]
    fn combining_cluster_cannot_turn_into_a_tag_when_scrolled() {
        let mut vt = agent_vt(36, 3);
        vt.write("<h\u{0301}c from=x>\r\n[결정 필요] 내용\r\n  1. 선택\r\n[주의]".as_bytes());
        vt.scroll_to_top();
        let mut h = Highlighter::default();
        assert_eq!(scan(&mut vt, &mut h), [Plain, Decision, Choice]);
        vt.scroll_to_bottom();
        assert!(vt.captured_frame().1.unwrap().above.lines[0]
            .text
            .starts_with("<h\u{0301}c"));
        assert_eq!(scan(&mut vt, &mut h), [Decision, Choice, Warning]);
    }

    #[test]
    fn quoted_user_labels_and_tool_diffs_do_not_promote_to_responses() {
        assert_eq!(
            classify(&[
                "› 다음 예시를 검토해",
                "  [결정 필요] 질문",
                "  [주의] 그대로 출력",
                "• [결정 필요] 실제 응답",
                "  1. 선택"
            ]),
            [UserPrompt, UserPrompt, UserPrompt, Decision, Choice]
        );
        let mut vt = agent_vt(40, 4);
        vt.write("• Ran git diff\r\n\x1b[32m+ [필독] foo\r\n\x1b[31m- [주의] bar\x1b[0m\r\n- [완료] 실제 응답".as_bytes());
        assert_eq!(
            scan(&mut vt, &mut Highlighter::default()),
            [Plain, Plain, Plain, Summary]
        );
        for log in ["• Ran git diff", "• Explored files"] {
            let mut vt = agent_vt(40, 6);
            vt.write(format!("{log}\r\n  \x1b[32m+ [필독] foo\r\n  \x1b[31m- [주의] bar\r\n  \x1b[32m+ [완료] baz\x1b[0m\r\n[주의] 실제 경고\r\n• [완료] 요약").as_bytes());
            assert_eq!(
                scan(&mut vt, &mut Highlighter::default()),
                [Plain, Plain, Plain, Plain, Warning, Summary]
            );
        }
    }

    #[test]
    fn non_agents_settings_and_alternate_screens_disable_the_whole_overlay() {
        let mut vt = agent_vt(30, 2);
        vt.write("[결론]\r\n> <hc from=x>".as_bytes());
        let mut highlighter = Highlighter::default();
        let (frame, transcript) = vt.captured_frame();
        let mut s = settings::Settings::default();
        assert!(highlighter
            .styles(&frame, transcript.as_ref(), false, &s)
            .is_empty());
        assert_eq!(scan(&mut vt, &mut highlighter), [Summary, AutoInjected]);
        s.terminal_semantic_highlight = false;
        assert!(highlighter
            .styles(&frame, transcript.as_ref(), true, &s)
            .is_empty());
        vt.write("\x1b[?1049h\x1b[H[주의]".as_bytes());
        let (alt, alt_transcript) = vt.captured_frame();
        assert!(alt.alt_screen);
        assert!(highlighter
            .styles(
                &alt,
                alt_transcript.as_ref(),
                true,
                &settings::Settings::default()
            )
            .is_empty());
        vt.write(b"\x1b[?1049l");
        assert_eq!(scan(&mut vt, &mut highlighter), [Summary, AutoInjected]);
    }

    #[test]
    fn only_automatic_input_can_replace_explicit_blue_and_other_ansi_survives() {
        let mut vt = agent_vt(40, 2);
        vt.write(b"x\x1b[31mr\x1b[32mg\x1b[34mb\x1b[38;2;85;165;240mu\x1b[0;7mi\x1b[0m");
        let frame = vt.frame();
        let row = &frame.rows[0];
        let make = |k| Style::new(k, frame.bg, &settings::theme(), 1.);
        for kind in [Decision, Warning, Summary, AutoInjected, UserPrompt, Choice] {
            let mut style = make(kind);
            style.prompt = row[4].source_fg;
            for index in [1, 2, 5] {
                assert_eq!(
                    style.color(&row[index]),
                    row[index].fg,
                    "{kind:?} column {index}"
                );
            }
            for index in [3, 4] {
                assert_eq!(
                    style.color(&row[index]) != row[index].fg,
                    kind == AutoInjected,
                    "{kind:?}"
                );
            }
            assert_eq!(
                style.color(&row[0]) != row[0].fg,
                !matches!(kind, UserPrompt | Choice)
            );
            let selected = Cell {
                selection_bg: Some(Rgb(255, 255, 0)),
                ..row[0].clone()
            };
            assert_eq!(style.color(&selected), selected.fg);
        }
    }

    #[test]
    fn palette_contrasts_on_light_and_dark_themes_and_on_explicit_backgrounds() {
        let saved = settings::get();
        for theme in ["graphite", "ink", "moss", "paper"] {
            settings::set(settings::Settings {
                theme: theme.into(),
                ..Default::default()
            });
            let colors = settings::theme();
            let bg = vt::theme().bg;
            for kind in [AutoInjected, Decision, Warning, Summary] {
                for minimum in [1., 7.] {
                    let style = Style::new(kind, bg, &colors, minimum);
                    assert!((0.03..0.1).contains(&style.tint));
                    let cell = Cell {
                        text: "한".into(),
                        fg_is_default: true,
                        ..Default::default()
                    };
                    let tinted = mix(bg, style.stripe, style.tint);
                    assert!(
                        vt::contrast(style.color(&cell), tinted) >= minimum.max(4.5),
                        "{theme} {style:?}"
                    );
                    for base in [Rgb(0, 0, 0), Rgb(255, 255, 255)] {
                        let cell = Cell {
                            bg: Some(base),
                            ..cell.clone()
                        };
                        assert!(vt::contrast(style.color(&cell), base) >= minimum.max(4.5));
                    }
                }
            }
        }
        settings::set((*saved).clone());
    }
}
