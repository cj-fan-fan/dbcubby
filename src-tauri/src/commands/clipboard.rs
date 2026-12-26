//! Plain-text clipboard (1.12.0): the calls the app uses, on `arboard` without its image
//! support. Replaces `tauri-plugin-clipboard-manager`, which turned on arboard's default image
//! decoders (TIFF / JPEG / PNG, about 200 KB of the binary) that nothing here needs.
#![deny(clippy::indexing_slicing, clippy::unwrap_used, clippy::expect_used)]

use crate::error::{DbError, DbResult};

/// Text longer than this is not handed to the webview: the reads are pastes into a grid
/// (a few MB at most; pasting more would hang the page anyway).
const MAX_READ_MB: usize = 4;
const MAX_READ: usize = MAX_READ_MB * 1024 * 1024;

#[tauri::command]
pub fn clipboard_write_text(text: String) -> DbResult<()> {
    arboard::Clipboard::new()
        .and_then(|mut c| c.set_text(text))
        .map_err(|e| DbError::internal(e.to_string()))
}

/// A password the user copies: see `platform::copy_secret`.
#[tauri::command]
pub fn clipboard_write_secret(text: String) -> DbResult<()> {
    crate::platform::copy_secret(text).map_err(|e| DbError::internal(e.to_string()))
}

/// The clipboard's text, plain text only; empty when it holds none (an image, nothing at
/// all). Only for the main window (the app's own page), and only called when the user pastes.
#[tauri::command]
pub fn clipboard_read_text(window: tauri::WebviewWindow) -> DbResult<String> {
    read_checked(window.label())
}

fn read_checked(label: &str) -> DbResult<String> {
    if label != "main" {
        return Err(DbError::new(crate::error::ErrorKind::Config, crate::trs!(COMMANDS_CLIPBOARD_MAIN_WINDOW_ONLY)).with_code("CLIPBOARD_DENIED"));
    }
    let mut c = arboard::Clipboard::new().map_err(|e| DbError::internal(e.to_string()))?;
    match c.get_text() {
        Ok(t) => sized(t),
        Err(arboard::Error::ContentNotAvailable) => Ok(String::new()),
        Err(e) => Err(DbError::internal(e.to_string())),
    }
}

fn sized(t: String) -> DbResult<String> {
    if t.len() > MAX_READ {
        return Err(DbError::query(crate::tr!(COMMANDS_CLIPBOARD_TOO_BIG, mb = MAX_READ_MB)).with_code("CLIPBOARD_TOO_BIG"));
    }
    Ok(t)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_main_window_reads() {
        let e = read_checked("other").err().map(|e| e.code);
        assert_eq!(e, Some(Some("CLIPBOARD_DENIED".to_owned())));
    }

    #[test]
    fn reads_are_capped() {
        assert_eq!(sized("x".repeat(MAX_READ)).ok().map(|s| s.len()), Some(MAX_READ));
        let e = sized("x".repeat(MAX_READ + 1)).err().map(|e| e.code);
        assert_eq!(e, Some(Some("CLIPBOARD_TOO_BIG".to_owned())));
    }
}
