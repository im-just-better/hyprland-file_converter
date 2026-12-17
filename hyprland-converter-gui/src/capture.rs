//! Finds the file selected in the focused file manager.
//!
//! Wayland has no protocol for that, so the trigger makes the file manager copy
//! its selection and reads the clipboard.

use crate::convert::Kind;
use crate::desktop::{self, Focus};
use crate::filemanager::is_file_manager;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

/// The file to convert, or `None` when the focused window is not a file manager
/// or has no supported file selected: a stray gesture never opens a window.
///
/// Desktops that hide the focused window, or do not let us type into it, use a
/// file the user copied themselves instead.
pub fn selected_file() -> Option<PathBuf> {
    let title = match desktop::focus() {
        Focus::Window { classes, title } if is_file_manager(&classes) => title,
        Focus::Unknown => return file_from_clipboard(),
        Focus::Window { .. } | Focus::Nothing => return None,
    };

    // Remember the clipboard first: if Ctrl+C did not copy anything (no
    // selection), the old contents must not be converted.
    let before = clipboard_files();
    let mut watch = ClipboardWatch::start();
    if !desktop::send_copy() {
        return before.as_deref().and_then(parse_file_list);
    }
    wait_for_selection(
        &title,
        before.as_deref(),
        watch.as_mut(),
        Duration::from_millis(1400),
    )
}

/// Notices every new clipboard owner, even one that offers identical contents.
/// That makes converting the same file twice work in file managers whose title
/// does not name the open folder.
struct ClipboardWatch {
    child: std::process::Child,
    events: Receiver<()>,
    copied: bool,
}

impl ClipboardWatch {
    /// Returns `None` when the compositor or `wl-paste` cannot watch.
    fn start() -> Option<Self> {
        let mut child = Command::new("wl-paste")
            .args(["--watch", "echo"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let stdout = child.stdout.take()?;
        let (sender, events) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if line.is_err() || sender.send(()).is_err() {
                    break;
                }
            }
        });
        let watch = Self {
            child,
            events,
            copied: false,
        };
        // The first event reports the existing clipboard. Without it a later
        // event would be ambiguous, so fall back to comparing contents.
        watch
            .events
            .recv_timeout(Duration::from_millis(300))
            .ok()
            .map(|()| watch)
    }

    fn copied(&mut self) -> bool {
        self.copied |= self.events.try_recv().is_ok();
        self.copied
    }
}

impl Drop for ClipboardWatch {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Waits for a fresh selection. The watcher knows for certain whether Ctrl+C
/// copied anything. Without it, a copy is accepted when the clipboard changed or
/// when the file lives in the folder named in the file manager's title (the user
/// re-copied an already-copied file). Stale contents are rejected, so Alt with
/// nothing selected does not convert an old file.
fn wait_for_selection(
    title: &str,
    before: Option<&str>,
    mut watch: Option<&mut ClipboardWatch>,
    timeout: Duration,
) -> Option<PathBuf> {
    let start = Instant::now();
    loop {
        // Check before reading, so the contents are at least as new as the copy.
        let copied = watch.as_mut().map(|watch| watch.copied());
        if copied != Some(false)
            && let Some(text) = clipboard_files()
            && let Some(path) = parse_file_list(&text)
            && (copied == Some(true)
                || before != Some(text.as_str())
                || title_matches_folder(title, &path))
        {
            return Some(path);
        }
        if start.elapsed() >= timeout {
            return None;
        }
        std::thread::sleep(Duration::from_millis(25));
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
    clipboard_files().and_then(|text| parse_file_list(&text))
}

fn parse_file_list(text: &str) -> Option<PathBuf> {
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let candidate = if let Some(rest) = line.strip_prefix("file://") {
            // file://host/path or file:///path
            let path = rest.find('/').map(|index| &rest[index..]).unwrap_or(rest);
            PathBuf::from(percent_decode(path))
        } else {
            PathBuf::from(line)
        };
        // Relative entries are not files: GNOME-style lists start with a bare
        // "copy" or "cut" line.
        if candidate.is_absolute() && candidate.is_file() {
            let kind = Kind::from_path(&candidate);
            if kind != Kind::Other {
                return Some(candidate);
            }
        }
    }
    None
}

fn percent_decode(text: &str) -> String {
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
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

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
