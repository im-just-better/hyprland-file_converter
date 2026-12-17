//! YouTube links and downloads through `yt-dlp`.

use crate::ring::shorten;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LinkAction {
    Mp3,
    Mp4,
    Mp4Small,
}

pub const LINK_ACTIONS: [LinkAction; 3] = [LinkAction::Mp3, LinkAction::Mp4, LinkAction::Mp4Small];

impl LinkAction {
    pub fn label(self) -> &'static str {
        match self {
            Self::Mp3 => "MP3",
            Self::Mp4 => "MP4",
            Self::Mp4Small => "MP4 720p",
        }
    }

    /// yt-dlp format/quality switches for the chosen download.
    fn ytdlp_args(self) -> &'static [&'static str] {
        match self {
            Self::Mp3 => &[
                "--extract-audio",
                "--audio-format",
                "mp3",
                "--audio-quality",
                "0",
            ],
            Self::Mp4 => &[
                "--format",
                "bv*[height<=1080]+ba/b[height<=1080]/b",
                "--merge-output-format",
                "mp4",
                "--remux-video",
                "mp4",
            ],
            Self::Mp4Small => &[
                "--format",
                "bv*[height<=720]+ba/b[height<=720]/b",
                "--merge-output-format",
                "mp4",
                "--remux-video",
                "mp4",
            ],
        }
    }
}

/// Downloads a link into the download folder.
pub fn download(action: LinkAction, url: &str, progress: &AtomicU32) -> Result<PathBuf, String> {
    let dir = download_dir();
    std::fs::create_dir_all(&dir)
        .map_err(|err| format!("Cannot create {}: {err}", dir.display()))?;
    let print_file = std::env::temp_dir().join(format!(
        "hyprland-converter-download-{}.path",
        std::process::id()
    ));
    download_video(action, url, &dir, &print_file, progress)
}

/// Runs yt-dlp and reports progress through `progress`. Returns the saved file
/// (or the download folder when yt-dlp did not print a path).
fn download_video(
    action: LinkAction,
    url: &str,
    dir: &Path,
    print_file: &Path,
    progress: &AtomicU32,
) -> Result<PathBuf, String> {
    let output_template = dir.join("%(title).120B [%(id)s].%(ext)s");
    let mut child = Command::new("yt-dlp")
        .args(["--newline", "--no-playlist", "--no-simulate", "--progress"])
        .args(["--progress-template", "download:%(progress._percent_str)s"])
        .arg("--print-to-file")
        .arg("after_move:filepath")
        .arg(print_file)
        .arg("-o")
        .arg(&output_template)
        .args(action.ytdlp_args())
        .arg("--")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| match err.kind() {
            std::io::ErrorKind::NotFound => {
                "yt-dlp is not installed. Install it with your package manager.".into()
            }
            _ => format!("Cannot start yt-dlp: {err}"),
        })?;

    let stderr = child.stderr.take();
    let stderr_reader = std::thread::spawn(move || {
        let mut text = String::new();
        if let Some(mut stderr) = stderr {
            let _ = stderr.read_to_string(&mut text);
        }
        text
    });

    if let Some(stdout) = child.stdout.take() {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if let Some(fraction) = parse_download_progress(&line) {
                        // yt-dlp downloads video and audio separately and resets
                        // its percentage between them. Keep the bar monotonic,
                        // capped below 100% until post-processing really finishes.
                        let value = (fraction.clamp(0.0, 1.0) * 995.0).round() as u32;
                        if value > progress.load(Ordering::Relaxed) {
                            progress.store(value, Ordering::Relaxed);
                        }
                    }
                }
            }
        }
    }

    let status = child.wait();
    let stderr = stderr_reader.join().unwrap_or_default();
    let saved = std::fs::read_to_string(print_file).ok().and_then(|text| {
        text.lines()
            .rev()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map(PathBuf::from)
    });
    let _ = std::fs::remove_file(print_file);

    if status.map(|status| status.success()).unwrap_or(false) {
        Ok(saved.unwrap_or_else(|| dir.to_path_buf()))
    } else {
        Err(download_error(&stderr))
    }
}

/// Accepts the common YouTube URL shapes and returns a canonical watch URL.
/// Keeping only the video id also strips playlist/tracking parameters.
pub fn normalize_youtube_url(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() || trimmed.len() > 2048 {
        return None;
    }
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(trimmed);
    let lower = rest.to_ascii_lowercase();
    let host_end = lower.find(['/', '?', '#']).unwrap_or(lower.len());
    let host = lower[..host_end]
        .strip_prefix("www.")
        .unwrap_or(&lower[..host_end]);
    if !matches!(
        host,
        "youtube.com" | "m.youtube.com" | "music.youtube.com" | "youtu.be" | "youtube-nocookie.com"
    ) {
        return None;
    }

    let path = &rest[host_end..];
    let lower_path = &lower[host_end..];
    let id = if host == "youtu.be" {
        path.trim_start_matches('/')
            .split(['?', '#'])
            .next()
            .unwrap_or_default()
    } else if let Some(prefix) = ["/shorts/", "/live/", "/embed/", "/v/"]
        .iter()
        .find(|prefix| lower_path.starts_with(**prefix))
    {
        path[prefix.len()..]
            .split(['?', '#', '/'])
            .next()
            .unwrap_or_default()
    } else if lower_path.starts_with("/watch?") {
        let query = &path["/watch?".len()..];
        query
            .split('&')
            .find_map(|pair| {
                let (key, value) = pair.split_once('=')?;
                key.eq_ignore_ascii_case("v").then_some(value)
            })
            .unwrap_or_default()
    } else {
        ""
    };
    let id = id.trim();
    if !(6..=32).contains(&id.len())
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return None;
    }
    Some(format!("https://youtu.be/{id}"))
}

fn parse_download_progress(line: &str) -> Option<f32> {
    let percent = line
        .split_whitespace()
        .find(|token| token.ends_with('%'))?
        .trim_end_matches('%');
    percent
        .trim()
        .parse::<f32>()
        .ok()
        .map(|value| (value / 100.0).clamp(0.0, 1.0))
}

fn download_error(stderr: &str) -> String {
    let first_error = stderr.lines().rev().find(|line| line.contains("ERROR:"));
    let line = first_error
        .or_else(|| stderr.lines().rev().find(|line| !line.trim().is_empty()))
        .unwrap_or("yt-dlp failed")
        .trim();
    let line = line.strip_prefix("ERROR:").unwrap_or(line).trim();
    format!("yt-dlp: {}", shorten(line, 90))
}

fn download_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_DOWNLOAD_DIR") {
        let path = PathBuf::from(dir);
        if !path.as_os_str().is_empty() {
            return path;
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home).join("Downloads");
    }
    PathBuf::from("Downloads")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "hyprland-converter-youtube-test-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn normalizes_youtube_links_to_a_watch_url() {
        let canonical = "https://youtu.be/dQw4w9WgXcQ";
        for input in [
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "youtube.com/watch?v=dQw4w9WgXcQ&t=42s",
            "https://m.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://music.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://youtu.be/dQw4w9WgXcQ?t=1",
            "https://www.youtube.com/shorts/dQw4w9WgXcQ",
            "https://www.youtube.com/live/dQw4w9WgXcQ",
            "  YouTube.com/watch?v=dQw4w9WgXcQ  ",
        ] {
            assert_eq!(
                normalize_youtube_url(input).as_deref(),
                Some(canonical),
                "{input}"
            );
        }
    }

    #[test]
    fn rejects_non_youtube_links() {
        for input in [
            "",
            "not a link",
            "https://example.com/watch?v=dQw4w9WgXcQ",
            "https://youtube.com.evil.com/watch?v=dQw4w9WgXcQ",
            "https://www.youtube.com/playlist?list=PL123",
            "https://youtu.be/",
        ] {
            assert_eq!(normalize_youtube_url(input), None, "{input}");
        }
    }

    #[test]
    fn parses_ytdlp_progress_lines() {
        assert_eq!(parse_download_progress(" 12.3%"), Some(0.123));
        assert_eq!(
            parse_download_progress("download:  100.0% of 12.34MiB"),
            Some(1.0)
        );
        assert_eq!(
            parse_download_progress("[download] Destination: clip.mp4"),
            None
        );
        assert_eq!(parse_download_progress("download: N/A"), None);
    }

    #[test]
    fn link_actions_offer_audio_and_video_downloads() {
        assert_eq!(
            LINK_ACTIONS.map(LinkAction::label),
            ["MP3", "MP4", "MP4 720p"]
        );
        assert!(LinkAction::Mp3.ytdlp_args().contains(&"--extract-audio"));
        assert!(
            LinkAction::Mp4
                .ytdlp_args()
                .contains(&"--merge-output-format")
        );
        assert!(
            LinkAction::Mp4Small
                .ytdlp_args()
                .iter()
                .any(|arg| arg.contains("height<=720"))
        );
    }

    /// Manual end-to-end check of the exact yt-dlp invocation used by the
    /// wheel. Ignored by default because it needs network access.
    #[test]
    #[ignore = "downloads a real YouTube video; run manually"]
    fn downloads_a_youtube_video_with_ytdlp() {
        if Command::new("yt-dlp").arg("--version").output().is_err() {
            return;
        }
        let dir = temp_dir("ytdlp");
        let progress = AtomicU32::new(0);
        let print_file = dir.join("saved.path");
        let saved = download_video(
            LinkAction::Mp4Small,
            "https://youtu.be/jNQXAC9IVRw",
            &dir,
            &print_file,
            &progress,
        )
        .unwrap();
        assert!(saved.is_file(), "{} should exist", saved.display());
        assert!(progress.load(Ordering::Relaxed) > 0);
        let _ = fs::remove_dir_all(&dir);
    }
}
