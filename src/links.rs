//! Links in terminal text: Ghostty's URL and file path pattern, what a match
//! points to, and handing it to the system to open.

use fancy_regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};
use std::num::NonZeroU32;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

/// Ghostty's default link pattern (`src/config/url.zig`), plus the editor
/// remote schemes (`cursor://vscode-remote/...`, `vscode://vscode-remote/...`).
static PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    let schemes = r"https?://|mailto:|ftp://|file:|ssh:|git://|ssh://|tel:|magnet:|ipfs://|ipns://|gemini://|gopher://|news:|cursor://|vscode://";
    let ipv6 = r"(?:\[[:0-9a-fA-F]+(?:[:0-9a-fA-F]*)+\](?::[0-9]+)?)";
    let scheme_chars = r"[\w\-.~:/?#@!$&*+,;=%]";
    let path_chars = r"[\w\-.~:\/?#@!$&*+;=%]";
    let bracketed = r"(?:[\(\[]\w*[\)\]])?";
    let no_trailing_punctuation = r"(?<![,.])";
    let no_trailing_colon = r"(?<!:)";
    let dotted = r"(?=[\w\-.~:\/?#@!$&*+;=%]*\.)";
    let undotted = r"(?![\w\-.~:\/?#@!$&*+;=%]*\.)";
    let dotted_spaces = r"(?:(?<!:) (?!\w+:\/\/)(?!\.{0,2}\/)(?!~\/)[\w\-.~:\/?#@!$&*+;=%]*[\/.])*";
    let any_spaces = r"(?:(?<!:) (?!\w+:\/\/)(?!\.{0,2}\/)(?!~\/)[\w\-.~:\/?#@!$&*+;=%]+)*";
    let rooted = r"(?:\.\.\/|\.\/|(?<!\w)~\/|(?:[\w][\w\-.]*\/)*(?<!\w)\$[A-Za-z_]\w*\/|\.[\w][\w\-.]*\/|(?<![\w~\/])\/(?!\/))";
    let scheme_url = format!("(?:{schemes})(?:{ipv6}|{scheme_chars}+{bracketed})+{no_trailing_punctuation}");
    let rooted_path = format!(
        "{rooted}(?:{dotted}{path_chars}+{dotted_spaces}{no_trailing_colon}|{undotted}{path_chars}+{any_spaces}{no_trailing_colon})"
    );
    let bare_path = format!(r"{dotted}(?<!\$\d*)(?<!\w)[\w][\w\-.]*\/{path_chars}+{no_trailing_colon}");
    Regex::new(&format!("{scheme_url}|{rooted_path}|{bare_path}")).expect("link pattern")
});

/// The link in `text` that covers byte `at`.
pub fn find(text: &str, at: usize) -> Option<Range<usize>> {
    for m in PATTERN.find_iter(text) {
        let m = m.ok()?;
        if m.start() > at {
            return None;
        }
        if at < m.end() {
            return Some(m.range());
        }
    }
    None
}

/// Additional spellings are guesses, never links until the resolver verifies
/// them as files. Keep the original Ghostty match for URLs and mod handlers.
const MAX_FILE_CANDIDATES: usize = 12;
const MAX_JOINED_CANDIDATES: usize = 4;

fn ascii_extension(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(_, ext)| (1..=10).contains(&ext.len()) && ext.bytes().all(|b| b.is_ascii_alphanumeric()))
}

fn before_particle(raw: &str) -> Option<&str> {
    let name = raw.strip_suffix('.').unwrap_or(raw);
    let stem = name.trim_end_matches(|c| matches!(c, '\u{ac00}'..='\u{d7a3}'));
    let coordinates = !stem.ends_with('.') && without_suffix(stem, true) != stem;
    (stem.len() < name.len() && (ascii_extension(stem) || coordinates)).then_some(stem)
}

/// Don't let a catch-all mod turn a discarded suffix back into a link.
pub fn trailing_text(raw: &str, at: usize) -> bool {
    let end = raw[at..].find(' ').map_or(raw.len(), |i| at + i);
    before_particle(&raw[..end]).is_some_and(|stem| at >= stem.len())
        || raw[..end].rsplit(' ').skip(1).any(|word| ascii_extension(without_suffix(word, true)) || before_particle(word).is_some())
}

pub(crate) fn drive_path(raw: &str) -> bool {
    matches!(raw.as_bytes(), [drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic())
}

fn file_command(text: &str) -> bool {
    text.trim_start().split_once(char::is_whitespace).is_some_and(|(cmd, _)| {
        matches!(cmd.rsplit(['/', '\\']).next(), Some("open" | "ls" | "rm" | "cp" | "mv" | "cat" | "find"))
    })
}

fn glob_command(prefix: &str) -> bool {
    let prefix = prefix.trim_start();
    let prefix = prefix.strip_prefix("│ ").or_else(|| prefix.strip_prefix("> ")).unwrap_or(prefix);
    let prefix = prefix.strip_suffix(['"', '\'']).unwrap_or(prefix);
    prefix.ends_with(char::is_whitespace) && file_command(prefix)
}

fn glob_parent<'a>(path: &'a str, prefix: &str, joins: &[usize], quoted: bool) -> Option<&'a str> {
    if has_scheme(path) || path.contains("://") { return None; }
    let (parent, leaf) = if drive_path(path) { path.rsplit_once(['/', '\\']) } else { path.rsplit_once('/') }?;
    let wildcard = leaf.find(['*', '?'])?;
    if parent.is_empty() || leaf.contains(char::is_whitespace) || leaf.contains("**") { return None; }
    if !quoted && parent.rsplit_once(' ').is_some_and(|(prev, _)| {
        prev.split(' ').any(|w| ascii_extension(without_suffix(w, true)) || before_particle(w).is_some())
    }) {
        return None;
    }
    let leaf_start = prefix.len() + parent.len() + 1;
    // A pair of asterisks contributes nothing to the parity.
    let emphasis = path.starts_with('*') || prefix.matches('*').count() % 2 == 1 && !glob_command(prefix);
    // A following line of prose must not turn emphasis or punctuation
    // at the end of this line into a pattern.
    let first_after = joins.iter().copied().filter(|&at| leaf_start + wildcard < at && at < prefix.len() + path.len()).min();
    for part in std::iter::once(leaf).chain(first_after.map(|at| &leaf[..at - leaf_start])) {
        if emphasis && part.rsplit_once('*').is_some_and(|(_, tail)| {
            !tail.contains(|c: char| c.is_ascii_alphanumeric() || matches!(c, '/' | '\\' | '-' | '_'))
        }) {
            return None;
        }
        let stem = part.trim_end_matches(['?', '!', '.']);
        if !part.contains('*') && !stem.contains(['*', '?']) && (part[stem.len()..].contains(['!', '.']) || !glob_command(prefix)) {
            return None;
        }
    }
    if joins.iter().any(|&at| leaf_start < at && at <= leaf_start + wildcard) {
        let suffix = &leaf[wildcard..];
        if !(glob_command(prefix) && suffix.starts_with('*') && !suffix.ends_with('*') && ascii_extension(suffix)) { return None; }
    }
    // Keep the separator so the resolver can require an actual directory.
    Some(&path[..parent.len() + 1])
}

fn quoted_argument(text: &str, at: usize) -> Option<(Range<usize>, &str)> {
    let mut quotes = text.match_indices(['"', '\'']);
    while let Some((open, delimiter)) = quotes.next() {
        if open >= at { break; }
        let mut after = quotes.clone();
        let Some((close, _)) = after.find(|(_, q)| *q == delimiter) else { continue };
        let tail = text[close + 1..].split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'')).next()?;
        if at < close || (at < close + 1 + tail.len() && tail.contains(['*', '?']) && !text[open + 1..close].contains(['*', '?'])) {
            return Some((open + 1..close, tail));
        }
        quotes = after;
    }
    None
}

fn quoted_parent(text: &str, arg: &Range<usize>, tail: &str, joins: &[usize]) -> Option<(Range<usize>, Option<String>)> {
    let raw = &text[arg.clone()];
    let prefix = &text[..arg.start];
    if raw.contains(['*', '?']) {
        let parent = glob_parent(raw, prefix, joins, true)?;
        return Some((arg.start..arg.start + parent.len(), None));
    }
    // The shell can leave the glob unquoted on either side of the final
    // separator. Removing the closing quote shifts later byte offsets by one.
    if !tail.contains(['*', '?']) { return None; }
    let path = format!("{raw}{tail}");
    let drive = drive_path(&path);
    let separator = |c| c == '/' || drive && c == '\\';
    let inside = raw.ends_with(separator);
    if !inside && !tail.starts_with(separator) { return None; }
    let offsets: Vec<_> = joins.iter().map(|&j| if j > arg.end { j - 1 } else { j }).collect();
    let parent = glob_parent(&path, prefix, &offsets, true)?;
    (parent.len() == raw.len() + usize::from(!inside)).then(|| (arg.clone(), Some(path)))
}

/// A quoted glob has a single start, even if a shorter spelling after
/// an interior space happens to exist.
pub fn quoted_glob_range(text: &str, at: usize, joins: &[usize]) -> Option<Range<usize>> {
    if !text.contains(['*', '?']) || !text.is_char_boundary(at) { return None; }
    let (arg, tail) = quoted_argument(text, at)?;
    quoted_parent(text, &arg, tail, joins)?;
    Some(arg)
}

#[derive(Debug, PartialEq)]
pub struct GlobCandidate {
    pub range: Range<usize>,
    /// When the closing quote splits the path, probe the joined spelling.
    pub probe: Option<String>,
    pub dir_only: bool,
}

impl GlobCandidate {
    pub fn literal(range: Range<usize>) -> Self { Self { range, probe: None, dir_only: false } }
    fn directory(range: Range<usize>) -> Self { Self { range, probe: None, dir_only: true } }
}

/// Only spend spare probes on globs.
pub fn glob_candidates(text: &str, at: usize, joins: &[usize], joined: bool) -> Vec<GlobCandidate> {
    if !text.contains(['*', '?']) || !text.is_char_boundary(at) { return Vec::new(); }
    if let Some((arg, tail)) = quoted_argument(text, at) {
        let Some((dir, probe)) = quoted_parent(text, &arg, tail, joins) else { return Vec::new() };
        let end = if probe.is_some() { arg.end + 1 + tail.len() } else { arg.end };
        let mut ranges = vec![GlobCandidate { range: arg.start..end, probe, dir_only: false }];
        if dir.contains(&at) { ranges.push(GlobCandidate::directory(dir)); }
        return ranges;
    }

    // Keep the unquoted search window and path checks in sync with file_candidates.
    const WORDS: usize = 8;
    static RUN: LazyLock<regex::Regex> = LazyLock::new(|| {
        let chars = r"[\w\-.~:/\\?#@!$&*+;=%]";
        let parens = r"\([\w .-]+\)";
        let word = format!(r"(?:{chars}+|{parens}(?:\.\w|[/\\]){chars}*)(?:{parens}{chars}*)*");
        regex::Regex::new(&format!("{word}(?: {word})*")).unwrap()
    });
    let Some(run) = RUN.find_iter(text).find(|m| m.range().contains(&at)) else { return Vec::new() };
    let starts = text[run.start()..at].rmatch_indices(' ').map(|(i, _)| run.start() + i + 1)
        .chain([run.start()]).take(WORDS);
    let ends = text[at..run.end()].match_indices(' ').map(|(i, _)| at + i)
        .chain([run.end()]).take(WORDS);
    let mut pairs = Vec::new();
    for start in starts {
        for end in ends.clone() {
            let raw = &text[start..end];
            let path = without_suffix(before_particle(raw).unwrap_or(raw), true);
            let drive = drive_path(path);
            if raw.contains("//") || raw.contains('\\') && !drive
                || !drive && path.contains(':')
                || raw.split(' ').skip(1).any(|w| w.starts_with('/') || w.starts_with("./") || w.starts_with("../") || w.starts_with("~/") || drive_path(w))
            {
                continue;
            }
            if at < end && let Some(parent) = glob_parent(raw, &text[..start], joins, false) {
                pairs.push([start..end, start..start + parent.len()]);
            }
        }
    }
    let limit = if joined { MAX_JOINED_CANDIDATES } else { MAX_FILE_CANDIDATES };
    if pairs.len() * 2 > limit {
        pairs.sort_by_key(|[_, dir]| {
            let first = text[dir.clone()].split(' ').next().unwrap_or_default();
            (!first.contains(['/', '\\']), dir.len())
        });
    }
    let mut ranges = Vec::new();
    for [literal, directory] in pairs {
        let on_parent = directory.contains(&at);
        if ranges.len() + 1 + usize::from(on_parent) > limit { continue; }
        ranges.push(GlobCandidate::literal(literal));
        if on_parent { ranges.push(GlobCandidate::directory(directory)); }
    }
    ranges.sort_unstable_by_key(|c| (std::cmp::Reverse(c.range.len()), c.range.start));
    ranges.dedup();
    ranges
}

/// Include spaces on either side of the pointer, but never span a second
/// root or a URL. Bound both the search window and the number of probes:
/// each WSL probe can start a process.
pub fn file_candidates(text: &str, at: usize, matched: Option<Range<usize>>, damaged_mark: bool, joined: bool) -> Vec<Range<usize>> {
    const WORDS: usize = 8;
    static RUN: LazyLock<regex::Regex> = LazyLock::new(|| {
        // After a space, parentheses must lead into an extension or a
        // separator. A trailing annotation such as " (1권)" stays outside.
        let chars = r"[\w\-.~:/\\?#@!$&*+;=%]";
        let parens = r"\([\w .-]+\)";
        let word = format!(r"(?:{chars}+|{parens}(?:\.\w|[/\\]){chars}*)(?:{parens}{chars}*)*");
        regex::Regex::new(&format!("{word}(?: {word})*")).unwrap()
    });
    if !text.is_char_boundary(at) {
        return Vec::new();
    }
    let mut ranges = Vec::new();
    let mut restored = Vec::new();
    let mut add = |range: Range<usize>| {
        if range.contains(&at) {
            if let Some(stem) = before_particle(&text[range.clone()])
                && at < range.start + stem.len()
            {
                ranges.push(range.start..range.start + stem.len());
            }
            ranges.push(range);
        }
    };
    if let Some(range) = matched.clone() {
        if has_scheme(&text[range.clone()]) {
            return vec![range];
        }
        // Rooted paths without a dot before the first space can consume
        // every following word. Try the ends of those words too.
        for (i, _) in text[at..range.end].match_indices(' ').take(WORDS) {
            add(range.start..at + i);
        }
        add(range);
    }
    if let Some(run) = RUN.find_iter(text).find(|m| m.range().contains(&at)) {
        let starts = text[run.start()..at].rmatch_indices(' ').map(|(i, _)| run.start() + i + 1)
            .chain([run.start()]).take(WORDS);
        let ends = text[at..run.end()].match_indices(' ').map(|(i, _)| at + i)
            .chain([run.end()]).take(WORDS);
        for start in starts {
            for end in ends.clone() {
                let raw = &text[start..end];
                let name = before_particle(raw).unwrap_or(raw);
                let path = without_suffix(name, true);
                let drive = drive_path(path);
                if raw.contains("//") || raw.contains('\\') && !drive
                    || !drive && path.contains(':')
                    || raw.split(' ').skip(1).any(|w| w.starts_with('/') || w.starts_with("./") || w.starts_with("../") || w.starts_with("~/") || drive_path(w))
                {
                    continue;
                }
                let last = path.rsplit(' ').next().unwrap_or_default();
                if !last.contains(['.', '/', '\\']) || !(drive || path.contains('/') && path.contains('.') || ascii_extension(path)) {
                    continue;
                }
                add(start..end);
                // A truncated OSC 8 can leave the tail of a filename glued
                // directly to the first component of the visible path.
                if let Some((first, _)) = path.split_once('/')
                    && let Some((stem, tail)) = first.rsplit_once('.')
                    && !stem.is_empty() && !first.contains(' ')
                {
                    let base = start + first.len() - tail.len();
                    if !stem.is_ascii() && tail.strip_prefix("md").is_some_and(|s| s.starts_with(|c: char| c.is_ascii_uppercase())) {
                        // Reserve both the literal spelling and its particle-
                        // free variant at this known boundary, even on joins.
                        restored.push(base + 2);
                        add(base + 2..end);
                    } else if damaged_mark {
                        // A missing but intact URI is not evidence that an
                        // arbitrary dotted directory name was truncated.
                        let extension = tail.bytes().take(10).take_while(u8::is_ascii_alphanumeric).count();
                        for n in 1..=extension.min(tail.len().saturating_sub(1)) {
                            add(base + n..end);
                        }
                    }
                }
            }
        }
    }
    ranges.sort_unstable_by_key(|r| (std::cmp::Reverse(r.len()), r.start));
    ranges.dedup();
    // A single row combination must not use up the budget for longer
    // joins. Reserve the longest spelling, then favor the path itself over
    // surrounding prose or a list of independent filenames.
    let limit = if joined { MAX_JOINED_CANDIDATES } else { MAX_FILE_CANDIDATES };
    if ranges.len() <= limit { return ranges; }
    ranges[1..].sort_by_cached_key(|r| {
        let raw = &text[r.clone()];
        let path = without_suffix(before_particle(raw).unwrap_or(raw), true);
        let (first, _) = path.split_once(' ').unwrap_or((path, ""));
        let preceding = path.rsplit_once(' ').map_or("", |(p, _)| p);
        let multiple = preceding.split(' ').any(ascii_extension);
        (!restored.contains(&r.start), multiple, !first.contains(['/', '\\']), !ascii_extension(path))
    });
    ranges.truncate(limit);
    if let Some(range) = matched && !ranges.contains(&range) {
        ranges.truncate(limit - 1);
        ranges.push(range);
    }
    ranges.sort_unstable_by_key(|r| (std::cmp::Reverse(r.len()), r.start));
    ranges
}

/// A separator outside a quoted directory belongs to the probe only.
pub fn resolve_quoted_directory(raw: &str, resolve: impl FnOnce(&str) -> Option<Resolved>) -> Option<Resolved> {
    let slash = if drive_path(raw) && raw.contains('\\') { '\\' } else { '/' };
    let mut link = resolve(&format!("{raw}{slash}"))?;
    link.raw = raw.to_owned();
    link.spelling_end = raw.len();
    Some(link)
}

/// A standalone filename with coordinates (main.gd:42) also looks like a
/// custom URI scheme. Disambiguate only for inferred files, keeping the
/// displayed spelling in mod payloads and real OSC 8 schemes untouched.
pub fn resolve_candidate(raw: &str, mut resolve: impl FnMut(&str) -> Option<Resolved>) -> Option<Resolved> {
    if !has_scheme(raw) {
        return resolve(raw);
    }
    let mut file = resolve(&format!("./{raw}"))?;
    file.raw = raw.to_owned();
    file.spelling_end = file.spelling_end.checked_sub(2)?;
    Some(file)
}

/// The address-shaped word under the pointer, excluding surrounding punctuation.
pub fn word(text: &str, at: usize) -> Option<Range<usize>> {
    let allowed = |c: char| c.is_alphanumeric() || matches!(c, '-' | '_' | '/' | '.');
    if !text.get(at..)?.chars().next().is_some_and(allowed) {
        return None;
    }
    let start = text[..at].char_indices().rev().find(|(_, c)| !allowed(*c)).map_or(0, |(i, c)| i + c.len_utf8());
    let end = text[at..].char_indices().find(|(_, c)| !allowed(*c)).map_or(text.len(), |(i, _)| at + i);
    let trimmed = text[start..end].trim_matches('.');
    let start = start + text[start..end].len() - text[start..end].trim_start_matches('.').len();
    let end = start + trimmed.len();
    (start <= at && at < end).then_some(start..end)
}

/// Bare addresses refer to the hovered terminal's machine, never its names.
pub fn terminal_address<'a>(word: &str, source: &str, live: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let address = if word.contains('/') {
        word.to_owned()
    } else {
        crate::mirror::qualify(word, source.split_once('/').map(|(machine, _)| machine))
    };
    live.into_iter().any(|a| a == address).then_some(address)
}

#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    Url(String),
    File(PathBuf),
}

fn has_scheme(link: &str) -> bool {
    link.split_once(':').is_some_and(|(s, _)| {
        s.len() > 1 && s.starts_with(|c: char| c.is_ascii_alphabetic()) && s.chars().all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
    })
}

/// A spelling selected by the native detector or supplied by OSC 8. Owned so
/// WSL can resolve it in the background before matching the current mod rules.
#[derive(Clone, Debug, PartialEq)]
pub struct Resolved {
    raw: String,
    spelling_end: usize,
    remote: bool,
    pub native: Option<Target>,
    /// A handler can need a guest path, or a file URI spelling that the
    /// native opener treats as a URL. Verify both during resolution.
    handler_file: Option<PathBuf>,
}

/// What a link opens. File paths count only when they exist here; relative
/// ones need the terminal's folder.
pub fn resolve(link: &str, cwd: Option<&Path>, remote: bool) -> Resolved {
    let guest = !remote && crate::wsl::active().is_some();
    if guest && has_scheme(link) {
        return resolve_guest_url(link, crate::wsl::file_link_paths);
    }
    let (native, spelling, handler_file) = if has_scheme(link) {
        let native = existing_file_url(link, remote)
            .map_or_else(|| Target::Url(link.to_owned()), Target::File);
        let handler_file = if remote { None } else { alternate_file_url(link) };
        (Some(native), link, handler_file)
    } else if let Some((host, path, spelling)) = local_file(link, cwd, guest, remote) {
        (Some(Target::File(host)), spelling, guest.then_some(path))
    } else {
        (None, without_suffix(link, true), None)
    };
    Resolved { raw: link.to_owned(), spelling_end: spelling.len(), remote, native, handler_file }
}

fn local_file<'a>(link: &'a str, cwd: Option<&Path>, guest: bool, remote: bool) -> Option<(PathBuf, PathBuf, &'a str)> {
    let full = expand_file(link, cwd, guest)?;
    let paths = |path: &Path| {
        if guest { crate::wsl::file_link_paths(path) } else { Ok((path.to_path_buf(), path.to_path_buf())) }
    };
    let dir_only = link.ends_with('/') || (cfg!(windows) && link.ends_with('\\'));
    let exists = |host: &Path| if dir_only { host.is_dir() } else { host.exists() };
    // Windows ignores a trailing period when checking whether a path exists.
    if let Ok((host, path)) = paths(&full)
        && !(cfg!(windows) && host.extension().is_some_and(|ext| ext.is_empty())) && exists(&host)
    {
        return Some((host, path, link));
    }
    let full = full.to_str()?;
    // Strip punctuation in the original namespace, before converting to Windows.
    let bare = without_suffix(full, !remote);
    if bare == full { return None; }
    let (host, path) = paths(Path::new(bare)).ok()?;
    exists(&host).then(|| (host, path, without_suffix(link, !remote)))
}

fn expand_file(link: &str, cwd: Option<&Path>, guest: bool) -> Option<PathBuf> {
    let home = if guest { crate::wsl::home() } else { std::env::home_dir() };
    let expanded = if let Some(rest) = link.strip_prefix("~/") {
        join_file_path(&home?, rest, guest)
    } else if let Some(var) = link.strip_prefix('$') {
        let (name, rest) = var.split_once('/').unwrap_or((var, ""));
        let base = link_variable(name, cwd, home.as_deref(), guest)?;
        join_file_path(&base, rest, guest)
    } else {
        PathBuf::from(link)
    };
    let abs = expanded.is_absolute() || (guest && expanded.to_string_lossy().starts_with('/'));
    Some(if abs { expanded } else if guest { join_file_path(cwd?, expanded.to_str()?, true) } else { cwd?.join(expanded) })
}

// Plain paths may end in a period, diagnostic coordinates or a line range.
fn without_suffix(path: &str, ranges: bool) -> &str {
    let bare = path.strip_suffix('.').unwrap_or(path);
    if ranges {
        if let Some((head, lines)) = bare.rsplit_once("#L")
            && line_range(lines).is_some()
        {
            return head;
        }
        return without_colon_suffix(bare);
    }
    without_coordinates(bare)
}

fn without_colon_suffix(path: &str) -> &str {
    if let Some((head, lines)) = path.rsplit_once(':')
        && lines.contains('-')
        && line_range(lines).is_some()
    {
        return head;
    }
    without_coordinates(path)
}

fn without_coordinates(mut bare: &str) -> &str {
    for _ in 0..2 {
        match bare.rsplit_once(':') {
            Some((head, n)) if is_number(n) => bare = head,
            _ => break,
        }
    }
    bare
}

/// `5`, `5-12` or `5-L12`: the first line of a range.
fn line_range(text: &str) -> Option<u32> {
    let (start, end) = text.split_once('-').unwrap_or((text, "1"));
    let end = end.strip_prefix('L').unwrap_or(end);
    is_number(end).then_some(())?;
    start.parse::<NonZeroU32>().ok().map(NonZeroU32::get)
}

/// The `:line[:column]`, `:start-end` or `#Lstart[-end]` that `raw` adds after
/// the path spelling `bare`. A range gives its first line.
fn place(raw: &str, bare: &str) -> Option<(u32, Option<u32>)> {
    let rest = raw.strip_prefix(bare)?;
    let rest = rest.strip_suffix('.').unwrap_or(rest);
    if let Some(lines) = rest.strip_prefix("#L") {
        return line_range(lines).map(|line| (line, None));
    }
    let rest = rest.strip_prefix(':')?;
    if rest.contains('-') {
        return line_range(rest).map(|line| (line, None));
    }
    let (line, column) = rest.split_once(':').unwrap_or((rest, ""));
    let line = line.parse::<NonZeroU32>().ok()?.get();
    let column = column.parse::<NonZeroU32>().ok().map(NonZeroU32::get);
    Some((line, column))
}

fn resolve_guest_url(link: &str, paths: impl FnOnce(&Path) -> Result<(PathBuf, PathBuf), String>) -> Resolved {
    let mut resolved = Resolved {
        raw: link.to_owned(), spelling_end: link.len(), remote: false, native: None, handler_file: None,
    };
    if let Some(spelling) = local_file_uri(link) {
        // Decode before converting. Keep the guest path for mods and use the
        // translated path for Windows. Never let Windows reinterpret a missing guest file.
        if let Some(path) = decode_file_url_path(spelling).filter(|p| p.starts_with('/') && !p.starts_with("//")).map(PathBuf::from)
            && let Ok((host, guest)) = paths(&path)
            && host.exists()
        {
            resolved.native = Some(Target::File(host));
            resolved.handler_file = Some(guest);
        }
    } else {
        resolved.native = Some(Target::Url(link.to_owned()));
    }
    resolved
}

fn link_variable(name: &str, cwd: Option<&Path>, home: Option<&Path>, guest: bool) -> Option<PathBuf> {
    match name {
        "PWD" => cwd.map(Path::to_path_buf),
        "HOME" => home.map(Path::to_path_buf),
        _ if guest => None,
        _ => std::env::var_os(name).map(PathBuf::from),
    }
}

fn join_file_path(base: &Path, rest: &str, guest: bool) -> PathBuf {
    if guest && base.to_string_lossy().starts_with('/') {
        PathBuf::from(format!("{}/{}", base.to_string_lossy().trim_end_matches('/'), rest))
    } else {
        base.join(rest)
    }
}

fn is_number(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

fn existing_file_url(link: &str, remote: bool) -> Option<PathBuf> {
    let rest = link.strip_prefix("file://")?;
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    // Another host's file, or no path.
    if !rest.starts_with('/') {
        return None;
    }
    let path = rest.split(['?', '#']).next()?;
    let exact = file_url_path(&decode_file_url_path(path)?);
    if exact.exists() {
        return Some(exact);
    }
    if remote {
        return None;
    }
    // Escaped suffix characters belong to the filename.
    let bare = without_colon_suffix(path);
    if bare == path {
        return None;
    }
    let file = file_url_path(&decode_file_url_path(bare)?);
    file.exists().then_some(file)
}

/// File rules see all file URIs. Only an empty authority or localhost
/// can name a local file.
fn handler_file_uri(link: &str) -> Option<(&str, &str)> {
    let (scheme, rest) = link.split_once(':')?;
    if !scheme.eq_ignore_ascii_case("file") {
        return None;
    }
    let rest = rest.split(['?', '#']).next()?;
    Some(if let Some(rest) = rest.strip_prefix("//").or_else(|| rest.strip_prefix(r"\\")) {
        rest.split_at(rest.find(['/', '\\']).unwrap_or(rest.len()))
    } else {
        ("", rest)
    })
}

pub fn local_file_uri(link: &str) -> Option<&str> {
    let (host, spelling) = handler_file_uri(link)?;
    (host.is_empty() || host.eq_ignore_ascii_case("localhost")).then_some(spelling)
}

fn alternate_file_url(link: &str) -> Option<PathBuf> {
    // existing_file_url already checked the canonical forms. File rules
    // also accept file:/... and case-insensitive schemes and authorities.
    if link.starts_with("file:///") || link.starts_with("file://localhost/") {
        return None;
    }
    let path = file_url_path(&decode_file_url_path(local_file_uri(link)?)?);
    (can_verify_handler_path(&path) && path.exists()).then_some(path)
}

fn decode_file_url_path(path: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(path.len());
    let mut i = 0;
    while i < path.len() {
        if path.as_bytes()[i] == b'%' {
            bytes.push(u8::from_str_radix(path.get(i + 1..i + 3)?, 16).ok()?);
            i += 3;
        } else {
            bytes.push(path.as_bytes()[i]);
            i += 1;
        }
    }
    String::from_utf8(bytes).ok()
}

fn file_url_path(path: &str) -> PathBuf {
    // `/C:/Users/...` names `C:\Users\...`.
    if cfg!(windows) && path.as_bytes().get(2) == Some(&b':') && path.as_bytes()[1].is_ascii_alphabetic() {
        return PathBuf::from(path[1..].replace('/', "\\"));
    }
    PathBuf::from(path)
}

fn can_verify_handler_path(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};

        let bytes = path.as_os_str().as_encoded_bytes();
        if bytes.starts_with(br"\\") || bytes.starts_with(b"//")
            || matches!(path.components().next(), Some(Component::Prefix(prefix))
                if matches!(prefix.kind(), Prefix::UNC(..) | Prefix::VerbatimUNC(..) | Prefix::DeviceNS(..)))
        {
            return false;
        }
    }
    path.has_root()
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Url,
    File,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(try_from = "RuleSpec")]
pub struct Rule {
    kind: Kind,
    pattern: regex::Regex,
}

#[derive(Deserialize)]
struct RuleSpec {
    kind: Kind,
    pattern: String,
}

impl TryFrom<RuleSpec> for Rule {
    type Error = regex::Error;

    fn try_from(spec: RuleSpec) -> Result<Self, Self::Error> {
        Ok(Self { kind: spec.kind, pattern: regex::Regex::new(&spec.pattern)? })
    }
}

pub type Handlers = Vec<(String, std::rc::Rc<[Rule]>)>;

#[derive(Clone, Debug, PartialEq)]
pub struct Click {
    /// Each mod receives the link view selected by its first matching rule.
    pub handlers: Vec<(String, Value)>,
    pub native: Option<Target>,
}

impl Resolved {
    pub fn verified_local_file(&self) -> bool {
        !self.remote && (self.handler_file.is_some() || matches!(self.native, Some(Target::File(_))))
    }

    pub fn click(self, active: &Handlers) -> Option<Click> {
        let Self { raw, spelling_end, remote, native, handler_file } = self;
        let raw = raw.as_str();
        let spelling = &raw[..spelling_end];
        if active.is_empty() {
            return native.map(native_click);
        }

        let uri = handler_file_uri(raw);
        let is_url = has_scheme(raw) && (uri.is_some() || !matches!(native, Some(Target::File(_))));
        let decoded = uri.and_then(|(_, path)| decode_file_url_path(path));
        let file_spelling = if let Some((_, path)) = uri {
            Some(decoded.as_deref().unwrap_or(path))
        } else if !is_url {
            // The desktop's files cannot tell us whether a remote suffix is literal.
            Some(if remote { without_suffix(raw, true) } else { spelling })
        } else {
            None
        };

        let mut handlers = Vec::new();
        let mut file_link = None;
        let mut url_link = None;
        for (id, rules) in active {
            if handlers.iter().any(|(name, _)| name == id) {
                continue;
            }
            let Some(rule) = rules.iter().find(|rule| match rule.kind {
                Kind::Url => is_url && rule.pattern.is_match(raw),
                Kind::File => file_spelling.is_some_and(|path| rule.pattern.is_match(path)),
            }) else { continue };
            let link = match rule.kind {
                Kind::Url => url_link.get_or_insert_with(|| json!({"kind": "url", "raw": raw, "url": raw})),
                Kind::File => file_link.get_or_insert_with(|| {
                    let path = if remote {
                        None
                    } else if let Some(path) = handler_file.as_deref() {
                        Some(path)
                    } else {
                        match &native {
                            Some(Target::File(path)) => Some(path.as_path()),
                            _ => None,
                        }
                    };
                    let mut link = json!({"kind": "file", "raw": raw, "path": path.and_then(Path::to_str)});
                    if uri.is_none()
                        && let Some((line, column)) = file_spelling.and_then(|bare| place(raw, bare))
                    {
                        link["line"] = line.into();
                        if let Some(column) = column {
                            link["column"] = column.into();
                        }
                    }
                    link
                }),
            };
            handlers.push((id.clone(), link.clone()));
        }
        if handlers.is_empty() {
            return native.map(native_click);
        }

        let native = if remote && file_spelling.is_some() { None } else { native };
        Some(Click { handlers, native })
    }
}

fn native_click(native: Target) -> Click {
    Click { handlers: Vec::new(), native: Some(native) }
}

/// Returns true when a mod handles the click and false when native opening can proceed.
pub async fn dispatch<T, F>(
    handlers: impl IntoIterator<Item = (String, T)>,
    mut call: impl FnMut(&str, T) -> F,
) -> Result<bool, (String, String)>
where
    F: std::future::Future<Output = Result<String, String>>,
{
    for (name, entry) in handlers {
        let result = call(&name, entry).await.map_err(|error| (name.clone(), error))?;
        match result.as_str() {
            "handled" => return Ok(true),
            "pass" => {}
            _ => return Err((name, format!("handleLink returned {result:?}; expected \"handled\" or \"pass\""))),
        }
    }
    Ok(false)
}

/// Hands the target to the system's default handler.
pub fn open(target: &Target) {
    let arg = match target {
        Target::Url(u) => std::ffi::OsStr::new(u),
        Target::File(p) => p.as_os_str(),
    };
    open_system(arg);
}

#[cfg(windows)]
fn open_system(arg: &std::ffi::OsStr) {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::{
        System::Com::{COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize},
        UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
    };

    let mut wide: Vec<u16> = arg.encode_wide().collect();
    if wide.contains(&0) {
        tracing::warn!("cannot open a link containing a NUL");
        return;
    }
    wide.push(0);
    // ShellExecuteW can pump messages; never reenter GPUI while it handles a click.
    std::thread::spawn(move || {
        let initialized = unsafe { CoInitializeEx(std::ptr::null(), (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32) };
        // Explorer interprets '=' as its own arguments; the handler gets a literal target.
        let result = unsafe {
            ShellExecuteW(std::ptr::null_mut(), std::ptr::null(), wide.as_ptr(), std::ptr::null(), std::ptr::null(), SW_SHOWNORMAL)
        } as isize;
        if result <= 32 {
            tracing::warn!("cannot open link: ShellExecuteW returned {result}");
        }
        if initialized >= 0 {
            unsafe { CoUninitialize() };
        }
    });
}

#[cfg(not(windows))]
fn open_system(arg: &std::ffi::OsStr) {
    let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    let spawned = std::process::Command::new(opener)
        .arg(arg)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    match spawned {
        // Reaped off the UI thread so it never lingers as a zombie.
        Ok(mut child) => drop(std::thread::spawn(move || child.wait())),
        Err(e) => tracing::warn!("cannot run {opener}: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_file_urls_convert_decoded_paths_before_opening() {
        let file = std::env::temp_dir().join(format!("herdr-guest-url-{}", std::process::id()));
        std::fs::write(&file, "").unwrap();
        let active = vec![("viewer".into(), rules(json!([{"kind":"file", "pattern":r"\.txt$"}])))];
        let raw = "FiLe://LOCALHOST/home/test/sub/../a%20b%23.txt";
        let resolve = |raw| resolve_guest_url(raw, |path| {
            assert_eq!(path, Path::new("/home/test/sub/../a b#.txt"));
            Ok((file.clone(), PathBuf::from("/home/test/a b#.txt")))
        });
        let hit = resolve(raw).click(&active).unwrap();
        assert_eq!(hit.native, Some(Target::File(file.clone())));
        assert_eq!(hit.handlers[0].1, json!({"kind":"file", "raw":raw, "path":"/home/test/a b#.txt"}));
        std::fs::remove_file(&file).unwrap();
        let hit = resolve(raw).click(&active).unwrap();
        assert_eq!(hit.native, None);
        assert_eq!(hit.handlers[0].1, json!({"kind":"file", "raw":raw, "path":null}));
        let missing = resolve_guest_url("file:///C:/notes.txt", |path| {
            assert_eq!(path.as_os_str(), "/C:/notes.txt");
            Err("not in the guest".into())
        });
        assert_eq!(missing.native, None);
        assert_eq!(resolve_guest_url("file:///home/test/missing", |_| Err("unavailable".into())).native, None);
        assert_eq!(resolve_guest_url("https://example.com", |_| panic!("not a file")).native, Some(Target::Url("https://example.com".into())));
    }

    #[test]
    fn guest_link_variables_never_read_host_environment() {
        let home = Path::new("/home/guest");
        let cwd = Path::new("/work");
        assert_eq!(link_variable("HOME", Some(cwd), Some(home), true), Some(home.to_path_buf()));
        assert_eq!(link_variable("PWD", Some(cwd), Some(home), true), Some(cwd.to_path_buf()));
        assert_eq!(link_variable("HOME", Some(cwd), None, true), None);
        assert_eq!(link_variable("PATH", Some(cwd), Some(home), true), None);
        assert_eq!(link_variable("PATH", None, None, false), std::env::var_os("PATH").map(PathBuf::from));
    }

    #[test]
    fn guest_file_joins_keep_posix_separators_on_every_host() {
        assert_eq!(join_file_path(Path::new("/home/alice"), "src/main.rs", true), PathBuf::from("/home/alice/src/main.rs"));
        assert_eq!(join_file_path(Path::new("/"), "src/main.rs", true), PathBuf::from("/src/main.rs"));
        assert_eq!(join_file_path(Path::new(r"C:\Users\alice"), "src/main.rs", true), Path::new(r"C:\Users\alice").join("src/main.rs"));
        assert_eq!(join_file_path(Path::new("/home/alice"), "src/main.rs", false), Path::new("/home/alice").join("src/main.rs"));
    }

    fn rules(value: Value) -> std::rc::Rc<[Rule]> {
        serde_json::from_value::<Vec<Rule>>(value).unwrap().into()
    }

    #[test]
    fn rules_match_the_link_kind_and_full_destination_in_layout_order() {
        let localhost = rules(json!([
            {"kind": "url", "pattern": "^https?://localhost(?::[0-9]+)?(?:[/?#]|$)"},
            {"kind": "url", "pattern": "#anchor$"}
        ]));
        let active = [
            ("specialist".into(), localhost.clone()),
            ("viewer".into(), rules(json!([{"kind": "file", "pattern": "\\.png$"}]))),
            ("browser".into(), rules(json!([{"kind": "url", "pattern": "^https?:"}]))),
            ("specialist".into(), localhost),
        ].to_vec();
        let url = "http://localhost:8123/view.png?a=1#anchor";
        let hit = resolve(url, None, true).click(&active).unwrap();
        let payload = json!({"kind":"url", "raw":url, "url":url});
        assert_eq!(hit.handlers, [("specialist".to_owned(), payload.clone()), ("browser".to_owned(), payload)]);
        assert_eq!(hit.native, Some(Target::Url(url.into())));

        let other = resolve("http://localhost.example.com", None, false).click(&active).unwrap();
        assert_eq!(other.handlers.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(), ["browser"]);
        let foreign = "file://server/plot.png";
        let hit = resolve(foreign, None, false).click(&active).unwrap();
        assert_eq!(hit.handlers, [("viewer".to_owned(), json!({"kind":"file", "raw":foreign, "path":null}))]);
        assert_eq!(hit.native, Some(Target::Url(foreign.into())));
    }

    #[test]
    fn handlers_use_the_native_match_and_opener_destination() {
        use Kind::{File, Url};

        let tmp = if cfg!(windows) { std::env::temp_dir() } else { crate::test_tmp() };
        let cwd = tmp.join(format!("herdr-link-targets-{}", std::process::id()));
        for name in ["src/main.rs", "plot.png", "test folder/file.txt", "folder/file.txt", "peer/t7"] {
            let path = cwd.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "").unwrap();
        }
        #[cfg(unix)]
        std::fs::write(cwd.join("src/main.rs:7"), "").unwrap();
        let literal = if cfg!(unix) { "./src/main.rs:7" } else { "./src/main.rs" };
        let active = vec![("editor".into(), rules(json!([
            {"kind": "url", "pattern": r"^(?:https?://localhost:|tel:|file://nas/)"},
            {"kind": "file", "pattern": r"\.(png|rs|txt|ini)$|^(\./src/main\.rs:7|src/\.\.)$"}
        ])))];
        let unmatched = vec![("unused".into(), rules(json!([{"kind":"file","pattern":"^$"},{"kind":"url","pattern":"^$"}])))];
        let f = |path: &str| Some(Target::File(cwd.join(path)));
        let u = |url: &str| Some(Target::Url(url.into()));
        let localhost = "http://localhost:8080/docs";
        let full_url = "http://localhost:8123/view.png?a=1#anchor";
        let nas = "file://nas/tmp/plot.png";
        let slashed = cwd.join("plot.png").to_string_lossy().replace('\\', "/");
        let encoded: String = slashed.bytes().map(|b| {
            if b.is_ascii_alphanumeric() || b"/-._~:".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }
        }).collect();
        let root = if cfg!(windows) { "/" } else { "" };
        let file_uri = format!("file://localhost{root}{encoded}");
        let upper_uri = format!("FiLe://LOCALHOST{root}{encoded}");
        let uri_file = Some(Target::File(file_url_path(&format!("{root}{slashed}"))));

        // No pointer means OSC 8. The first target is master's opener
        // destination, the second is the destination after a handler passes.
        let cases = [
            ("(http://localhost:8080/docs)", Some("docs"), false, Some((Url, localhost)), u(localhost), u(localhost)),
            (full_url, None, true, Some((Url, full_url)), u(full_url), u(full_url)),
            ("tel:12345", Some("12345"), false, Some((Url, "tel:12345")), u("tel:12345"), u("tel:12345")),
            ("src/main.rs:12:5: error", Some("main.rs"), false, Some((File, "src/main.rs:12:5")), f("src/main.rs"), f("src/main.rs")),
            ("src/main.rs:0:5", Some("main.rs"), false, Some((File, "src/main.rs:0:5")), f("src/main.rs"), f("src/main.rs")),
            ("src/main.rs:12:0", Some("main.rs"), false, Some((File, "src/main.rs:12:0")), f("src/main.rs"), f("src/main.rs")),
            ("./src/main.rs:7", Some("main.rs"), false, Some((File, "./src/main.rs:7")), f(literal), f(literal)),
            ("src/..", Some(".."), false, Some((File, "src/..")), f("src/.."), f("src/..")),
            ("./test folder/file.txt", Some("file.txt"), false, Some((File, "./test folder/file.txt")), f("./test folder/file.txt"), f("./test folder/file.txt")),
            ("--out=$PWD/plot.png", Some("plot.png"), false, Some((File, "$PWD/plot.png")), f("plot.png"), f("plot.png")),
            ("./x.png", Some("x.png"), false, Some((File, "./x.png")), None, None),
            ("./gone.rs:42:7", Some("gone.rs"), false, Some((File, "./gone.rs:42:7")), None, None),
            ("./plot.png", Some("plot.png"), true, Some((File, "./plot.png")), f("./plot.png"), None),
            ("./x.png", Some("x.png"), true, Some((File, "./x.png")), None, None),
            (file_uri.as_str(), None, false, Some((File, file_uri.as_str())), uri_file.clone(), uri_file.clone()),
            (file_uri.as_str(), None, true, Some((File, file_uri.as_str())), uri_file, None),
            (upper_uri.as_str(), None, true, Some((File, upper_uri.as_str())), u(&upper_uri), None),
            ("file:C:/Windows/win.ini", Some("win.ini"), true, Some((File, "file:C:/Windows/win.ini")), u("file:C:/Windows/win.ini"), None),
            ("FiLe:C:/Windows/win.ini", None, true, Some((File, "FiLe:C:/Windows/win.ini")), u("FiLe:C:/Windows/win.ini"), None),
            (r"file:C:\Windows\win.ini", None, true, Some((File, r"file:C:\Windows\win.ini")), u(r"file:C:\Windows\win.ini"), None),
            (nas, Some("plot.png"), false, Some((Url, nas)), u(nas), u(nas)),
            ("https://example.com/outside", Some("outside"), false, None, u("https://example.com/outside"), u("https://example.com/outside")),
            ("can't open plot.png", Some("plot.png"), false, None, None, None),
            ("peer/t7", Some("t7"), false, None, None, None),
        ];

        for (text, pointer, remote, handled, expected_native, expected_pass) in cases {
            let raw = match pointer {
                Some(word) => {
                    let at = text.find(word).unwrap() + word.len() - 1;
                    find(text, at).map(|range| &text[range])
                }
                None => Some(text),
            };
            let click = |rules: &Handlers| raw.and_then(|raw| resolve(raw, Some(&cwd), remote).click(rules));
            let expected_payload = handled.map(|(kind, expected_raw)| {
                assert_eq!(raw, Some(expected_raw), "{text}");
                match kind {
                    Url => json!({"kind":"url", "raw":expected_raw, "url":expected_raw}),
                    File => {
                        let path = match &expected_pass { Some(Target::File(path)) => Some(path.as_path()), _ => None };
                        let mut link = json!({"kind":"file", "raw":expected_raw, "path":path.map(Path::to_string_lossy)});
                        let place = match expected_raw {
                            "src/main.rs:12:5" => Some((12, Some(5))),
                            "src/main.rs:12:0" => Some((12, None)),
                            "./gone.rs:42:7" => Some((42, Some(7))),
                            "./src/main.rs:7" if !cfg!(unix) => Some((7, None)),
                            _ => None,
                        };
                        if let Some((line, column)) = place {
                            link["line"] = json!(line);
                            if let Some(column) = column {
                                link["column"] = json!(column);
                            }
                        }
                        link
                    }
                }
            });
            let hit = click(&active);
            let payload = hit.as_ref().and_then(|click| click.handlers.first().map(|(_, link)| link));
            assert_eq!(payload, expected_payload.as_ref(), "handler payload for {text}");
            assert_eq!(hit.and_then(|click| click.native), expected_pass, "opener after pass for {text}");
            assert_eq!(click(&Vec::new()), expected_native.clone().map(native_click), "no handlers for {text}");
            assert_eq!(click(&unmatched), expected_native.map(native_click), "no rule matched {text}");
        }
        let at = "peer/t7".len() - 1;
        assert_eq!(terminal_address(&"peer/t7"[word("peer/t7", at).unwrap()], "t1", ["peer/t7"]).as_deref(), Some("peer/t7"));
        std::fs::remove_dir_all(cwd).unwrap();
    }

    #[test]
    fn places_come_from_the_suffix_after_the_path() {
        assert_eq!(place("src/a.rs:12:5", "src/a.rs"), Some((12, Some(5))));
        assert_eq!(place("src/a.rs:12", "src/a.rs"), Some((12, None)));
        assert_eq!(place("src/a.rs:12.", "src/a.rs"), Some((12, None)));
        assert_eq!(place("src/a.rs", "src/a.rs"), None);
        assert_eq!(place("src/a.rs:7", "src/a.rs:7"), None);
        assert_eq!(place("src/a.rs:x", "src/a.rs"), None);
        assert_eq!(place("src/a.rs:4294967296:5", "src/a.rs"), None);
        assert_eq!(place("src/a.rs:12:4294967296", "src/a.rs"), Some((12, None)));
        assert_eq!(place("file:///a.rs", "/a.rs"), None);
        assert_eq!(place("C:/src/a.rs:12:5", "C:/src/a.rs"), Some((12, Some(5))));
        assert_eq!(place(r"C:\src\a.rs:12:5", r"C:\src\a.rs"), Some((12, Some(5))));
        assert_eq!(place("C:/src/a.rs", "C:/src/a.rs"), None);
        assert_eq!(place("src/a.rs:5-12", "src/a.rs"), Some((5, None)));
        assert_eq!(place("src/a.rs#L42", "src/a.rs"), Some((42, None)));
        assert_eq!(place("src/a.rs#L5-L12", "src/a.rs"), Some((5, None)));
        assert_eq!(place("src/a.rs#L5-12.", "src/a.rs"), Some((5, None)));
        assert_eq!(place("src/a.rs:5-x", "src/a.rs"), None);
        assert_eq!(place("src/a.rs#Lx", "src/a.rs"), None);
    }

    #[test]
    fn line_ranges_and_anchors_after_a_path_are_not_part_of_it() {
        let dir = std::env::temp_dir().join(format!("herdr-link-ranges-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/main.rs"), "").unwrap();
        let file = Some(Target::File(dir.join("src/main.rs")));
        for link in ["src/main.rs:5-12", "src/main.rs#L42", "src/main.rs#L5-L12", "src/main.rs#L5-12", "src/main.rs#L5-12."] {
            assert_eq!(first(&format!("see {link} now")), Some(link), "{link}");
            assert_eq!(native_target(link, Some(&dir)), file, "{link}");
            assert_eq!(resolve(link, Some(&dir), true).native, None, "{link}");
        }
        for link in ["src/main.rs:5-x", "src/main.rs#Lx", "src/main.rs#5"] {
            assert_eq!(native_target(link, Some(&dir)), None, "{link}");
        }
        let slashed = dir.join("src/main.rs").to_string_lossy().replace('\\', "/");
        let root = if cfg!(windows) { "/" } else { "" };
        let anchored_uri = format!("file://{root}{slashed}#L5-L12");
        assert_eq!(native_target(&anchored_uri, None), file);
        assert_eq!(resolve(&anchored_uri, None, true).native, file);
        for suffix in [":5-12", ":42"] {
            let uri = format!("file://{root}{slashed}{suffix}");
            assert_eq!(native_target(&uri, None), file, "{suffix}");
            assert_eq!(resolve(&uri, None, true).native, Some(Target::Url(uri.clone())), "{suffix}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn file_uris_offer_both_views_and_keep_the_local_opener() {
        let dir = std::env::temp_dir().join(format!("herdr-file-uri-handlers-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("plot.png"), "").unwrap();
        let slashed = dir.to_string_lossy().replace('\\', "/");
        let root = if cfg!(windows) { "/" } else { "" };
        let encoded: String = slashed.bytes().map(|b| {
            if b.is_ascii_alphanumeric() || b"/-._~:".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }
        }).collect();
        let active = vec![
            ("files".into(), rules(json!([{"kind":"file", "pattern":r"\.png$"}]))),
            ("urls".into(), rules(json!([{"kind":"url", "pattern":"(?i)^file:"}]))),
        ];
        let urls_only = vec![active[1].clone()];
        let drive_uri = "file:C:/Windows/win.ini";
        assert_eq!(resolve(drive_uri, None, true).click(&urls_only).unwrap().native, None);
        let unmatched = vec![("unused".into(), rules(json!([{"kind":"url", "pattern":"^https:"}])))];
        let existing = file_url_path(&format!("{root}{slashed}/plot.png"));
        for (name, exists) in [("plot.png", true), ("missing.png", false)] {
            let variants = [
                (format!("file:{root}{encoded}/{name}"), "", true),
                (format!("file://{root}{encoded}/{name}"), "", true),
                (format!("file://localhost{root}{encoded}/{name}"), "localhost", true),
                (format!("file://host{root}{encoded}/{name}"), "host", false),
                (format!(r"file:\\nas\share\{name}"), "nas", false),
                (format!(r"file://\\nas\share\{name}"), "", false),
                #[cfg(windows)]
                (format!("file:%2F%2Fnas%2Fshare%2F{name}"), "", false),
                #[cfg(windows)]
                (format!("file:%5C%5C%3F%5CUNC%5Cnas%5Cshare%5C{name}"), "", false),
                #[cfg(windows)]
                (format!("file:%5C%5C.%5Cdevice%5C{name}"), "", false),
                (format!("FiLe:{name}"), "", false),
            ];
            for (raw, authority, can_verify_local) in variants {
                let (host, spelling) = handler_file_uri(&raw).unwrap();
                assert_eq!(host, authority, "{raw}");
                if host.is_empty() && !can_verify_local {
                    // Check the guard before the click can reach a filesystem probe.
                    let path = file_url_path(&decode_file_url_path(spelling).unwrap());
                    assert!(!can_verify_handler_path(&path), "{raw}");
                }
                let original = native_target(&raw, None);
                for remote in [false, true] {
                    let verified = exists && !remote && can_verify_local;
                    let hit = resolve(&raw, None, remote).click(&active).unwrap();
                    let path = verified.then(|| existing.to_str().unwrap());
                    let url = json!({"kind":"url", "raw":raw, "url":raw});
                    let file = json!({"kind":"file", "raw":raw, "path":path});
                    let native = if remote { None } else { original.clone() };
                    assert_eq!(hit.handlers, [("files".to_owned(), file), ("urls".to_owned(), url.clone())], "{raw}");
                    assert_eq!(hit.native, native, "{raw}");

                    let hit = resolve(&raw, None, remote).click(&urls_only).unwrap();
                    assert_eq!(hit.handlers, [("urls".to_owned(), url)], "{raw}");
                    assert_eq!(hit.native, native, "{raw}");
                    assert_eq!(
                        resolve(&raw, None, remote).click(&unmatched),
                        original.clone().map(native_click),
                        "{raw}"
                    );
                }
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_non_utf8_path_is_null_in_the_payload_and_exact_for_a_pass() {
        use std::os::unix::ffi::OsStringExt;

        let dir = crate::test_tmp().join(format!("herdr-link-non-utf8-{}", std::process::id()));
        let cwd = dir.join(std::ffi::OsString::from_vec(b"assets-\xff".to_vec()));
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(cwd.join("plot.png"), "").unwrap();
        let active = vec![("files".into(), rules(json!([{"kind":"file", "pattern":r"\.png$"}])))];
        let raw = "./plot.png";
        let hit = resolve(raw, Some(&cwd), false).click(&active).unwrap();
        assert_eq!(hit.handlers[0].1, json!({"kind":"file", "raw":raw, "path":null}));
        assert_eq!(hit.native, Some(Target::File(cwd.join(raw))));

        let uri = format!("file://{}/assets-%FF/plot.png", dir.display());
        let hit = resolve(&uri, None, false).click(&active).unwrap();
        assert_eq!(hit.handlers[0].1, json!({"kind":"file", "raw":uri, "path":null}));
        assert_eq!(hit.native, Some(Target::Url(uri)));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn dispatch_keeps_passing_in_order_and_stops_on_handled_or_error() {
        use std::{future::{Future, ready}, pin::pin, task::{Context, Poll, Waker}};

        for (second, expected, calls) in [
            (Ok("pass"), Ok(false), 3),
            (Ok("handled"), Ok(true), 2),
            (Ok("invalid"), Err(("second".to_owned(), "handleLink returned \"invalid\"; expected \"handled\" or \"pass\"".into())), 2),
            (Err("tunnel failed"), Err(("second".to_owned(), "tunnel failed".into())), 2),
        ] {
            let mut visited = Vec::new();
            let handlers = [("first".into(), Ok("pass")), ("second".into(), second), ("third".into(), Ok("pass"))];
            {
                let mut future = pin!(dispatch(handlers, |name, result| {
                    visited.push(name.to_owned());
                    ready(result.map(str::to_owned).map_err(str::to_owned))
                }));
                assert_eq!(future.as_mut().poll(&mut Context::from_waker(Waker::noop())), Poll::Ready(expected));
            }
            assert_eq!(visited, ["first", "second", "third"][..calls]);
        }
    }

    fn native_target(link: &str, cwd: Option<&Path>) -> Option<Target> {
        resolve(link, cwd, false).native
    }

    fn first(text: &str) -> Option<&str> {
        PATTERN.find(text).unwrap().map(|m| m.as_str())
    }

    fn candidates_at(text: &str, at: usize) -> Vec<&str> {
        file_candidates(text, at, find(text, at), false, false).into_iter().map(|r| {
            assert!(r.contains(&at));
            &text[r]
        }).collect()
    }

    #[test]
    fn glob_commands_accept_one_gutter_and_a_quoted_argument() {
        for prefix in ["open ", "  │ /usr/bin/ls -l \"", "> rm '", "cp ", "mv ", "cat ", "find "] {
            assert!(glob_command(prefix), "{prefix}");
        }
        for prefix in ["open", "open\"", "see ", "│ see ", "> │ open ", "notopen "] {
            assert!(!glob_command(prefix), "{prefix}");
        }
        assert_eq!(glob_parent(r"C:\work\0*.png", "", &[], false), Some(r"C:\work\"));
        assert_eq!(glob_parent("C:/work/icon.jp?", "open ", &[], false), Some("C:/work/"));
        assert_eq!(glob_parent("/*.png", "open ", &[], false), None);
        assert_eq!(glob_parent("./work/0* copy.png", "open ", &[], false), None);
        assert_eq!(glob_parent("./work/gone.md*입니다.", "*", &[], false), None);
    }

    #[test]
    fn a_glob_parent_can_have_spaces_but_not_a_preceding_filename() {
        for path in ["bundle/task-main.tar.gz .hidden/repositorynext/*.jpg", "My Work/images/app.rs dir/*",
            "src/main.rs:42 dir/*", "main.rs를 dir/*"] {
            assert_eq!(glob_parent(path, "", &[], false), None, "{path}");
        }
        for parent in ["My Work/images/", "My Work/Sub Dir/", "foo.v2/sub dir/"] {
            let path = format!("{parent}0*.png");
            assert_eq!(glob_parent(&path, "", &[], false), Some(parent));
            assert!(!candidates_at(&path, 0).contains(&parent));
            assert_eq!(glob_candidates(&path, 0, &[], false), [GlobCandidate::literal(0..path.len()), GlobCandidate::directory(0..parent.len())]);
        }
        let text = "see My Work/images/app.rs dir/*";
        let ranges = file_candidates(text, 4, find(text, 4), false, true);
        assert!(ranges.len() <= MAX_JOINED_CANDIDATES);
        assert!(ranges.iter().any(|r| &text[r.clone()] == "My Work/images/app.rs"));
    }

    #[test]
    fn quoted_glob_arguments_do_not_offer_inner_paths() {
        for prefix in ["open \"other\" \"", "here's \"", "open 'first' \""] {
            let text = format!("{prefix}Release 1.0 Images/0*.png\"");
            let at = text.find("Images").unwrap();
            let ranges = glob_candidates(&text, at, &[], false);
            assert_eq!(ranges, [GlobCandidate::literal(prefix.len()..text.len() - 1), GlobCandidate::directory(prefix.len()..at + "Images/".len())]);
        }
        assert!(glob_candidates("한글/0*.png", 1, &[], false).is_empty());
    }

    #[test]
    fn directory_quotes_preserve_the_break_before_an_external_wildcard() {
        for (dir, slash) in [("/tmp/My Work/images", "/"), (r"C:\My Work\images", r"\"), ("C:/My Work/images", "/")] {
            for inside in [false, true] {
                let quoted = if inside { format!("{dir}{slash}") } else { dir.to_owned() };
                let tail = if inside { "0*.png" } else if slash == "/" { "/0*.png" } else { r"\0*.png" };
                for command in ["open", "see"] {
                    let prefix = format!("{command} \"");
                    let text = format!("{prefix}{quoted}\"{tail}");
                    let range = prefix.len()..prefix.len() + quoted.len();
                    let at = range.start + 1;
                    assert_eq!(quoted_glob_range(&text, at, &[]), Some(range.clone()));
                    let expected = [
                        GlobCandidate { range: range.start..text.len(), probe: Some(format!("{quoted}{tail}")), dir_only: false },
                        GlobCandidate::directory(range),
                    ];
                    assert_eq!(glob_candidates(&text, at, &[], false), expected);
                    let wildcard = text.find('*').unwrap();
                    assert_eq!(glob_candidates(&text, wildcard, &[], false), expected[..1]);
                    let split = glob_candidates(&text, at, &[wildcard], true);
                    if command == "open" { assert_eq!(split, expected); }
                    else { assert!(split.is_empty()); }
                }
            }
        }
    }

    #[test]
    fn joined_globs_reserve_the_literal_and_parent_amid_prose() {
        for glob in ["mockups/0*", "mockups/0*.png"] {
            let prefix = "some more words before open ";
            let text = format!("{prefix}{glob} and even more after");
            for at in prefix.len()..prefix.len() + glob.len() {
                let ranges = glob_candidates(&text, at, &[prefix.len() + 4], true);
                assert!(ranges.len() <= MAX_JOINED_CANDIDATES);
                let names: Vec<_> = ranges.iter().map(|c| &text[c.range.clone()]).collect();
                let literal = names.iter().position(|&name| name == glob).expect("literal glob");
                if at < prefix.len() + "mockups/".len() {
                    let parent = names.iter().position(|&name| name == "mockups/");
                    assert!(parent.is_some_and(|i| i > literal), "{at}: {names:?}");
                } else {
                    assert!(ranges.iter().all(|c| !c.dir_only));
                }
            }
        }
    }

    #[test]
    fn spaced_paths_cover_every_character_but_never_the_discarded_text() {
        for (prefix, file, tail) in [
            ("참고 ", "/Users/flitto/Code/Games/공방의 잔광/design/plans/01-현행.md:42:7", " 확인해 보세요"),
            ("", "./공방의 잔광/한글.md#L10-L20", " 확인"),
            ("• ", "Code/Games/공방의 잔광/design/ui-style-guide.md", " (1권)"),
            ("open ", "Project C/AGENTS.md", " 확인"),
            ("주요 문서 목록 ", "Code/Games/공방의 잔광/AGENTS.md", " README.md PLAN.md STATE.md"),
            ("", "/tmp/공방의 잔광/기획(초안).md:42:7", "을 (1권)"),
            ("", "/tmp/기획 (최종).md:42:7", "을 (1권)"),
            ("", "/tmp/기획 (최종)/안내.md", " (1권)"),
            ("", r"C:\Work\Project (1)\README.md", " (1권)"),
            ("(", "기획 문서.md", ") (1권)"),
            ("점-전수진단-및-개선내역.md", "Code/Games/공방의 잔광/design/plans/01-현행.md", " (1권)"),
            ("", r"C:\Users\test\Project C\한글.md:42", " 확인"),
            ("", "C:/Users/test/Project C/한글.md:42", " 확인"),
        ] {
            let text = format!("{prefix}{file}{tail}");
            for (at, _) in text.char_indices() {
                let candidates = candidates_at(&text, at);
                assert_eq!(candidates.contains(&file), (prefix.len()..prefix.len() + file.len()).contains(&at), "{text} at {at}: {candidates:?}");
            }
        }
        for prose in ["input/output and more", "일반 문장과 입력/출력 확인"] {
            assert!(candidates_at(prose, 0).is_empty());
        }
    }

    #[test]
    fn normal_dotted_components_do_not_offer_unrelated_path_suffixes() {
        let plain = "foo.1src/links.rs";
        let at = plain.find("links").unwrap();
        assert!(!candidates_at(plain, at).contains(&"src/links.rs"));
        let recovered = file_candidates(plain, at, find(plain, at), true, false);
        assert!(recovered.iter().any(|r| &plain[r.clone()] == "src/links.rs"));
        let plain = "foo.mdSrc/links.rs";
        assert!(!candidates_at(plain, plain.find("links").unwrap()).contains(&"Src/links.rs"));
        let pasted = "점-전수진단-및-개선내역.mdCode/Games/공방의 잔광/AGENTS.md";
        assert!(candidates_at(pasted, pasted.find("Code").unwrap()).contains(&"Code/Games/공방의 잔광/AGENTS.md"));
    }

    #[test]
    fn joined_markdown_tail_keeps_both_literal_and_trimmed_spellings() {
        let path = "Code/Games/공방의 잔광/AGENTS.md";
        let literal = format!("{path}를");
        let text = format!("점.md{literal}");
        for damaged in [false, true] {
            for (i, _) in literal.char_indices() {
                let at = "점.md".len() + i;
                let ranges = file_candidates(&text, at, find(&text, at), damaged, true);
                assert!(ranges.len() <= MAX_JOINED_CANDIDATES);
                let names: Vec<_> = ranges.into_iter().map(|r| &text[r]).collect();
                let original = names.iter().position(|&name| name == literal).expect("literal filename");
                let trimmed = names.iter().position(|&name| name == path);
                if i < path.len() {
                    assert!(trimmed.is_some_and(|index| index > original), "{at}: {names:?}");
                } else {
                    assert_eq!(trimmed, None);
                }
            }
        }
        for text in ["문서.md (1권)", "문서.md (1권).", "문서.md (1권) 확인"] {
            assert_eq!(candidates_at(text, 0), ["문서.md"]);
        }
    }

    #[test]
    fn particles_follow_only_ascii_extensions_and_coordinates() {
        for (file, tail) in [
            ("PLAN.md", "을"), ("README.md", "를"), ("STATE.md", "에"), ("./한글.md", "에서."),
            ("main.gd:42", "의"), ("src/main.gd:42:7", "에서"), ("./공방의 잔광/메모.md:5-12", "을"),
            ("src/메모.md#L10-L20", "를"), ("src/메모.0123456789", "로"),
        ] {
            let raw = format!("{file}{tail}");
            let candidates = candidates_at(&raw, 0);
            assert_eq!(candidates.first(), Some(&raw.as_str()), "{raw}");
            assert!(candidates.contains(&file), "{raw}: {candidates:?}");
            assert!(!candidates_at(&raw, file.len()).contains(&file), "{raw}");
        }
        for raw in ["./한글파일명", "./한글.파일명", "./공방의 잔광/파일.12345678901을", "./main.gd:abc의"] {
            assert_eq!(before_particle(raw), None, "{raw}");
        }
        let uri = "https://example.org/doc.md를";
        assert_eq!(candidates_at(uri, 1), [uri]);
    }

    #[test]
    fn inferred_file_probes_are_bounded_and_keep_the_original_match() {
        let text = format!("{}a/b.md {}", "prefix ".repeat(50), "word.md ".repeat(50));
        let at = text.find("a/b").unwrap();
        let candidates = candidates_at(&text, at);
        assert!(candidates.len() <= MAX_FILE_CANDIDATES);
        assert!(candidates.contains(&"a/b.md"));
        for uri in ["file:///C:/Users/test/a.md", "FiLe://LOCALHOST/tmp/a.md", "file:/tmp/name"] {
            assert!(local_file_uri(uri).is_some());
        }
        for uri in ["file://server/tmp/a.md", "file://localhost.example/tmp/a.md", "cursor://host/a.md", r"C:\Users\test\a.md"] {
            assert!(local_file_uri(uri).is_none());
        }
    }

    #[test]
    fn handler_paths_use_the_resolution_snapshot_instead_of_probing_on_click() {
        let file = std::env::temp_dir().join(format!("herdr-handler-snapshot-{}.md", std::process::id()));
        let root = if cfg!(windows) { "/" } else { "" };
        let raw = format!("FiLe://LOCALHOST{root}{}", file.to_string_lossy().replace('\\', "/"));
        let active = vec![("editor".into(), rules(json!([{"kind":"file", "pattern":"."}])))];
        let missing = resolve(&raw, None, false);
        std::fs::write(&file, "").unwrap();
        assert_eq!(missing.click(&active).unwrap().handlers[0].1["path"], Value::Null);
        let existing = resolve(&raw, None, false);
        std::fs::remove_file(&file).unwrap();
        let click = existing.click(&active).unwrap();
        assert_eq!(click.handlers[0].1["path"], file.to_str().unwrap());
        assert_eq!(click.native, Some(Target::Url(raw)));
    }

    /// Ghostty's own cases (`src/config/url.zig`).
    #[test]
    fn matches_like_ghostty() {
        let cases = [
            ("hello https://example.com world", "https://example.com"),
            ("https://example.com/foo(bar) more", "https://example.com/foo(bar)"),
            ("https://example.com/foo(bar)baz more", "https://example.com/foo(bar)baz"),
            ("Link inside (https://example.com) parens", "https://example.com"),
            ("Link period https://example.com. More text.", "https://example.com"),
            ("Link trailing comma https://example.com, more text.", "https://example.com"),
            ("Link in double quotes \"https://example.com\" and more", "https://example.com"),
            ("Link in single quotes 'https://example.com' and more", "https://example.com"),
            ("some file with https://google.com https://duckduckgo.com links.", "https://google.com"),
            ("and links in it. links https://yahoo.com mailto:test@example.com ssh://1.2.3.4", "https://yahoo.com"),
            ("also match http://example.com non-secure links", "http://example.com"),
            ("match tel://+12123456789 phone numbers", "tel://+12123456789"),
            ("match with query url https://example.com?query=1&other=2 and more text.", "https://example.com?query=1&other=2"),
            (
                "url with dashes [mode 2027](https://github.com/contour-terminal/terminal-unicode-core) for better unicode support",
                "https://github.com/contour-terminal/terminal-unicode-core",
            ),
            ("dot.http://example.com", "http://example.com"),
            ("weird characters https://example.com/~user/?query=1&other=2#hash and more", "https://example.com/~user/?query=1&other=2#hash"),
            ("square brackets https://example.com/[foo] and more", "https://example.com/[foo]"),
            (
                "[13]:TooManyStatements: TempFile#assign_temp_file_to_entity has approx 7 statements [https://example.com/docs/Too-Many-Statements.md]",
                "https://example.com/docs/Too-Many-Statements.md",
            ),
            ("match ftp://example.com ftp links", "ftp://example.com"),
            ("match file://example.com file links", "file://example.com"),
            ("match ssh://example.com ssh links", "ssh://example.com"),
            ("match git://example.com git links", "git://example.com"),
            ("/tmp/test.txt http://www.google.com", "/tmp/test.txt"),
            ("match tel:+18005551234 tel links", "tel:+18005551234"),
            ("match magnet:?xt=urn:btih:1234567890 magnet links", "magnet:?xt=urn:btih:1234567890"),
            ("match ipfs://QmSomeHashValue ipfs links", "ipfs://QmSomeHashValue"),
            ("match ipns://QmSomeHashValue ipns links", "ipns://QmSomeHashValue"),
            ("match gemini://example.com gemini links", "gemini://example.com"),
            ("match gopher://example.com gopher links", "gopher://example.com"),
            ("match news:comp.infosystems.www.servers.unix news links", "news:comp.infosystems.www.servers.unix"),
            ("/Users/ghostty.user/code/example.py", "/Users/ghostty.user/code/example.py"),
            ("/Users/ghostty.user/code/../example.py", "/Users/ghostty.user/code/../example.py"),
            ("/Users/ghostty.user/code/../example.py hello world", "/Users/ghostty.user/code/../example.py"),
            ("../example.py", "../example.py"),
            ("../example.py ", "../example.py"),
            ("first time ../example.py contributor ", "../example.py"),
            ("[link](/home/user/ghostty.user/example)", "/home/user/ghostty.user/example"),
            ("Serving HTTP on :: port 8000 (http://[::]:8000/)", "http://[::]:8000/"),
            ("IPv6 address https://[2001:db8::1]:8080/path", "https://[2001:db8::1]:8080/path"),
            ("IPv6 localhost http://[::1]:3000", "http://[::1]:3000"),
            ("Complex IPv6 https://[2001:db8:85a3:8d3:1319:8a2e:370:7348]:443/", "https://[2001:db8:85a3:8d3:1319:8a2e:370:7348]:443/"),
            ("IPv6 with path https://[2001:db8::1]/path/to/resource", "https://[2001:db8::1]/path/to/resource"),
            ("IPv6 with query https://[2001:db8::1]:8080/api?param=value&other=123", "https://[2001:db8::1]:8080/api?param=value&other=123"),
            ("IPv6 compressed http://[2001:db8::]:80/", "http://[2001:db8::]:80/"),
            ("IPv6 multiple zeros http://[2001:0:0:0:0:0:0:1]", "http://[2001:0:0:0:0:0:0:1]"),
            ("IPv6 link-local https://[fe80::1234:5678:9abc]", "https://[fe80::1234:5678:9abc]"),
            ("IPv6 multicast http://[ff02::1]/stream", "http://[ff02::1]/stream"),
            ("IPv6 in markdown [link](http://[2001:db8::1]/docs)", "http://[2001:db8::1]/docs"),
            ("./spaces-end.   ", "./spaces-end."),
            ("./space middle", "./space middle"),
            ("../test folder/file.txt", "../test folder/file.txt"),
            ("/tmp/test folder/file.txt", "/tmp/test folder/file.txt"),
            ("/tmp/test  folder/file.txt", "/tmp/test"),
            ("diff --git a/src/font/shaper/harfbuzz.zig b/src/font/shaper/harfbuzz.zig", "a/src/font/shaper/harfbuzz.zig"),
            ("/tmp/foo /tmp/bar", "/tmp/foo"),
            ("/tmp/foo.txt /tmp/bar.txt", "/tmp/foo.txt"),
            ("src/config/url.zig", "src/config/url.zig"),
            ("app/folder/file.rb:1", "app/folder/file.rb:1"),
            ("modified:   src/config/url.zig", "src/config/url.zig"),
            ("lib/ghostty/terminal.zig:42:10", "lib/ghostty/terminal.zig:42:10"),
            ("some-pkg/src/file.txt more text", "some-pkg/src/file.txt"),
            ("src/foo.c,baz.txt", "src/foo.c"),
            ("~/foo/bar.txt", "~/foo/bar.txt"),
            ("open ~/Documents/notes.md please", "~/Documents/notes.md"),
            ("~/.config/ghostty/config", "~/.config/ghostty/config"),
            ("directory: ~/src/ghostty-org/ghostty", "~/src/ghostty-org/ghostty"),
            ("$HOME/src/config/url.zig", "$HOME/src/config/url.zig"),
            ("space dir: $PWD/src/ghostty/main.zig", "$PWD/src/ghostty/main.zig"),
            ("foo/$BAR/baz", "foo/$BAR/baz"),
            (".foo/bar/$VAR", ".foo/bar/$VAR"),
            (".config/ghostty/config", ".config/ghostty/config"),
            ("loaded from .local/share/ghostty/state.db now", ".local/share/ghostty/state.db"),
            ("../some/where", "../some/where"),
            ("  - shared/src/foo/SomeItem.m:12, shared/src/", "shared/src/foo/SomeItem.m:12"),
            ("foo.local/share", "foo.local/share"),
            ("2024/report.txt", "2024/report.txt"),
            ("./foo bar,baz", "./foo bar"),
            ("/tmp/foo bar,baz", "/tmp/foo bar"),
            ("./.config/ghostty: Needs upstream (main)", "./.config/ghostty"),
            ("./Downloads: Operation not permitted", "./Downloads"),
        ];
        for (input, expect) in cases {
            assert_eq!(first(input), Some(expect), "{input:?}");
        }
        for input in ["input/output", "foo/bar", "$10/bar", "$10/$20", "$10/bar.txt", "foo/bar,baz.txt", "foo$BAR/baz.txt", "foo~/bar.txt", "// foo bar", "//foo"] {
            assert_eq!(first(input), None, "{input:?}");
        }
    }

    #[test]
    fn query_links_keep_their_full_target() {
        for url in ["https://example.com/?a=1&b=2", "https://localhost:17480/login?t=abc%3D%3D", "file:///C:/Windows/System32/winver.exe"] {
            let text = format!("Dashboard: {url}");
            let range = find(&text, text.find(url).unwrap()).unwrap();
            assert_eq!(&text[range.clone()], url);
            // winver.exe exists on Windows, where it opens as the file.
            let expected = match url.strip_prefix("file:///") {
                Some(path) if cfg!(windows) => Target::File(path.replace('/', "\\").into()),
                _ => Target::Url(url.into()),
            };
            assert_eq!(native_target(&text[range], None), Some(expected));
        }
    }

    #[test]
    fn editor_remote_links_keep_their_whole_uri() {
        for url in [
            "cursor://vscode-remote/ssh-remote+dev_host/data/1/user/my_project",
            "vscode://vscode-remote/ssh-remote+dev_host/data/1/user/my_project",
        ] {
            let text = format!("Open {url} to continue.");
            let at = text.find(url).unwrap();
            let range = find(&text, at).unwrap();
            assert_eq!(&text[range.clone()], url);
            assert_eq!(native_target(&text[range], None), Some(Target::Url(url.into())));
        }
    }

    #[test]
    fn finds_the_link_under_the_pointer() {
        let text = "see https://a.com and /tmp/x.txt.";
        assert_eq!(find(text, 0), None);
        assert_eq!(find(text, 4).map(|r| &text[r]), Some("https://a.com"));
        assert_eq!(find(text, 16).map(|r| &text[r]), Some("https://a.com"));
        assert_eq!(find(text, 17), None);
        assert_eq!(find(text, 25).map(|r| &text[r]), Some("/tmp/x.txt."));
    }

    #[test]
    fn extracts_address_words_at_the_pointer() {
        for (text, expected) in [
            ("<t1hg>", "t1hg"),
            ("[\"macbook/t2w\"]", "macbook/t2w"),
            ("terminal=t1hg,", "t1hg"),
            ("'my-machine_2/t2w'.", "my-machine_2/t2w"),
            ("before t1hg after", "t1hg"),
            ("é t1hg", "t1hg"),
            ("<build.box/t1>.", "build.box/t1"),
            ("1.2.3.4/t1", "1.2.3.4/t1"),
            ("...t1hg.", "t1hg"),
        ] {
            let at = text.find(expected).unwrap();
            for (i, _) in expected.char_indices() {
                assert_eq!(word(text, at + i).map(|r| &text[r]), Some(expected), "{text}");
            }
        }
        for (text, at) in [("<t1>", 0), ("t1 ", 2), ("", 0), ("t1", 2), ("é", 1)] {
            assert_eq!(word(text, at), None);
        }
    }

    #[test]
    fn matches_only_live_addresses_relative_to_the_source_machine() {
        let live = ["t1", "t2", "macbook/t1", "macbook/t2w", "my-machine_2/t3", "build.box/t1", "box/t1"];
        for (word, source, expected) in [
            ("t1", "t2", Some("t1")),
            ("t1", "macbook/t2w", Some("macbook/t1")),
            ("t1", "build.box/t2", Some("build.box/t1")),
            ("t2", "macbook/t1", None),
            ("macbook/t2w", "t1", Some("macbook/t2w")),
            ("my-machine_2/t3", "macbook/t1", Some("my-machine_2/t3")),
            ("t99", "t1", None),
            ("Build", "t1", None),
            ("t", "t1", None),
            ("other/t1", "t1", None),
            ("macbook/t1/extra", "t1", None),
        ] {
            assert_eq!(terminal_address(word, source, live), expected.map(str::to_owned), "{word} in {source}");
        }
    }

    #[test]
    fn dotted_machines_never_match_a_different_suffix_machine() {
        let text = "<build.box/t1>.";
        let range = word(text, text.find("t1").unwrap()).unwrap();
        assert_eq!(&text[range.clone()], "build.box/t1");
        assert_eq!(terminal_address(&text[range.clone()], "t2", ["box/t1"]), None);
        assert_eq!(terminal_address(&text[range], "t2", ["box/t1", "build.box/t1"]), Some("build.box/t1".into()));
    }

    #[test]
    fn files_resolve_only_when_they_exist() {
        let dir = std::env::temp_dir().join(format!("herdr-links-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/main.rs"), "").unwrap();
        let file = Target::File(dir.join("src/main.rs"));
        assert_eq!(native_target("src/main.rs", Some(&dir)), Some(file.clone()));
        assert_eq!(native_target("src/main.rs:42:7", Some(&dir)), Some(file.clone()));
        assert_eq!(native_target("src/main.rs.", Some(&dir)), Some(file.clone()));
        assert_eq!(native_target("src/.", Some(&dir)), Some(Target::File(dir.join("src/."))));
        assert_eq!(native_target("src/..", Some(&dir)), Some(Target::File(dir.join("src/.."))));
        assert_eq!(native_target("$PWD/src/main.rs", Some(&dir)), Some(file.clone()));
        assert_eq!(native_target(dir.join("src/main.rs").to_str().unwrap(), None), Some(file));
        assert_eq!(native_target("src/gone.rs", Some(&dir)), None);
        assert_eq!(native_target("src/main.rs", None), None);
        assert_eq!(native_target("https://a.com/x", None), Some(Target::Url("https://a.com/x".into())));
        #[cfg(unix)]
        {
            let dotted = dir.join("src/main.rs.");
            std::fs::write(&dotted, "").unwrap();
            assert_eq!(native_target("src/main.rs.", Some(&dir)), Some(Target::File(dotted)));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn file_urls_open_as_the_file_they_name() {
        let dir = std::env::temp_dir().join(format!("herdr-file-urls-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("测试 #1.txt");
        std::fs::write(&path, "").unwrap();
        // As programs write them: every byte outside the unreserved set encoded.
        let slashed = path.to_str().unwrap().replace('\\', "/");
        let encoded: String = slashed
            .bytes()
            .map(|b| if b.is_ascii_alphanumeric() || b"/-._~:".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") })
            .collect();
        let root = if cfg!(windows) { "/" } else { "" };
        let file = Some(Target::File(path.clone()));
        assert_eq!(native_target(&format!("file://{root}{encoded}"), None), file);
        assert_eq!(native_target(&format!("file://localhost{root}{encoded}"), None), file);
        assert_eq!(native_target(&format!("file://{root}{}", slashed.replace('#', "%23")), None), file);
        for url in [
            format!("file://{root}{encoded}.gone"),
            format!("file://{root}{encoded}%ZZ"),
            format!("file://{root}{encoded}%23L5"),
            format!("file://{root}{encoded}%3A5-12"),
            format!("file://{root}{encoded}:5%2D12"),
            format!("file://box{root}{encoded}"),
        ] {
            assert_eq!(native_target(&url, None), Some(Target::Url(url.clone())), "{url}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
