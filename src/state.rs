//! Where the app keeps its own files. `PDF_SEARCH_STATE` redirects all of them, which test runs
//! use to stay away from the files of the installed copy.

use std::path::{Path, PathBuf};

fn root(standard: fn() -> Option<PathBuf>) -> Option<PathBuf> {
    if let Some(folder) = std::env::var_os("PDF_SEARCH_STATE") {
        return Some(folder.into());
    }
    if cfg!(test) {
        return Some(std::env::temp_dir().join(format!("pdf-search-state-{}", std::process::id())));
    }
    Some(standard()?.join("pdf-search"))
}

/// Recognised text, see [`crate::ocr::load`].
pub fn ocr_cache() -> Option<PathBuf> {
    Some(root(dirs::cache_dir)?.join("ocr"))
}

pub fn last_folder() -> Option<PathBuf> {
    let root = root(dirs::config_dir)?;
    // The second name is the one the first version used.
    ["last-folder.txt", "letzter-ordner.txt"]
        .iter()
        .find_map(|name| std::fs::read_to_string(root.join(name)).ok())
        .map(|text| PathBuf::from(text.trim()))
        .filter(|folder| folder.is_dir())
}

pub fn remember_folder(folder: &Path) {
    if let (Some(root), Some(folder)) = (root(dirs::config_dir), folder.to_str()) {
        // Only a convenience: if this fails, the app simply asks again next time.
        let _ = std::fs::create_dir_all(&root);
        let _ = std::fs::write(root.join("last-folder.txt"), folder);
    }
}
