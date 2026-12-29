//! Replacements for fonts a PDF names but does not embed, taken from the system.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use hayro::hayro_interpret::font::{FallbackFontQuery, FontData};

use crate::platform;

struct Family {
    /// Without spaces and symbols.
    name: &'static str,
    /// Files for regular, bold, italic, bold italic.
    windows: [&'static str; 4],
    macos: &'static str,
    /// A font with the same widths; the originals are rarely installed on Linux.
    linux: Option<&'static str>,
}

const fn family(
    name: &'static str,
    windows: [&'static str; 4],
    macos: &'static str,
    linux: Option<&'static str>,
) -> Family {
    Family { name, windows, macos, linux }
}

const FAMILIES: [Family; 8] = [
    family(
        "arialnarrow",
        ["arialn", "arialnb", "arialni", "arialnbi"],
        "Arial Narrow",
        Some("LiberationSansNarrow"),
    ),
    family("arial", ["arial", "arialbd", "ariali", "arialbi"], "Arial", Some("LiberationSans")),
    family(
        "timesnewroman",
        ["times", "timesbd", "timesi", "timesbi"],
        "Times New Roman",
        Some("LiberationSerif"),
    ),
    family("couriernew", ["cour", "courbd", "couri", "courbi"], "Courier New", Some("LiberationMono")),
    family("calibri", ["calibri", "calibrib", "calibrii", "calibriz"], "Calibri", Some("Carlito")),
    family("verdana", ["verdana", "verdanab", "verdanai", "verdanaz"], "Verdana", None),
    family("tahoma", ["tahoma", "tahomabd", "tahoma", "tahomabd"], "Tahoma", None),
    family("georgia", ["georgia", "georgiab", "georgiai", "georgiaz"], "Georgia", None),
];

fn file_for(name: &str, bold: bool, italic: bool, os: &str) -> Option<String> {
    let name: String =
        name.chars().filter(char::is_ascii_alphabetic).collect::<String>().to_lowercase();
    let family = FAMILIES.iter().find(|family| name.contains(family.name))?;
    let bold = bold || name.contains("bold");
    let italic = italic || name.contains("italic") || name.contains("oblique");
    let style = bold as usize + 2 * italic as usize;
    Some(match os {
        "windows" => format!("{}.ttf", family.windows[style]),
        "macos" => format!("{}{}.ttf", family.macos, ["", " Bold", " Italic", " Bold Italic"][style]),
        _ => format!("{}-{}.ttf", family.linux?, ["Regular", "Bold", "Italic", "BoldItalic"][style]),
    })
}

pub fn installed(query: &FallbackFontQuery) -> Option<(FontData, u32)> {
    static LOADED: Mutex<Option<HashMap<String, Option<Arc<Vec<u8>>>>>> = Mutex::new(None);
    // None of these fonts contains Asian character sets.
    if query.character_collection.as_ref().is_some_and(|c| {
        use hayro::hayro_interpret::hayro_cmap::CidFamily::*;
        matches!(c.family, AdobeGB1 | AdobeCNS1 | AdobeJapan1 | AdobeKorea1)
    }) {
        return None;
    }
    let name = query.post_script_name.as_ref().or(query.font_name.as_ref())?;
    let file = file_for(name, query.is_bold, query.is_italic, std::env::consts::OS)?;
    let mut loaded = LOADED.lock().unwrap_or_else(|e| e.into_inner());
    let fonts = loaded.get_or_insert_default();
    if !fonts.contains_key(&file) {
        fonts.insert(file.clone(), platform::read_font(&file).ok().map(Arc::new));
    }
    fonts[&file].clone().map(|data| (data as FontData, 0))
}

#[cfg(test)]
mod tests {
    use super::file_for;

    #[test]
    fn names_find_their_files() {
        let file = |name, bold, os| file_for(name, bold, false, os);
        assert_eq!(file("ABCDEF+Arial-BoldMT", false, "windows").unwrap(), "arialbd.ttf");
        assert_eq!(file("TimesNewRomanPS-ItalicMT", false, "windows").unwrap(), "timesi.ttf");
        assert_eq!(file("Arial,BoldItalic", false, "windows").unwrap(), "arialbi.ttf");
        assert_eq!(file("Arial Narrow", true, "windows").unwrap(), "arialnb.ttf");
        assert_eq!(file("CMR10", false, "windows"), None);
        assert_eq!(file("ArialMT", false, "macos").unwrap(), "Arial.ttf");
        assert_eq!(file("Arial,BoldItalic", false, "macos").unwrap(), "Arial Bold Italic.ttf");
        assert_eq!(file("ArialMT", false, "linux").unwrap(), "LiberationSans-Regular.ttf");
        assert_eq!(file("Verdana", false, "linux"), None);
    }
}
