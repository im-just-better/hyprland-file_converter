//! Finds the file selected in the focused file manager.
//!
//! Wayland has no protocol for that, so the trigger makes the file manager copy
//! its selection and reads the clipboard.

use crate::clipboard::Clipboard;
use crate::convert::Kind;
use crate::daemon;
use crate::desktop::{self, Focus};
use crate::filemanager::is_file_manager;
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The file to convert, or `None` when the focused window is not a file manager
/// or has no supported file selected: a stray gesture never opens a window.
///
/// Desktops that hide the focused window, or do not let us type into it, use a
/// file the user copied themselves instead. The clipboard the user had is put
/// back afterwards.
pub fn selected_file() -> Option<PathBuf> {
    // Needed in a moment; connecting takes as long as finding the focus.
    let clipboard = std::thread::spawn(Clipboard::connect);
    let focus = desktop::focus();
    let clipboard = clipboard.join().ok().flatten();
    let title = match focus {
        Focus::Window { classes, title } if is_file_manager(&classes) => title,
        Focus::Unknown => return file_from_clipboard(),
        Focus::Window { .. } | Focus::Nothing => return None,
    };
    let still_there =
        || matches!(desktop::focus(), Focus::Window { classes, .. } if is_file_manager(&classes));

    let timeout = Duration::from_millis(1400);
    if let Some(mut clipboard) = clipboard {
        let saved = clipboard.save();
        if !desktop::send_copy(still_there) {
            // A window of another kind has the focus by now: open nothing.
            return still_there().then(file_from_clipboard).flatten();
        }
        let (file, changed) = wait_for_copy(&mut clipboard, timeout);
        // Without a change nothing was overwritten. A failure here must not
        // keep the wheel from opening.
        if changed && let Some(saved) = saved {
            if saved.is_empty() {
                clipboard.clear();
            } else {
                daemon::restore_clipboard(&saved);
            }
        }
        return file;
    }
    // Remember the clipboard: if Ctrl+C did not copy anything (no selection),
    // the old contents must not be converted.
    let before = clipboard_files();
    if !desktop::send_copy(still_there) {
        return before
            .as_deref()
            .filter(|_| still_there())
            .and_then(parse_file_list);
    }
    wait_for_selection(&title, before.as_deref(), timeout)
}

/// The file the file manager copied, and whether the clipboard changed at all.
/// Notices every new clipboard owner, even one that offers identical contents,
/// which makes converting the same file twice work.
fn wait_for_copy(clipboard: &mut Clipboard, timeout: Duration) -> (Option<PathBuf>, bool) {
    let mut deadline = Instant::now() + timeout;
    let mut changed = false;
    while clipboard.wait_for_change(deadline).is_some() {
        changed = true;
        // Some programs copy in several steps, so wait for the next one when
        // this is not a file yet.
        if let Some(file) = clipboard
            .read_first(FILE_FORMATS)
            .and_then(|text| parse_file_list(&text))
        {
            return (Some(file), true);
        }
        // Not a file manager's copy (a folder, a text): do not overwrite what the
        // user copies by themselves in the meantime.
        deadline = deadline.min(Instant::now() + Duration::from_millis(300));
    }
    (None, changed)
}

/// Waits for a fresh selection where the clipboard cannot be watched. A copy is
/// accepted when the clipboard changed or when the file lives in the folder named
/// in the file manager's title (the user re-copied an already-copied file). Stale
/// contents are rejected, so Alt with nothing selected does not convert an old
/// file.
fn wait_for_selection(title: &str, before: Option<&str>, timeout: Duration) -> Option<PathBuf> {
    let start = Instant::now();
    loop {
        if let Some(text) = clipboard_files()
            && let Some(path) = parse_file_list(&text)
            && (before != Some(text.as_str()) || title_matches_folder(title, &path))
        {
            return Some(path);
        }
        if start.elapsed() >= timeout {
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn title_matches_folder(title: &str, path: &Path) -> bool {
    let title = title.to_lowercase();
    let Some(parent) = path.parent() else {
        return false;
    };
    let folder = parent
        .file_name()
        .map(|name| name.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    (!folder.is_empty() && title.contains(&folder))
        || title.contains(&parent.to_string_lossy().to_lowercase())
}

/// Reads plain text from the clipboard, so the link wheel can open with a copied
/// link filled in. Asking for text avoids fetching a copied image.
pub fn clipboard_text() -> Option<String> {
    // wl-paste waits forever for a program that hangs, which would keep the
    // wheel from opening. Reading the clipboard ourselves gives up.
    if let Some(clipboard) = Clipboard::connect() {
        let text = clipboard.read_first(TEXT_FORMATS)?;
        return Some(text.trim().to_owned()).filter(|text| !text.is_empty());
    }
    for (program, args) in [
        ("wl-paste", vec!["--no-newline", "--type", "text"]),
        ("xclip", vec!["-selection", "clipboard", "-o"]),
        ("xsel", vec!["--clipboard", "--output"]),
    ] {
        let Ok(output) = Command::new(program)
            .args(args)
            .stderr(Stdio::null())
            .output()
        else {
            continue;
        };
        if !output.status.success() {
            continue;
        }
        let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if !text.is_empty() {
            return Some(text);
        }
    }
    None
}

/// Clipboard formats that carry text, best first.
const TEXT_FORMATS: &[&str] = &[
    "text/plain;charset=utf-8",
    "UTF8_STRING",
    "text/plain",
    "STRING",
    "TEXT",
];

/// Clipboard formats that carry copied files, best first. Every file manager
/// offers at least one; the plain-text entries cover those that only publish
/// paths.
const FILE_FORMATS: &[&str] = &[
    "text/uri-list",
    "x-special/gnome-copied-files",
    "x-special/mate-copied-files",
    "text/plain;charset=utf-8",
    "text/plain",
    "UTF8_STRING",
];

fn clipboard_files() -> Option<String> {
    let read = |program: &str, args: &[&str]| {
        let output = Command::new(program)
            .args(args)
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|output| output.status.success())?;
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        (!text.trim().is_empty()).then_some(text)
    };
    let best = |offered: String| {
        FILE_FORMATS
            .iter()
            .copied()
            .find(|format| offered.lines().any(|line| line.trim() == *format))
    };

    read("wl-paste", &["--list-types"])
        .and_then(best)
        .and_then(|format| read("wl-paste", &["--no-newline", "--type", format]))
        .or_else(|| {
            let format = read("xclip", &["-selection", "clipboard", "-t", "TARGETS", "-o"])
                .and_then(best)?;
            read("xclip", &["-selection", "clipboard", "-t", format, "-o"])
        })
        .or_else(|| read("xsel", &["--clipboard", "--output"]))
}

pub fn file_from_clipboard() -> Option<PathBuf> {
    if let Some(clipboard) = Clipboard::connect() {
        // Nothing suitable offered: do not ask the programs, which would not
        // know more.
        let text = clipboard.read_first(FILE_FORMATS)?;
        return parse_file_list(&text);
    }
    clipboard_files().and_then(|text| parse_file_list(&text))
}

/// The first listed file that exists and has a supported type.
pub fn parse_file_list(text: &str) -> Option<PathBuf> {
    listed_paths(text).find(|path| path.is_file() && Kind::from_path(path) != Kind::Other)
}

/// All absolute paths of a list of paths or `file://` URIs, whatever they are.
pub fn listed_paths(text: &str) -> impl Iterator<Item = PathBuf> + '_ {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| match line.strip_prefix("file://") {
            // file://host/path or file:///path
            Some(rest) => {
                let path = rest.find('/').map(|index| &rest[index..]).unwrap_or(rest);
                PathBuf::from(percent_decode(path))
            }
            None => PathBuf::from(line),
        })
        // Relative entries are not files: GNOME-style lists start with a bare
        // "copy" or "cut" line.
        .filter(|path| path.is_absolute())
}

/// Bytes, not text: file names need not be UTF-8.
fn percent_decode(text: &str) -> OsString {
    let bytes = text.as_bytes();
    let digit = |index: usize| {
        let value = (*bytes.get(index)? as char).to_digit(16)?;
        Some(value as u8)
    };
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && let (Some(high), Some(low)) = (digit(index + 1), digit(index + 2))
        {
            out.push(high << 4 | low);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    OsString::from_vec(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::ffi::OsStrExt;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "hyprland-converter-capture-test-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parses_uri_list_and_skips_unsupported_files() {
        let dir = temp_dir("uri");
        let file = dir.join("my picture.png");
        fs::write(&file, b"x").unwrap();
        let text = format!("# comment\r\nfile://{}\r\n", file.display());
        assert_eq!(parse_file_list(&text).unwrap(), file);

        let text = format!(
            "file://{}/missing.png\nfile://{}/notes.txt\n",
            dir.display(),
            dir.display()
        );
        assert!(parse_file_list(&text).is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn lists_every_absolute_path_whatever_it_is() {
        let text = "copy\n# note\nfile:///tmp/a%20b.txt\n/tmp/c.png\nrelative.png\n";
        let paths: Vec<_> = listed_paths(text).collect();
        assert_eq!(
            paths,
            [PathBuf::from("/tmp/a b.txt"), PathBuf::from("/tmp/c.png")]
        );
    }

    #[test]
    fn parses_gnome_copied_files_and_plain_paths() {
        let dir = temp_dir("gnome");
        let file = dir.join("photo.png");
        fs::write(&file, b"x").unwrap();
        let text = format!("copy\nfile://{}", file.display());
        assert_eq!(parse_file_list(&text).unwrap(), file);
        assert_eq!(parse_file_list(&file.to_string_lossy()).unwrap(), file);
        assert!(parse_file_list("photo.png").is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn percent_decodes_file_uris() {
        assert_eq!(percent_decode("a%20b%2Fc"), "a b/c");
        assert_eq!(percent_decode("caf%E9").as_bytes(), b"caf\xe9");
        assert_eq!(percent_decode("plain"), "plain");
        // Stray percent signs must survive, also before multi-byte characters.
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("5%é%C3%A9"), "5%éé");
    }

    #[test]
    fn title_matches_the_selected_folder() {
        assert!(title_matches_folder(
            "wheel-test2 - Thunar",
            Path::new("/tmp/wheel-test2/photo.png")
        ));
        assert!(title_matches_folder(
            "/tmp/wheel-test2 - Thunar",
            Path::new("/tmp/wheel-test2/photo.png")
        ));
        assert!(!title_matches_folder(
            "other - Thunar",
            Path::new("/tmp/wheel-test2/photo.png")
        ));
    }
}
