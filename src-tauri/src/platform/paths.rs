//! Path rules that are plain string work. Windows' are compiled (and tested) everywhere.

use std::path::{Path, PathBuf};

/// The `.app` a program is in (`…/DBCubby.app/Contents/MacOS/db-client`).
pub fn bundle_of(exe: &Path) -> Option<PathBuf> {
    let macos = exe.parent()?;
    let contents = macos.parent()?;
    let app = contents.parent()?;
    (macos.file_name()? == "MacOS" && contents.file_name()? == "Contents" && app.extension()? == "app").then(|| app.to_path_buf())
}

/// `\\?\C:\x` → `C:\x`, `\\?\UNC\server\share\x` → `\\server\share\x`. Kept where only the
/// long form names the file: paths over the old limit, names Windows reads differently.
pub fn strip_verbatim(p: &str) -> String {
    let Some(rest) = p.strip_prefix(r"\\?\") else {
        return p.to_owned();
    };
    let short = if let Some(unc) = rest.strip_prefix(r"UNC\") {
        format!(r"\\{unc}")
    } else if is_drive(rest) {
        rest.to_owned()
    } else {
        return p.to_owned();
    };
    let odd = short.split('\\').any(|c| !c.is_empty() && (c.ends_with(['.', ' ']) || super::names::is_reserved(c)));
    if odd || short.encode_utf16().count() >= 260 {
        p.to_owned()
    } else {
        short
    }
}

/// The other way round, for an absolute path.
pub fn add_verbatim(p: &str) -> String {
    let p = p.replace('/', r"\");
    if p.starts_with(r"\\?\") || p.starts_with(r"\\.\") {
        p
    } else if let Some(unc) = p.strip_prefix(r"\\") {
        format!(r"\\?\UNC\{unc}")
    } else {
        format!(r"\\?\{p}")
    }
}

/// Starts with `C:`.
pub fn is_drive(p: &str) -> bool {
    let mut b = p.bytes();
    b.next().is_some_and(|c| c.is_ascii_alphabetic()) && b.next() == Some(b':')
}

/// `C:\` or `\\server\share\` of an absolute Windows path.
pub fn volume_root(p: &str) -> Option<String> {
    let p = p.replace('/', r"\");
    let p = strip_verbatim_always(&p);
    if is_drive(&p) {
        return Some(format!(r"{}:\", p.chars().next()?.to_ascii_uppercase()));
    }
    let mut parts = p.strip_prefix(r"\\")?.split('\\').filter(|x| !x.is_empty());
    let (server, share) = (parts.next()?, parts.next()?);
    (server != "." && server != "?").then(|| format!(r"\\{server}\{share}\"))
}

fn strip_verbatim_always(p: &str) -> String {
    match p.strip_prefix(r"\\?\") {
        Some(rest) => rest.strip_prefix(r"UNC\").map_or_else(|| rest.to_owned(), |u| format!(r"\\{u}")),
        None => p.to_owned(),
    }
}

/// A Windows path in the form two spellings of one place share, without asking the disk:
/// separators, `\\?\`, letter case, `.` and `..`, doubled and trailing separators.
fn windows_key(p: &str) -> String {
    let p = strip_verbatim_always(&p.trim().replace('/', r"\"));
    let unc = p.starts_with(r"\\");
    let mut out: Vec<&str> = Vec::new();
    for part in p.split('\\') {
        match part {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            x => out.push(x),
        }
    }
    format!("{}{}", if unc { r"\\" } else { "" }, out.join(r"\").to_lowercase())
}

/// Whether two texts name the same file. On Windows `C:\Data\a.db`, `c:/data/A.DB`,
/// `\\?\C:\Data\a.db` and the short `C:\PROGRA~1\…` form do; on macOS only equal texts (as
/// before). Asks the disk when the texts differ and the files are there.
pub fn same_file(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    if !super::WINDOWS {
        return false;
    }
    if windows_key(a) == windows_key(b) {
        return true;
    }
    match (super::canonicalize(Path::new(a)), super::canonicalize(Path::new(b))) {
        (Ok(a), Ok(b)) => windows_key(&a.to_string_lossy()) == windows_key(&b.to_string_lossy()),
        _ => false,
    }
}

/// A path inside a folder, with `/` on both systems: shown, stored and compared with patterns
/// like `supabase/config.toml`.
pub fn with_slashes(p: &Path) -> String {
    let s = p.to_string_lossy();
    if super::WINDOWS {
        s.replace('\\', "/")
    } else {
        s.into_owned()
    }
}

/// One argument of a command line shown to people, good for cmd and PowerShell: a plain word
/// as it is, anything else in double quotes (which neither can be in a Windows path).
pub fn quote_windows(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || r"-_./\:=@".contains(c)) {
        s.to_owned()
    } else {
        format!("\"{}\"", s.replace('"', "\\\""))
    }
}

/// Folders that are never a project: a drive or share itself, Windows' and the programs' own
/// folders. `p` is canonical; `dirs` are the system's folders as it names them.
pub fn is_windows_system_folder(p: &str, dirs: &[String]) -> bool {
    let key = windows_key(p);
    if volume_root(p).is_some_and(|r| windows_key(&r) == key) || volume_root(p).is_none() {
        return true;
    }
    if key.matches('\\').count() == 1 && ["users", "perflogs", "$recycle.bin", "system volume information"].iter().any(|d| key.ends_with(&format!(r"\{d}"))) {
        return true;
    }
    dirs.iter().filter(|d| !d.is_empty()).any(|d| {
        let d = windows_key(d);
        // Nothing below Windows itself is a project; below Program Files somebody may keep one.
        key == d || (d.ends_with(r"\windows") && key.starts_with(&format!(r"{d}\")))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_long_form_goes_and_comes_back() {
        assert_eq!(strip_verbatim(r"\\?\C:\Users\x\a.db"), r"C:\Users\x\a.db");
        assert_eq!(strip_verbatim(r"\\?\UNC\nas\share\a.db"), r"\\nas\share\a.db");
        assert_eq!(strip_verbatim(r"C:\a"), r"C:\a");
        assert_eq!(strip_verbatim("/Users/x"), "/Users/x");
        // Only the long form names these.
        for keep in [r"\\?\C:\x\con\a", r"\\?\C:\x\end.", r"\\?\C:\x\end \a", r"\\?\Volume{1}\a"] {
            assert_eq!(strip_verbatim(keep), keep);
        }
        let long = format!(r"\\?\C:\{}", "a".repeat(300));
        assert_eq!(strip_verbatim(&long), long);
        assert_eq!(add_verbatim(r"C:/Users\x"), r"\\?\C:\Users\x");
        assert_eq!(add_verbatim(r"\\nas\share\a"), r"\\?\UNC\nas\share\a");
        assert_eq!(add_verbatim(&long), long);
    }

    #[test]
    fn volumes() {
        assert_eq!(volume_root(r"c:\Users").as_deref(), Some(r"C:\"));
        assert_eq!(volume_root("d:/x/y").as_deref(), Some(r"D:\"));
        assert_eq!(volume_root(r"\\nas\share\x").as_deref(), Some(r"\\nas\share\"));
        assert_eq!(volume_root(r"\\?\UNC\nas\share\x").as_deref(), Some(r"\\nas\share\"));
        assert_eq!(volume_root(r"\\.\pipe\x"), None);
        assert_eq!(volume_root("x"), None);
    }

    #[test]
    fn spellings_of_one_windows_path() {
        let one = windows_key(r"C:\Data\Shop\a.db");
        for same in [r"c:\data\shop\A.DB", "C:/Data/Shop/a.db", r"\\?\C:\Data\Shop\a.db", r"C:\Data\.\x\..\Shop\\a.db"] {
            assert_eq!(windows_key(same), one, "{same}");
        }
        assert_eq!(windows_key(r"\\NAS\Share\a.db"), windows_key(r"\\?\UNC\nas\share\A.db"));
        assert_ne!(windows_key(r"\\nas\share\a.db"), windows_key(r"nas\share\a.db"));
        assert_ne!(windows_key(r"D:\Data\Shop\a.db"), one);
    }

    #[test]
    fn same_file_on_this_system() {
        assert!(same_file("/a/b.db", "/a/b.db"));
        assert_eq!(same_file("/a/B.db", "/a/b.db"), crate::platform::WINDOWS);
        assert!(!same_file("/a/b.db", "/a/c.db"));
    }

    #[test]
    fn quoting_for_cmd_and_powershell() {
        assert_eq!(quote_windows(r"C:\Users\x\AppData\Local\DBCubby\db-client.exe"), r"C:\Users\x\AppData\Local\DBCubby\db-client.exe");
        assert_eq!(quote_windows(r"C:\Users\A B\db-client.exe"), r#""C:\Users\A B\db-client.exe""#);
        assert_eq!(quote_windows(""), "\"\"");
    }

    #[test]
    fn windows_system_folders() {
        let dirs = [r"C:\Windows", r"C:\Program Files", r"C:\Program Files (x86)", r"C:\ProgramData"].map(String::from);
        for yes in [r"C:\", r"d:\", r"\\nas\share", r"\\nas\share\", r"C:\Windows", r"c:\windows\System32", r"C:\Program Files", r"C:\ProgramData", r"C:\Users"] {
            assert!(is_windows_system_folder(yes, &dirs), "{yes}");
        }
        for no in [r"C:\code", r"C:\Users\x\code", r"\\nas\share\code", r"C:\Program Files\Mine\app", r"D:\Windows\x", r"C:\code\users"] {
            assert!(!is_windows_system_folder(no, &dirs), "{no}");
        }
    }
}
