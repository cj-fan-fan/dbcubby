//! UI language (1.10.0): Chinese or English, for every text the backend shows people —
//! errors, risk notes, confirmation texts, production warnings, the agent approval window,
//! notifications, the native menu and the AI's instructions.
//!
//! - Texts live in [`msg`]: one table per area, each entry holds both languages side by side
//!   (`NAME: "中文 {x}", "English {x}";`), so an entry cannot exist in one language only;
//!   a unit test checks that both have the same `{placeholders}`.
//! - [`tr!`](crate::tr) picks the current language and fills the placeholders:
//!   `tr!(CONN_FAILED)`, `tr!(ROWS_AFFECTED, count = n)`, `tr!(ABOUT_APP, name)`.
//!   [`trs!`](crate::trs) gives the `&'static str` of an entry without placeholders.
//! - The language is a process-wide setting: read from `settings.json` at launch (before the
//!   menu is built), changed by `set_language`. Tests keep Chinese unless they switch with
//!   [`with_lang`] (per thread).
//! - Not translated, on purpose: what agents get through MCP (tool descriptions, errors —
//!   they stay as they were), what users wrote, and saved data formats. An MCP call runs in
//!   [`agent`] (Chinese for everything made while it runs, across `.await`s, including in
//!   tasks started with [`spawn`] / [`spawn_blocking`]); the parts of it the owner reads (the
//!   approval window) run in [`owner`] (the UI language again).
//!
//! docs/development.md「怎么加一条界面文字」 has the steps.

use std::cell::{Cell, RefCell};
use std::fmt::Display;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

pub mod msg;

/// A language the UI is shown in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Lang {
    Zh,
    En,
}

/// The setting: follow macOS, or a fixed language.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LangPref {
    #[default]
    System,
    Zh,
    En,
}

/// One text in both languages. `key` is the constant's name (for tests and logs only).
#[derive(Debug)]
pub struct Msg {
    pub key: &'static str,
    pub zh: &'static str,
    pub en: &'static str,
}

static LANG: AtomicU8 = AtomicU8::new(0);

thread_local! {
    static OVERRIDE: Cell<Option<Lang>> = const { Cell::new(None) };
    /// [`RECORD`] on a blocking thread started by [`spawn_blocking`].
    static RECORD_HERE: RefCell<Option<Record>> = const { RefCell::new(None) };
}

tokio::task_local! {
    /// The language of the task: `Some(Zh)` while an MCP call runs, `None` for the UI language.
    static SCOPE: Option<Lang>;
    /// Texts made in Chinese while an MCP call runs (see [`agent_recorded`]).
    static RECORD: Record;
}

/// A text made from an entry: which entry, and the arguments as they were filled in. With
/// it, a text made in Chinese for an agent can be shown to the owner in the UI language
/// later ([`shown`]), the agent activity panel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Made {
    pub key: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<(String, String)>,
}

impl Made {
    /// The entry `m` filled with `args` (for texts made outside [`agent_recorded`]).
    pub fn of(m: &Msg, args: &[(&str, &dyn Display)]) -> Self {
        Made {
            key: m.key.to_owned(),
            args: args
                .iter()
                .map(|(k, v)| ((*k).to_owned(), v.to_string()))
                .collect(),
        }
    }
}

type Record = Arc<Mutex<Vec<Made>>>;

/// At most this many texts are kept per call.
const RECORD_MAX: usize = 200;

fn recorder() -> Option<Record> {
    RECORD
        .try_with(Arc::clone)
        .ok()
        .or_else(|| RECORD_HERE.with(|r| r.borrow().clone()))
}

fn record(m: &Msg, args: &[(&str, &dyn Display)]) {
    let Some(rec) = recorder() else { return };
    let made = Made::of(m, args);
    let mut list = rec.lock().unwrap_or_else(|p| p.into_inner());
    if list.len() < RECORD_MAX && !list.contains(&made) {
        list.push(made);
    }
}

/// The task's language, if it has one (see [`agent`]).
fn scoped() -> Option<Lang> {
    SCOPE.try_with(|s| *s).ok().flatten()
}

/// Runs `f` with every text made in it (also after `.await`s) in Chinese: what an MCP call
/// sends agents stays as it was in 1.9.0, whatever the UI language.
pub fn agent<F: std::future::Future>(f: F) -> impl std::future::Future<Output = F::Output> {
    SCOPE.scope(Some(Lang::Zh), f)
}

/// [`agent`], and the texts made in it (see [`Made`]).
pub async fn agent_recorded<F: std::future::Future>(f: F) -> (F::Output, Vec<Made>) {
    let rec: Record = Arc::default();
    let out = RECORD.scope(rec.clone(), agent(f)).await;
    let made = std::mem::take(&mut *rec.lock().unwrap_or_else(|p| p.into_inner()));
    (out, made)
}

/// Inside [`agent`]: runs `f` in the UI language again (texts the owner reads, such as the
/// approval window).
pub fn owner<F: std::future::Future>(f: F) -> impl std::future::Future<Output = F::Output> {
    SCOPE.scope(None, f)
}

/// `tokio::spawn` that keeps the task's language (see [`agent`]).
pub fn spawn<F>(f: F) -> tokio::task::JoinHandle<F::Output>
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    // The one place tasks start: it hands the scope on.
    #[allow(clippy::disallowed_methods)]
    match recorder() {
        Some(rec) => tokio::spawn(SCOPE.scope(scoped(), RECORD.scope(rec, f))),
        None => tokio::spawn(SCOPE.scope(scoped(), f)),
    }
}

/// `tokio::task::spawn_blocking` that keeps the task's language (see [`agent`]).
pub fn spawn_blocking<F, R>(f: F) -> tokio::task::JoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    let lang = scoped();
    let rec = recorder();
    // The one place blocking tasks start: it hands the scope on.
    #[allow(clippy::disallowed_methods)]
    tokio::task::spawn_blocking(move || {
        let prev = RECORD_HERE.with(|r| r.replace(rec));
        let out = match lang {
            Some(l) => with_lang(l, f),
            None => f(),
        };
        RECORD_HERE.with(|r| *r.borrow_mut() = prev);
        out
    })
}

/// The UI language (what [`set`] chose), whatever the thread or task says.
pub fn ui() -> Lang {
    match LANG.load(Ordering::Relaxed) {
        1 => Lang::En,
        _ => Lang::Zh,
    }
}

/// Runs `f` (no `.await` in it) in the UI language: owner-facing text made inside [`agent`].
pub fn for_owner<T>(f: impl FnOnce() -> T) -> T {
    with_lang(ui(), f)
}

/// The language texts are made in now: [`with_lang`] on this thread, else the task's
/// ([`agent`]), else the UI language.
pub fn current() -> Lang {
    if let Some(l) = OVERRIDE.with(Cell::get) {
        return l;
    }
    if let Some(l) = scoped() {
        return l;
    }
    ui()
}

/// Switches the whole process (the app at launch and in `set_language`).
pub fn set(lang: Lang) {
    LANG.store(
        match lang {
            Lang::Zh => 0,
            Lang::En => 1,
        },
        Ordering::Relaxed,
    );
}

/// Runs `f` with `lang` on this thread only: tests, and agent-facing text that stays Chinese
/// whatever the UI language (`f` must not await).
pub fn with_lang<T>(lang: Lang, f: impl FnOnce() -> T) -> T {
    let prev = OVERRIDE.with(|o| o.replace(Some(lang)));
    let out = f();
    OVERRIDE.with(|o| o.set(prev));
    out
}

/// The entry's text for this system: Windows has its own wording for some ([`msg::win`]).
fn pick(m: &Msg, lang: Lang) -> &'static str {
    let own = if crate::platform::WINDOWS { msg::windows_text(m.key) } else { None };
    let (zh, en) = own.map_or((m.zh, m.en), |w| (w.zh, w.en));
    match lang {
        Lang::Zh => zh,
        Lang::En => en,
    }
}

/// Two sentences as one text: nothing after a full-width stop (`。`, `！`, `？`, `；`, `：`), one
/// space otherwise. Chinese never puts a space after `。`.
pub fn join_sentences(a: &str, b: &str) -> String {
    if a.is_empty() || b.is_empty() {
        return format!("{a}{b}");
    }
    // Full-width 。！？；：，、 and closing ）」』, and …
    let wide = a.ends_with([
        '\u{3002}', '\u{FF01}', '\u{FF1F}', '\u{FF1B}', '\u{FF1A}', '\u{FF0C}', '\u{3001}',
        '\u{FF09}', '\u{300D}', '\u{300F}', '\u{2026}',
    ]);
    if wide {
        format!("{a}{b}")
    } else {
        format!("{a} {b}")
    }
}

/// `text` ending a sentence: `stop` (the current language's full stop) added unless it ends one
/// already, as a server's answer often does (`.`, `!`, `?`, or `。`, `！`, `？`).
pub fn as_sentence(text: String, stop: &str) -> String {
    if text.trim_end().ends_with(['.', '!', '?', '\u{3002}', '\u{FF01}', '\u{FF1F}']) {
        text
    } else {
        text + stop
    }
}

/// The entry's text in the current language.
pub fn text(m: &Msg) -> &'static str {
    let lang = current();
    if lang == Lang::Zh {
        record(m, &[]);
    }
    pick(m, lang)
}

/// The entry's text with `{name}` placeholders filled in (see [`format`]).
pub fn fill(m: &Msg, args: &[(&str, &dyn Display)]) -> String {
    let lang = current();
    if lang == Lang::Zh {
        record(m, args);
    }
    format(pick(m, lang), args)
}

/// An agent-facing entry ([`msg::agent_mcp`]): always the Chinese text, as MCP has sent it
/// since 1.9.0, whatever the language of the moment; recorded for the activity panel.
pub fn agent_text(m: &Msg) -> &'static str {
    record(m, &[]);
    pick(m, Lang::Zh)
}

/// [`agent_text`] with the placeholders filled in.
pub fn agent_fill(m: &Msg, args: &[(&str, &dyn Display)]) -> String {
    record(m, args);
    format(pick(m, Lang::Zh), args)
}

/// `message`, made in Chinese for an agent from the entries in `made`, in `lang`: each
/// part that one of them made is put in `lang`, the rest (names, values, the database's own
/// words) stays as it is.
pub fn shown(message: &str, made: &[Made], lang: Lang) -> String {
    if lang == Lang::Zh || made.is_empty() {
        return message.to_owned();
    }
    let parts: Vec<(&Msg, &Made, String)> = made
        .iter()
        .filter_map(|m| {
            let e = msg::by_key(&m.key)?;
            Some((e, m, format(pick(e, Lang::Zh), &args_of(m))))
        })
        .collect();
    translate(message, &parts, lang, 0)
}

/// The entries of `made` whose text is part of `message` (what [`shown`] needs to show it).
pub fn used_in(message: &str, made: Vec<Made>) -> Vec<Made> {
    made.into_iter()
        .filter(|m| {
            msg::by_key(&m.key).is_some_and(|e| {
                let zh = format(pick(e, Lang::Zh), &args_of(m));
                !zh.is_empty() && message.contains(&zh)
            })
        })
        .collect()
}

fn args_of(m: &Made) -> Vec<(&str, &dyn Display)> {
    m.args
        .iter()
        .map(|(k, v)| (k.as_str(), v as &dyn Display))
        .collect()
}

fn translate(text: &str, parts: &[(&Msg, &Made, String)], lang: Lang, depth: u8) -> String {
    if depth > 6 || !text.chars().any(is_cjk) {
        return text.to_owned();
    }
    // The whole text is one entry: fill it in `lang`, with the arguments put in `lang` too.
    if let Some((e, m, _)) = parts.iter().find(|(_, _, zh)| zh == text) {
        let args: Vec<(String, String)> = m
            .args
            .iter()
            .map(|(k, v)| (k.clone(), translate(v, parts, lang, depth + 1)))
            .collect();
        let refs: Vec<(&str, &dyn Display)> = args
            .iter()
            .map(|(k, v)| (k.as_str(), v as &dyn Display))
            .collect();
        return format(pick(e, lang), &refs);
    }
    // Pieces of it: the longest made text found in it first.
    let mut best: Option<(usize, &str)> = None;
    for (_, _, zh) in parts {
        if zh.chars().count() < 2 || !zh.chars().any(is_cjk) {
            continue;
        }
        if let Some(at) = text.find(zh.as_str()) {
            if best.is_none_or(|(_, b)| zh.len() > b.len()) {
                best = Some((at, zh.as_str()));
            }
        }
    }
    match best {
        Some((at, zh)) => format!(
            "{}{}{}",
            translate(&text[..at], parts, lang, depth + 1),
            translate(zh, parts, lang, depth + 1),
            translate(&text[at + zh.len()..], parts, lang, depth + 1)
        ),
        None => text.to_owned(),
    }
}

/// CJK punctuation, ideographs and full-width forms: text that came from a Chinese entry.
fn is_cjk(c: char) -> bool {
    matches!(c as u32, 0x3000..=0x303f | 0x4e00..=0x9fff | 0xff00..=0xffef)
}

/// Fills `{name}` with the argument's text and `{name, plural, one {…} other {…}}` with the
/// branch for the number (`#` in it is the number). Other braces stay as they are.
pub fn format(pattern: &str, args: &[(&str, &dyn Display)]) -> String {
    let mut out = String::with_capacity(pattern.len() + 16);
    let mut rest = pattern;
    while let Some(at) = rest.find(['{', '}']) {
        out.push_str(&rest[..at]);
        // `{{` and `}}` are a literal brace.
        if rest[at..].starts_with("{{") || rest[at..].starts_with("}}") {
            out.push_str(&rest[at..at + 1]);
            rest = &rest[at + 2..];
            continue;
        }
        if rest[at..].starts_with('}') {
            out.push('}');
            rest = &rest[at + 1..];
            continue;
        }
        let open = at;
        let after = &rest[open + 1..];
        let name_len = after
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(after.len());
        let name = &after[..name_len];
        let arg = (!name.is_empty())
            .then(|| args.iter().find(|(k, _)| *k == name))
            .flatten();
        match (arg, after[name_len..].chars().next()) {
            (Some((_, v)), Some('}')) => {
                out.push_str(&v.to_string());
                rest = &after[name_len + 1..];
            }
            (Some((_, v)), Some(',')) => match plural(&after[name_len..], &v.to_string()) {
                Some((text, used)) => {
                    out.push_str(&text);
                    rest = &after[name_len + used..];
                }
                None => {
                    out.push('{');
                    rest = after;
                }
            },
            _ => {
                out.push('{');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// `, plural, one {…} other {…}}` → the chosen branch and the bytes used (up to and with the
/// closing brace).
fn plural(s: &str, value: &str) -> Option<(String, usize)> {
    let body = s.strip_prefix(',')?.trim_start();
    let body = body
        .strip_prefix("plural")?
        .trim_start()
        .strip_prefix(',')?;
    let skipped = s.len() - body.len();
    let n: f64 = value.replace([',', ' '], "").parse().unwrap_or(f64::NAN);
    let mut i = 0;
    let bytes = body.as_bytes();
    let (mut one, mut other) = (None, None);
    loop {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b'}' {
            break;
        }
        let start = i;
        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'=') {
            i += 1;
        }
        let sel = &body[start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'{' {
            return None;
        }
        let (mut depth, from) = (1, i + 1);
        i += 1;
        while i < bytes.len() && depth > 0 {
            match bytes[i] {
                b'{' => depth += 1,
                b'}' => depth -= 1,
                _ => {}
            }
            i += 1;
        }
        if depth != 0 {
            return None;
        }
        let text = &body[from..i - 1];
        match sel {
            "one" | "=1" => one = Some(text),
            _ => other = Some(text),
        }
    }
    let chosen = if n == 1.0 {
        one.or(other)
    } else {
        other.or(one)
    }?;
    Some((chosen.replace('#', value), skipped + i + 1))
}

/// The language for a setting: a fixed one, or macOS's first preferred language (any
/// Chinese → Chinese, anything else → English).
pub fn resolve(pref: LangPref) -> Lang {
    match pref {
        LangPref::Zh => Lang::Zh,
        LangPref::En => Lang::En,
        LangPref::System => from_preferred(&system_languages()),
    }
}

/// `zh-Hans-CN`, `zh-TW`, `zh_HK`… → Chinese; anything else (or nothing) → English.
pub fn from_preferred(langs: &[String]) -> Lang {
    match langs.first() {
        Some(l) => {
            let l = l.to_ascii_lowercase();
            if l == "zh" || l.starts_with("zh-") || l.starts_with("zh_") {
                Lang::Zh
            } else {
                Lang::En
            }
        }
        None => Lang::En,
    }
}

/// macOS's preferred languages (System Settings › General › Language & Region), read from
/// the global domain: the app's own `AppleLanguages` (set for the system panels, see
/// [`apply_to_appkit`]) must not count.
pub fn system_languages() -> Vec<String> {
    crate::platform::system_languages()
}

/// The open / save panels, alerts and text-field menus come from AppKit, which picks its
/// language when the app starts: the app's `AppleLanguages` default is set to the chosen
/// language (removed for "follow macOS"). Takes effect at the next launch when changed while
/// running.
pub fn apply_to_appkit(pref: LangPref) {
    crate::platform::set_panel_language(match pref {
        LangPref::System => None,
        LangPref::Zh => Some("zh-Hans"),
        LangPref::En => Some("en"),
    });
}

/// At launch, before the menu and the window exist: the setting from `settings.json` in
/// `data_dir` decides the language.
pub fn init(data_dir: &std::path::Path) -> LangPref {
    let pref = crate::store::settings::Settings::load(data_dir)
        .get()
        .language;
    apply_to_appkit(pref);
    set(resolve(pref));
    pref
}

/// `tr!(KEY)`, `tr!(KEY, name = value, other)`: the text of `i18n::msg::KEY` in the current
/// language with its placeholders filled (a `String`).
#[macro_export]
macro_rules! tr {
    (@v $k:ident = $v:expr) => {
        $v
    };
    (@v $k:ident) => {
        $k
    };
    ($m:ident) => {
        $crate::i18n::text(&$crate::i18n::msg::$m).to_string()
    };
    // The `let` drops the argument array (which isn't `Send`) before the
    // value is used, so `tr!` can sit in an expression with an `.await`.
    ($m:ident, $($k:ident $(= $v:expr)?),+ $(,)?) => {{
        let text: ::std::string::String = $crate::i18n::fill(
            &$crate::i18n::msg::$m,
            &[$((stringify!($k), &$crate::tr!(@v $k $(= $v)?) as &dyn ::std::fmt::Display)),+],
        );
        text
    }};
}

/// `tra!(KEY, …)`: like [`tr!`](crate::tr) for a text sent to agents (`msg/agent_mcp.rs`):
/// always Chinese (MCP text is not translated), recorded so the activity panel can show it
/// in the UI language.
#[macro_export]
macro_rules! tra {
    (@v $k:ident = $v:expr) => {
        $v
    };
    (@v $k:ident) => {
        $k
    };
    ($m:ident, $($k:ident $(= $v:expr)?),+ $(,)?) => {{
        let text: ::std::string::String = $crate::i18n::agent_fill(
            &$crate::i18n::msg::$m,
            &[$((stringify!($k), &$crate::tra!(@v $k $(= $v)?) as &dyn ::std::fmt::Display)),+],
        );
        text
    }};
}

/// `tras!(KEY)`: the `&'static str` of an agent-facing entry without placeholders (see
/// [`tra!`](crate::tra)).
#[macro_export]
macro_rules! tras {
    ($m:ident) => {
        $crate::i18n::agent_text(&$crate::i18n::msg::$m)
    };
}

/// `trs!(KEY)`: the `&'static str` of an entry without placeholders.
#[macro_export]
macro_rules! trs {
    ($m:ident) => {
        $crate::i18n::text(&$crate::i18n::msg::$m)
    };
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod scan;

#[cfg(test)]
mod params_tests;
