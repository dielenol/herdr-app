//! The interface language. Every text run a mod draws goes through
//! `translate` (the hook in gpui-shell, installed by `install`), so the shipped
//! mods stay written in English and a language is just a table:
//! `defaults/i18n/<code>.json` with `exact` strings and `patterns` where `{}`
//! stands for a piece that varies (a name, a count). The native menu bar
//! uses the `native_menu` strings so labels can follow macOS terminology.
//!
//! English is the default and the fallback: a string with no entry is drawn as
//! written.

use smallvec::SmallVec;
use std::collections::HashMap;
use std::sync::{OnceLock, RwLock};

/// The languages the settings offer: (code in settings.json, name in its own language).
pub const LANGUAGES: &[(&str, &str)] = &[("en", "English"), ("zh-CN", "简体中文"), ("ko", "한국어")];

const ZH_CN: &str = include_str!("../defaults/i18n/zh-CN.json");
const KO: &str = include_str!("../defaults/i18n/ko.json");

static CURRENT: RwLock<&'static str> = RwLock::new("en");

#[derive(Clone)]
struct Pattern {
    /// The literal pieces around the `{}`s, in order (one more than there are holes).
    parts: Vec<String>,
    to: String,
    /// The patterns whose argument comes from a fixed UI vocabulary.
    translate_piece: bool,
}

struct Table {
    exact: HashMap<String, String>,
    #[cfg(any(target_os = "macos", test))]
    native_menu: HashMap<String, String>,
    /// Keys in lowercase, for text a mod upper-cased (section headings).
    folded: HashMap<String, String>,
    /// Directions and sort choices inserted by the app.
    pieces: HashMap<String, String>,
    patterns: Vec<Pattern>,
    /// Still eligible when the input contains no ASCII letters, in specificity order.
    without_ascii_letters: Vec<Pattern>,
}

fn load(json: &str) -> Table {
    let v: serde_json::Value = serde_json::from_str(json).expect("defaults/i18n table is valid JSON");
    let strings = |key: &str| -> Vec<(String, String)> {
        v.get(key)
            .and_then(|m| m.as_object())
            .map(|m| m.iter().filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_owned()))).collect())
            .unwrap_or_default()
    };
    let exact: HashMap<String, String> = strings("exact").into_iter().collect();
    let folded = exact.iter().map(|(k, v)| (k.to_lowercase(), v.clone())).collect();
    let mut patterns: Vec<Pattern> = strings("patterns")
        .into_iter()
        .map(|(from, to)| Pattern {
            parts: from.split("{}").map(str::to_owned).collect(),
            to,
            translate_piece: matches!(from.as_str(), "Focus pane {}" | "Swap pane {}" | "pane go {}" | "pane swap {}" | "Sort agents: {}"),
        })
        .collect();
    // The most specific first: more literal text wins.
    patterns.sort_by_key(|p| std::cmp::Reverse(p.parts.iter().map(String::len).sum::<usize>()));
    let without_ascii_letters = patterns.iter()
        .filter(|p| !p.parts.iter().any(|part| part.bytes().any(|b| b.is_ascii_alphabetic())))
        .cloned()
        .collect();
    let pieces = strings("pieces").into_iter().collect();
    Table {
        exact,
        #[cfg(any(target_os = "macos", test))]
        native_menu: strings("native_menu").into_iter().collect(),
        folded,
        pieces,
        patterns,
        without_ascii_letters,
    }
}

fn table_for(code: &str) -> Option<&'static Table> {
    static ZH: OnceLock<Table> = OnceLock::new();
    static KO_TABLE: OnceLock<Table> = OnceLock::new();
    match code {
        "zh-CN" => Some(ZH.get_or_init(|| load(ZH_CN))),
        "ko" => Some(KO_TABLE.get_or_init(|| load(KO))),
        _ => None,
    }
}

/// A language code the app knows, else English.
pub fn normalize(code: &str) -> &'static str {
    LANGUAGES.iter().map(|(c, _)| *c).find(|c| c.eq_ignore_ascii_case(code)).unwrap_or("en")
}

pub fn set_language(code: &str) {
    *CURRENT.write().unwrap() = normalize(code);
}

/// Translates a fixed menu label using the selected language.
#[cfg(any(target_os = "macos", test))]
pub fn native_menu_label<'a>(language: &str, label: &'a str) -> &'a str {
    table_for(language).and_then(|table| table.native_menu.get(label)).map_or(label, String::as_str)
}

/// Puts the translator where mods' text goes through it.
pub fn install() {
    herdr_shell::set_text_translator(translate);
}

/// `pattern` against `text`: what each `{}` stood for, in order.
fn capture<'a>(parts: &[String], text: &'a str) -> Option<SmallVec<[&'a str; 2]>> {
    let (first, rest) = parts.split_first()?;
    let (last, inner) = rest.split_last()?;
    let mut at = text.strip_prefix(first.as_str())?.strip_suffix(last.as_str())?;
    let mut out = SmallVec::new();
    for part in inner {
        let (value, tail) = at.split_once(part.as_str())?;
        out.push(value);
        at = tail;
    }
    out.push(at);
    Some(out)
}

fn lookup(t: &Table, text: &str) -> Option<String> {
    if let Some(s) = t.exact.get(text) {
        return Some(s.clone());
    }
    if text.chars().any(char::is_uppercase) && !text.chars().any(char::is_lowercase)
        && let Some(s) = t.folded.get(&text.to_lowercase())
    {
        return Some(s.clone());
    }
    let patterns = if text.bytes().any(|b| b.is_ascii_alphabetic()) { &t.patterns } else { &t.without_ascii_letters };
    for p in patterns {
        if let Some(found) = capture(&p.parts, text) {
            let mut out = String::new();
            let mut it = found.into_iter();
            for (i, piece) in p.to.split("{}").enumerate() {
                if i > 0 {
                    let v = it.next().unwrap_or("");
                    // Captures normally contain user data, such as names and paths.
                    let value = if p.translate_piece {
                        t.pieces.get(v).map(String::as_str).unwrap_or(v)
                    } else {
                        v
                    };
                    out.push_str(value);
                }
                out.push_str(piece);
            }
            return Some(out);
        }
    }
    None
}

/// What to draw for `text` in the chosen language: `None` keeps it as written.
pub fn translate(text: &str) -> Option<String> {
    let code = *CURRENT.read().unwrap();
    let table = table_for(code)?;
    // Keep the padding a mod put around a phrase.
    let core = text.trim();
    if core.is_empty() {
        return None;
    }
    let translated = lookup(table, core)?;
    let lead = &text[..text.len() - text.trim_start().len()];
    let trail = &text[text.trim_end().len()..];
    Some(format!("{lead}{translated}{trail}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zh(s: &str) -> Option<String> {
        lookup(table_for("zh-CN").unwrap(), s)
    }

    #[test]
    fn exact_and_upper_cased_text_translate() {
        assert_eq!(zh("Look").as_deref(), Some("外观"));
        assert_eq!(zh("LOOK").as_deref(), Some("外观"));
        assert_eq!(zh("no such text anywhere"), None);
    }

    #[test]
    fn patterns_fill_their_holes() {
        let t = load(r#"{"patterns": {"Remove {}? Its terminals keep running there.": "移除 {}?", "{} agents": "{} 个 Agent", "{}/{} checkouts": "{}/{}"}}"#);
        assert_eq!(lookup(&t, "Remove vps? Its terminals keep running there.").as_deref(), Some("移除 vps?"));
        assert_eq!(lookup(&t, "3 agents").as_deref(), Some("3 个 Agent"));
        assert_eq!(lookup(&t, "1/5 checkouts").as_deref(), Some("1/5"));
        assert_eq!(lookup(&t, "agents"), None);
    }

    #[test]
    fn uncased_text_skips_english_patterns_but_keeps_literal_matches() {
        let ko = table_for("ko").unwrap();
        for text in ["한글만", "1234", "… 42% ✨", "한글 2/3", "미등록 TXT"] {
            assert_eq!(lookup(ko, text), None);
        }
        let t = load(r#"{"exact":{"한글":"일치","한글 Mix":"혼합"},"patterns":{"{}개":"수량 {}","{}/{}개":"분수 {} of {}","{} agents":"에이전트 {}","{} agents {}개":"영문 {} {}"}}"#);
        assert_eq!(t.without_ascii_letters.len(), 2);
        assert_eq!(lookup(&t, "한글").as_deref(), Some("일치"));
        assert_eq!(lookup(&t, "한글 MIX").as_deref(), Some("혼합"));
        assert_eq!(lookup(&t, "한글 MiX"), None);
        assert_eq!(lookup(&t, "두개").as_deref(), Some("수량 두"));
        assert_eq!(lookup(&t, "3/4개").as_deref(), Some("분수 3 of 4"));
        assert_eq!(lookup(&t, "A개").as_deref(), Some("수량 A"));
        assert_eq!(lookup(&t, "팀 agents 3개").as_deref(), Some("영문 팀 3"));
        assert_eq!(lookup(&t, "한글 agents").as_deref(), Some("에이전트 한글"));
    }

    #[test]
    fn other_languages_fall_back_to_english() {
        assert_eq!(normalize("fr"), "en");
        assert_eq!(normalize("zh-cn"), "zh-CN");
    }

    #[test]
    fn the_shipped_table_loads() {
        let t = table_for("zh-CN").unwrap();
        assert!(!t.exact.is_empty());
    }

    #[test]
    fn korean_table_loads_and_translates() {
        let t = table_for("ko").unwrap();
        assert!(!t.exact.is_empty());
        assert_eq!(normalize("KO"), "ko");
        assert_eq!(lookup(t, "Try again").as_deref(), Some("다시 시도"));
        assert_eq!(lookup(t, "3 agents").as_deref(), Some("에이전트 3개"));
    }

    #[test]
    fn scrollback_hints_show_the_layout_limit_in_each_translation() {
        let hint = "This layout uses 500 lines. Your setting applies to layouts without a limit of their own.";
        assert_eq!(lookup(table_for("ko").unwrap(), hint).as_deref(), Some("이 레이아웃은 500줄로 고정됩니다.\n줄 수를 정하지 않은 레이아웃은 개인 설정을 따릅니다."));
        assert_eq!(zh(hint).as_deref(), Some("当前布局固定为 500 行。个人设置仅适用于未指定回滚行数的布局。"));
    }

    #[test]
    fn korean_keeps_spacing_and_reads_naturally() {
        let t = table_for("ko").unwrap();
        assert_eq!(lookup(t, "Up to date. Checked at 03:00.").as_deref(), Some("최신 버전입니다. 03:00에 확인됨."));
        // The `{}` in the status bar is a key, not a count.
        assert_eq!(lookup(t, "Ctrl+Shift+P  commands").as_deref(), Some("Ctrl+Shift+P  명령"));
        // The plural `s` piece disappears in Korean.
        assert_eq!(lookup(t, "earlier: 3 quiet spaces ▾").as_deref(), Some("이전: 조용한 스페이스 3개 ▾"));
        assert_eq!(lookup(t, "earlier: 1 quiet space ▾").as_deref(), Some("이전: 조용한 스페이스 1개 ▾"));
        assert_eq!(lookup(t, "Idle").as_deref(), Some("대기 중"));
        assert_eq!(lookup(t, "pane go left").as_deref(), Some("왼쪽 패널로 이동"));
    }

    #[test]
    fn substitutions_preserve_user_content() {
        let t = table_for("ko").unwrap();
        assert_eq!(lookup(t, "Renamed Files to left.").as_deref(), Some("Files의 이름을 left(으)로 변경했습니다."));
        assert_eq!(lookup(t, "Commit failed: No matches").as_deref(), Some("커밋 실패: No matches"));
        assert_eq!(lookup(t, "Sort agents: Priority").as_deref(), Some("에이전트 정렬: 우선순위"));
    }
}
