//! What's new, as the window shows it (1.18.0). The text is signed, and still treated as somebody
//! else's: plain text, lines and `- ` lists, nothing else. No HTML, no links to click, nothing
//! that turns the direction of writing around or can't be seen.

use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Line {
    pub bullet: bool,
    pub text: String,
}

pub fn lines(notes: &str) -> Vec<Line> {
    notes
        .split(['\n', '\u{2028}', '\u{2029}', '\u{85}'])
        .map(|l| {
            let l: String = l.chars().map(|c| if c == '\t' { ' ' } else { c }).filter(|c| !hidden(*c)).collect();
            let l = l.trim();
            match l.strip_prefix("- ") {
                Some(rest) => Line { bullet: true, text: rest.trim_start().to_owned() },
                None => Line { bullet: false, text: l.to_owned() },
            }
        })
        .filter(|l| !l.text.is_empty())
        .collect()
}

/// Control characters, the ones that change the direction, and those with no width.
fn hidden(c: char) -> bool {
    c.is_control()
        || matches!(c,
            '\u{ad}' | '\u{61c}' | '\u{180e}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{fff9}'..='\u{fffb}' | '\u{e0000}'..='\u{e007f}')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_and_lines_and_nothing_hidden() {
        let l = |bullet, text: &str| Line { bullet, text: text.into() };
        assert_eq!(
            lines("新功能\r\n\r\n- 检查更新\t在菜单里\n  -   缩进的\n-没有空格\n<b>x</b> [y](https://example.com)\n- \n\u{1b}[31m红\u{202e}cba\u{2066}\u{200b}😀"),
            [
                l(false, "新功能"),
                l(true, "检查更新 在菜单里"),
                l(true, "缩进的"),
                l(false, "-没有空格"),
                l(false, "<b>x</b> [y](https://example.com)"),
                l(false, "-"),
                l(false, "[31m红cba😀"),
            ]
        );
        assert!(lines("\u{202e}\n\n").is_empty());
    }
}
