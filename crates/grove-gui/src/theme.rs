//! Light or dark appearance, remembered per user in the state dir (`gui-theme`). Dark, like
//! GitHub's dashboard, unless the user switched to light.

use std::path::PathBuf;

fn file() -> Option<PathBuf> {
    grove_core::config::Config::state_dir().map(|d| d.join("gui-theme"))
}

/// Whether the dark theme is on (default: yes).
pub fn load_dark() -> bool {
    file()
        .and_then(|f| std::fs::read_to_string(f).ok())
        .is_none_or(|t| t.trim() != "light")
}

/// Best effort: an unwritable state dir only means the choice is not remembered.
pub fn save_dark(dark: bool) {
    if let Some(f) = file() {
        if let Some(d) = f.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let _ = std::fs::write(f, if dark { "dark\n" } else { "light\n" });
    }
}
