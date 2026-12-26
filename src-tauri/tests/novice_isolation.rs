//! 1.15.0: what the table grid shows for foreign keys (names) and values (display rules) is
//! display only. Nothing that builds what goes to the AI (问答, AI query, notes proposals) or
//! what the agent's MCP tools return may read them: the code there must not reach the
//! name lookup, the display rules or their file.
//!
//! A source scan (like `scripts/agent-lang-diff.py`): new code in those places that starts
//! using either fails here and has to be looked at.

use std::path::{Path, PathBuf};

const FORBIDDEN: &[&str] = &[
    "novice::display",
    "novice::fklabels",
    "Displays",
    "TableDisplay",
    "fk_labels",
    "labels_in",
    "FkPool",
    "display.json",
    "display_get",
    "display_set_table",
];

/// Where AI requests and agent answers are built.
const PLACES: &[&str] = &["src/agent", "src/ai", "src/qa", "src/notes", "src/commands/ai.rs", "src/commands/qa.rs", "src/commands/agent.rs", "src/commands/notes.rs"];

fn files(p: &Path, out: &mut Vec<PathBuf>) {
    if p.is_dir() {
        let mut entries: Vec<_> = std::fs::read_dir(p).unwrap().flatten().map(|e| e.path()).collect();
        entries.sort();
        for e in entries {
            files(&e, out);
        }
    } else if p.extension().is_some_and(|x| x == "rs") {
        out.push(p.to_owned());
    }
}

#[test]
fn ai_and_agent_never_read_names_or_display_rules() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut all = Vec::new();
    for place in PLACES {
        let p = root.join(place);
        if p.exists() {
            files(&p, &mut all);
        }
    }
    assert!(all.len() > 20, "the scan found the sources ({} files)", all.len());
    let mut hits = Vec::new();
    for f in &all {
        let text = std::fs::read_to_string(f).unwrap();
        for (i, line) in text.lines().enumerate() {
            for word in FORBIDDEN {
                if line.contains(word) {
                    hits.push(format!("{}:{}: {word}", f.strip_prefix(root).unwrap_or(f).display(), i + 1));
                }
            }
        }
    }
    assert!(hits.is_empty(), "display-only data reached AI / agent code:\n{}", hits.join("\n"));
}

/// The scan would miss a renamed module; the words it looks for must exist where they are
/// defined, so a rename breaks this test instead of silently passing the one above.
#[test]
fn the_scanned_words_are_still_the_names_in_use() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let novice = std::fs::read_to_string(root.join("src/commands/novice.rs")).unwrap();
    for w in ["pub struct FkPool", "pub async fn fk_labels", "pub async fn labels_in", "pub fn display_get", "pub async fn display_set_table", "Displays"] {
        assert!(novice.contains(w), "{w}");
    }
    let display = std::fs::read_to_string(root.join("src/novice/display.rs")).unwrap();
    assert!(display.contains("pub struct Displays") && display.contains("pub struct TableDisplay") && display.contains(".display.json"));
    assert!(root.join("src/novice/fklabels.rs").exists());
}
