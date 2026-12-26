//! DBCubby's public pages on GitHub (1.18.0): packages, notes and feedback. The one place their
//! addresses are written. A page is opened in the browser as it is: nothing is added to the
//! address, and nothing else is sent anywhere.

use serde::Deserialize;

use crate::error::{DbError, DbResult};

/// The public repository (packages and texts only, no source code).
pub const REPO: &str = "https://github.com/cj-fan-fan/dbcubby";

/// What the window can ask to open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Page {
    /// Questions and problems, readable by everyone.
    Feedback,
    /// The newest version's packages, for installing by hand.
    Downloads,
}

impl Page {
    pub fn url(self) -> String {
        match self {
            Page::Feedback => format!("{REPO}/issues"),
            Page::Downloads => format!("{REPO}/releases/latest"),
        }
    }
}

#[tauri::command]
pub fn open_site_page(page: Page) -> DbResult<()> {
    crate::platform::open_url(&page.url()).map_err(|e| DbError::internal(e.to_string()))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    /// The window names a page, never an address; nothing is added to the address.
    #[test]
    fn pages() {
        assert_eq!(serde_json::from_str::<Page>("\"feedback\"").unwrap().url(), "https://github.com/cj-fan-fan/dbcubby/issues");
        assert_eq!(serde_json::from_str::<Page>("\"downloads\"").unwrap().url(), "https://github.com/cj-fan-fan/dbcubby/releases/latest");
        assert!(serde_json::from_str::<Page>("\"https://example.com\"").is_err());
        for p in [Page::Feedback, Page::Downloads] {
            assert!(p.url().starts_with("https://") && !p.url().contains('?'));
        }
    }
}
