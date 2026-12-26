use super::*;

/// `{name}` and `{name, plural, …}` placeholders of a text, sorted.
fn placeholders(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let b = s.as_bytes();
    let mut depth = 0usize;
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'{' => {
                if depth == 0 {
                    let rest = &s[i + 1..];
                    let len = rest
                        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                        .unwrap_or(rest.len());
                    let next = rest[len..].chars().next();
                    if len > 0 && matches!(next, Some('}') | Some(',')) {
                        out.push(rest[..len].to_string());
                    }
                }
                depth += 1;
            }
            b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
        i += 1;
    }
    out.sort();
    out.dedup();
    out
}

fn has_cjk(s: &str) -> bool {
    s.chars().any(|c| {
        ('\u{4e00}'..='\u{9fff}').contains(&c)
            || ('\u{3000}'..='\u{303f}').contains(&c)
            || ('\u{ff00}'..='\u{ffef}').contains(&c)
    })
}

#[test]
fn every_entry_has_both_languages_with_the_same_placeholders() {
    let all = msg::all();
    let mut keys = std::collections::HashSet::new();
    for m in &all {
        assert!(keys.insert(m.key), "duplicate key {}", m.key);
        assert!(
            !m.zh.trim().is_empty() && !m.en.trim().is_empty(),
            "{} is empty",
            m.key
        );
        assert!(
            !has_cjk(m.en),
            "{}: English text has Chinese: {}",
            m.key,
            m.en
        );
        assert_eq!(
            placeholders(m.zh),
            placeholders(m.en),
            "{}: placeholders differ",
            m.key
        );
    }
}

/// What only macOS has, or calls so. `None`: nothing of the kind.
fn names_macos(text: &str) -> Option<&'static str> {
    const WORDS: &[&str] = &[
        "macOS", "Mac", "访达", "Finder", "钥匙串", "eychain", "应用程序文件夹", "“应用程序”", "Applications folder", "废纸篓", "Trash",
        "⌘", "⌥", "⌃", "⇧", "⌫", "⏎", "Dock", "程序坞", "系统设置", "System Settings", "launchctl", "时间机器", "Time Machine", ".app", "~/Applications", "~/.claude", "菜单栏",
    ];
    WORDS.iter().find(|w| text.contains(**w)).copied()
}

#[test]
fn windows_texts_name_nothing_of_macos_and_the_other_way_round() {
    for m in msg::all() {
        let on_windows = msg::windows_text(m.key).unwrap_or(m);
        let mac_only = m.key.starts_with("UPDATE_MAC_");
        for text in [on_windows.zh, on_windows.en] {
            assert!(mac_only || names_macos(text).is_none(), "{}: needs an entry in msg/win.rs: {text}", m.key);
        }
        // The texts of `msg/platform.rs` are only shown on Windows.
        let windows_only = m.key.starts_with("PLATFORM_") || m.key.starts_with("VAULT_") || m.key.starts_with("UPDATE_WIN_");
        for text in [m.zh, m.en] {
            for w in ["Windows 设置", "Windows Settings", "资源管理器", "File Explorer", "凭据管理器", "Credential Manager", "Recycle Bin", "Ctrl+"] {
                assert!(windows_only || !text.contains(w), "{}: {w} on macOS: {text}", m.key);
            }
        }
    }
}

#[test]
fn windows_entries_replace_something_and_keep_its_placeholders() {
    let mut seen = std::collections::HashSet::new();
    for w in msg::win::ALL {
        assert!(seen.insert(w.key), "duplicate key {}", w.key);
        let m = msg::by_key(w.key).unwrap_or_else(|| panic!("{} replaces no entry", w.key));
        assert!(w.zh != m.zh || w.en != m.en, "{}: the same text", w.key);
        assert!(!has_cjk(w.en), "{}: English text has Chinese", w.key);
        assert_eq!(placeholders(w.zh), placeholders(m.zh), "{}", w.key);
        assert_eq!(placeholders(w.en), placeholders(m.en), "{}", w.key);
    }
}

/// Chinese never puts a space after `。`.
#[test]
fn no_space_after_a_chinese_full_stop() {
    for m in msg::all() {
        let z = m.zh;
        let bad = ["。 ", "！ ", "？ "].iter().any(|p| {
            z.match_indices(p).any(|(i, _)| {
                let rest = &z[i + p.len()..];
                !rest.is_empty() && !rest.starts_with(' ') && !rest.starts_with("-->")
            })
        });
        assert!(!bad, "{}: {}", m.key, z);
    }
    assert_eq!(join_sentences("连不上。", "请检查。"), "连不上。请检查。");
    assert_eq!(join_sentences("Can’t connect.", "Check it."), "Can’t connect. Check it.");
    assert_eq!(join_sentences("", "b"), "b");
}

#[test]
fn fills_placeholders_and_plurals() {
    let n = 1;
    assert_eq!(
        format("{n, plural, one {# row} other {# rows}} left", &[("n", &n)]),
        "1 row left"
    );
    let n = "1,234";
    assert_eq!(
        format("{n, plural, one {# row} other {# rows}}", &[("n", &n)]),
        "1,234 rows"
    );
    assert_eq!(
        format(
            "a {x} {y} {missing} {not a name}",
            &[("x", &1), ("y", &"b")]
        ),
        "a 1 b {missing} {not a name}"
    );
    assert_eq!(format("{x}{x}", &[("x", &"é")]), "éé");
}

#[test]
fn tr_follows_the_language() {
    let name = "DBCubby";
    assert_eq!(
        with_lang(Lang::Zh, || tr!(MENU_ABOUT, name)),
        "关于 DBCubby"
    );
    assert_eq!(
        with_lang(Lang::En, || tr!(MENU_ABOUT, name)),
        "About DBCubby"
    );
    assert_eq!(with_lang(Lang::En, || trs!(MENU_FILE)), "File");
}

#[test]
fn system_language_rule() {
    let v = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    assert_eq!(from_preferred(&v(&["zh-Hans-CN", "en"])), Lang::Zh);
    assert_eq!(from_preferred(&v(&["zh-Hant-TW"])), Lang::Zh);
    assert_eq!(from_preferred(&v(&["zh_HK"])), Lang::Zh);
    assert_eq!(from_preferred(&v(&["en-AU", "zh-Hans"])), Lang::En);
    assert_eq!(from_preferred(&v(&["ja-JP"])), Lang::En);
    assert_eq!(from_preferred(&[]), Lang::En);
}

#[test]
fn settings_without_language_follow_the_system() {
    let s: crate::store::settings::AppSettings =
        serde_json::from_str(r#"{"historyMaxEntries": 5}"#).unwrap();
    assert_eq!(s.language, LangPref::System);
    let s: crate::store::settings::AppSettings =
        serde_json::from_str(r#"{"language": "en"}"#).unwrap();
    assert_eq!(s.language, LangPref::En);
}

#[test]
fn agent_texts_stay_chinese_and_are_shown_in_the_ui_language() {
    use super::{agent_recorded, shown, used_in, with_lang, Lang, Made};
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    // `tra!` is Chinese whatever the language of the moment; what it made is recorded.
    let (text, made) = rt.block_on(agent_recorded(async {
        let inner = crate::i18n::spawn(async {
            crate::tr!(
                DRIVERS_DATABASE_FILE_NOT_FOUND_PATH,
                path = "/x/n110.sqlite"
            )
        })
        .await
        .unwrap();
        let mut t = with_lang(Lang::En, || {
            crate::tra!(AGENT_MCP_OWNER_DENIED_CHANGE_REASON_W, w = "别动")
        });
        t.push_str(&crate::tra!(AGENT_MCP_ERROR_HINT, h = inner));
        t
    }));
    assert_eq!(
        text,
        "主人拒绝了这次修改。理由：别动。建议：找不到数据库文件：/x/n110.sqlite"
    );
    assert_eq!(made.len(), 3, "{made:?}");
    // Shown in English: every part made from an entry, the owner's own words as they are.
    assert_eq!(
        shown(&text, &made, Lang::En),
        "The owner denied this change. Reason: 别动. Suggestion: Database file not found: /x/n110.sqlite"
    );
    assert_eq!(shown(&text, &made, Lang::Zh), text);
    // Entries from before 1.10.0 have nothing recorded: shown as they are.
    assert_eq!(shown(&text, &[], Lang::En), text);
    // Only entries the message shows are kept with the activity.
    let mut more = made.clone();
    more.push(Made {
        key: "AGENT_MCP_NO_TOOL_TOOL".into(),
        args: vec![("tool".into(), "n110".into())],
    });
    assert_eq!(used_in(&text, more), made);
}

#[test]
fn doubled_braces_are_literal_braces() {
    let v = "when";
    assert_eq!(format("字段 {{{other}}}", &[("other", &v)]), "字段 {when}");
    assert_eq!(format("{{a}} {{ }}", &[]), "{a} { }");
    assert_eq!(format("{n} {{n}}", &[("n", &3)]), "3 {n}");
    // A single brace that opens nothing stays, as before.
    assert_eq!(format("{\"a\": 1} {x", &[]), "{\"a\": 1} {x");
    assert_eq!(format("a } b", &[]), "a } b");
    // Plural branches end with `}}`: still read as the end of the branch and of the entry.
    assert_eq!(
        format("{n, plural, one {# row} other {# rows}} left", &[("n", &2)]),
        "2 rows left"
    );
    // The entries that rely on it.
    let other = "when";
    assert_eq!(
        with_lang(Lang::En, || tr!(SCHEDULE_UNKNOWN_FIELD_OTHER, other)),
        "Unknown field {when}"
    );
    assert_eq!(
        with_lang(Lang::Zh, || tr!(SCHEDULE_UNKNOWN_FIELD_OTHER, other)),
        "不认识的字段 {when}"
    );
    // Shown as written (no arguments, not formatted): single braces in the dictionary.
    assert_eq!(
        with_lang(Lang::En, || trs!(DATAGEN_WRITE_GENERATORS_TYPE_ARGS_E)),
        "Write generators as \"{type args…}\", e.g. \"{int 1 100}\", \"{choice a|b}\"; write arrays as {\"$array\": [1, 5], \"of\": …}."
    );
}

/// One of something is singular in English.
#[test]
fn one_is_singular_in_english() {
    let count = 1;
    let table = "t";
    let len = 1;
    assert_eq!(
        with_lang(Lang::En, || tr!(BACKUP_FK_BROKEN, count)),
        "After the restore 1 row would break foreign keys, so the whole restore was rolled back"
    );
    assert!(with_lang(Lang::En, || tr!(BACKUP_RESTORE_NOT_COMPLETE, table, count))
        .contains("after writing, t doesn’t match the backup in 1 row "));
    assert_eq!(with_lang(Lang::En, || tr!(COMMANDS_BINARY_LEN_BYTES, len)), "<binary, 1 byte>");
    let len = 2;
    assert_eq!(with_lang(Lang::En, || tr!(COMMANDS_BINARY_LEN_BYTES, len)), "<binary, 2 bytes>");
    assert!(with_lang(Lang::En, || tr!(BACKUP_DOCS_DIFFER, count)).starts_with("1 document doesn’t match"));
}
