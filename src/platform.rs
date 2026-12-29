//! What the operating systems do differently.

use std::{
    io,
    path::{Path, PathBuf},
    process::Command,
};

/// The key for shortcuts, as shown to the user.
pub const SHORTCUT: &str = if cfg!(target_os = "macos") { "Cmd" } else { "Ctrl" };

#[derive(Clone, Copy)]
pub enum Priority {
    BelowNormal,
    Idle,
}

/// Starts this program again without a window of its own.
#[cfg(windows)]
pub fn background_command(exe: &Path, priority: Priority) -> Command {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let class = match priority {
        Priority::BelowNormal => 0x0000_4000,
        Priority::Idle => 0x0000_0040,
    };
    let mut command = Command::new(exe);
    command.creation_flags(CREATE_NO_WINDOW | class);
    command
}

/// `nice` replaces itself with the program, so killing the child ends the right process.
#[cfg(unix)]
pub fn background_command(exe: &Path, priority: Priority) -> Command {
    let level = match priority {
        Priority::BelowNormal => "5",
        Priority::Idle => "19",
    };
    let mut command = Command::new("nice");
    command.args(["-n", level]).arg(exe);
    command
}

/// Any path as bytes, including those that are not valid Unicode.
#[cfg(windows)]
pub fn path_to_bytes(path: &Path) -> Vec<u8> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().flat_map(u16::to_le_bytes).collect()
}

#[cfg(windows)]
pub fn path_from_bytes(bytes: Vec<u8>) -> PathBuf {
    use std::{ffi::OsString, os::windows::ffi::OsStringExt};
    let wide: Vec<u16> =
        bytes.chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]])).collect();
    OsString::from_wide(&wide).into()
}

#[cfg(unix)]
pub fn path_to_bytes(path: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    path.as_os_str().as_bytes().to_vec()
}

#[cfg(unix)]
pub fn path_from_bytes(bytes: Vec<u8>) -> PathBuf {
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};
    OsString::from_vec(bytes).into()
}

/// Reads a font file from wherever the system keeps its fonts.
#[cfg(windows)]
pub fn read_font(file: &str) -> io::Result<Vec<u8>> {
    let windows = std::env::var_os("WINDIR").ok_or(io::ErrorKind::NotFound)?;
    std::fs::read(PathBuf::from(windows).join("Fonts").join(file))
}

#[cfg(target_os = "macos")]
pub fn read_font(file: &str) -> io::Result<Vec<u8>> {
    std::fs::read(Path::new("/System/Library/Fonts/Supplemental").join(file))
        .or_else(|_| std::fs::read(Path::new("/Library/Fonts").join(file)))
}

/// Every distribution uses different subfolders.
#[cfg(all(unix, not(target_os = "macos")))]
pub fn read_font(file: &str) -> io::Result<Vec<u8>> {
    let own = dirs::font_dir();
    ["/usr/share/fonts", "/usr/local/share/fonts"]
        .into_iter()
        .map(PathBuf::from)
        .chain(own)
        .flat_map(walkdir::WalkDir::new)
        .flatten()
        .find(|entry| entry.file_name() == file)
        .ok_or_else(|| io::ErrorKind::NotFound.into())
        .and_then(|entry| std::fs::read(entry.path()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_survive_the_way_to_a_helper() {
        let path = Path::new("Übungen u\u{308}ben").join("Lösung 1.pdf");
        assert_eq!(path_from_bytes(path_to_bytes(&path)), path);
    }
}
