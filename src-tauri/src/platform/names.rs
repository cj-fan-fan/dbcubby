//! File names made from table, connection and task names.

use std::collections::HashSet;

use unicode_normalization::UnicodeNormalization;

/// `CON`, `nul.txt`, `COM1`, `LPT³`…: devices on Windows, with any extension.
pub fn is_reserved(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("").trim_end_matches(' ').to_uppercase();
    if ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"].contains(&stem.as_str()) {
        return true;
    }
    ["COM", "LPT"].iter().any(|d| {
        stem.strip_prefix(d).is_some_and(|n| {
            let mut c = n.chars();
            matches!((c.next(), c.next()), (Some('1'..='9' | '¹' | '²' | '³'), None))
        })
    })
}

/// What Windows doesn't take in a file name, on top of what the callers already replace:
/// `" * : < > ? | \ /`, control characters, dots and spaces at the end, device names. Nothing
/// changes on macOS.
pub fn for_system(name: String) -> String {
    if super::WINDOWS {
        for_windows(&name)
    } else {
        name
    }
}

fn forbidden(c: char) -> bool {
    c.is_control() || "\"*:<>?|\\/".contains(c)
}

/// Whether `s` has a character no file name on Windows can have.
pub fn has_forbidden(s: &str) -> bool {
    s.contains(forbidden)
}

pub fn for_windows(name: &str) -> String {
    let mut out: String = name.chars().map(|c| if forbidden(c) { '_' } else { c }).collect();
    let end = out.trim_end_matches(['.', ' ']).len();
    if end < out.len() {
        let tail = out.len() - end;
        out.truncate(end);
        out.push_str(&"_".repeat(tail));
    }
    if is_reserved(&out) {
        out.insert(0, '_');
    }
    if out.is_empty() {
        out.push('_');
    }
    out
}

/// Names for several files written into one folder by one export. Two that would be one file
/// on a disk that ignores letter case (the default on macOS and Windows) or the two ways to
/// write `é` get ` (2)`, ` (3)`… before the extension, so that no table overwrites another.
#[derive(Debug, Default)]
pub struct Distinct(HashSet<String>);

impl Distinct {
    /// `stem` and `ext` (with its dot, or empty) as a name not given out before.
    pub fn name(&mut self, stem: &str, ext: &str) -> String {
        let mut name = format!("{stem}{ext}");
        let mut n = 1u32;
        while !self.take(&name) {
            n += 1;
            name = format!("{stem} ({n}){ext}");
        }
        name
    }

    /// Takes `name` as it is; false when it is one given out before.
    pub fn take(&mut self, name: &str) -> bool {
        self.0.insert(key(name))
    }
}

fn key(name: &str) -> String {
    // Upper case first: it joins ß / SS and the two lower-case sigmas like the disks do or
    // more; one name too many gets a number, never one too few.
    name.nfc().collect::<String>().to_uppercase().to_lowercase().nfc().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_windows_refuses() {
        for (from, to) in [
            ("orders", "orders"),
            ("a:b?c*", "a_b_c_"),
            ("x<y>|\"", "x_y___"),
            ("a/b\\c", "a_b_c"),
            ("tab\tle", "tab_le"),
            ("end.", "end_"),
            ("end. .", "end___"),
            ("con", "_con"),
            ("NUL.csv", "_NUL.csv"),
            ("nul .csv", "_nul .csv"),
            ("COM1", "_COM1"),
            ("lpt9.sql.gz", "_lpt9.sql.gz"),
            ("com¹", "_com¹"),
            ("COM10", "COM10"),
            ("console", "console"),
            ("订单 表", "订单 表"),
            ("", "_"),
        ] {
            assert_eq!(for_windows(from), to, "{from:?}");
            assert!(!is_reserved(to), "{to:?}");
        }
        assert_eq!(for_system("a:b".into()), if crate::platform::WINDOWS { "a_b" } else { "a:b" });
    }

    #[test]
    fn no_two_names_are_one_file() {
        let mut d = Distinct::default();
        assert_eq!(d.name("Foo", ".csv"), "Foo.csv");
        assert_eq!(d.name("bar", ".csv"), "bar.csv");
        assert_eq!(d.name("foo", ".csv"), "foo (2).csv");
        assert_eq!(d.name("FOO", ".csv"), "FOO (3).csv");
        // A table that is really called that.
        assert_eq!(d.name("foo (2)", ".csv"), "foo (2) (2).csv");
        assert_eq!(d.name("caf\u{e9}", ".csv"), "caf\u{e9}.csv");
        assert_eq!(d.name("cafe\u{301}", ".csv"), "cafe\u{301} (2).csv");
        assert_eq!(d.name("ΣΑΣ", ".csv"), "ΣΑΣ.csv");
        assert_eq!(d.name("σας", ".csv"), "σας (2).csv");
        assert_eq!(d.name("Foo", ".json"), "Foo.json");
    }
}
