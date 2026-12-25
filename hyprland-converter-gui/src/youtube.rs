//! YouTube links and downloads through `yt-dlp`.

use crate::job::Job;
use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;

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
pub fn download(action: LinkAction, url: &str, job: &Job) -> Result<PathBuf, String> {
    let dir = download_dir();
    std::fs::create_dir_all(&dir)
        .map_err(|err| format!("Cannot create {}: {err}", dir.display()))?;
    download_to(&dir, action, url, job)
}

/// Returns the saved file, or the folder when yt-dlp did not print a path.
fn download_to(dir: &Path, action: LinkAction, url: &str, job: &Job) -> Result<PathBuf, String> {
    let print_file = crate::daemon::runtime_dir().join(format!(
        "hyprland-converter-download-{}.path",
        std::process::id()
    ));
    // yt-dlp only sees this folder: in the download folder it takes a file that
    // has the name already for its own, and converts and deletes it, or
    // replaces it. Cancelled and failed downloads leave their files here too.
    let temp = dir.join(format!(".hyprland-converter-{}", std::process::id()));
    let done = temp.join("done");
    let _ = std::fs::remove_dir_all(&done);
    let mut command = ytdlp_command(&done, &temp, &print_file, action, url);

    let result = job.run(&mut command, parse_download_progress);
    let saved = std::fs::read_to_string(&print_file).ok().and_then(|text| {
        let line = text.lines().rev().find(|line| !line.trim().is_empty())?;
        Some(PathBuf::from(line.trim()))
    });
    let _ = std::fs::remove_file(&print_file);
    let kept = matches!(result, Ok(Ok(()))).then(|| keep(&done, dir, saved.as_deref()));
    // The program has ended, so nothing writes there any more. A file that
    // could not be moved stays, because it is the only copy.
    if !matches!(kept, Some(Err(_))) {
        let _ = std::fs::remove_dir_all(&temp);
    }

    match result {
        Ok(Ok(())) => match kept.expect("set for a success") {
            Ok(path) => Ok(path.unwrap_or_else(|| dir.to_path_buf())),
            Err(err) => Err(format!("Cannot save into {}: {err}", dir.display())),
        },
        Ok(Err(errors)) => Err(download_error(&errors)),
        Err(err) if err.kind() == ErrorKind::NotFound => Err("yt-dlp is not installed.".into()),
        Err(err) => Err(format!("Cannot run yt-dlp: {err}")),
    }
}

/// Moves what was downloaded into `dir` under names that are free, and returns
/// the new path of `saved`.
fn keep(done: &Path, dir: &Path, saved: Option<&Path>) -> std::io::Result<Option<PathBuf>> {
    let entries = match std::fs::read_dir(done) {
        Ok(entries) => entries,
        // yt-dlp saved nothing.
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let mut kept = None;
    for entry in entries {
        let file = entry?.path();
        let target = free_name(dir, &file)?;
        if let Err(err) = std::fs::rename(&file, &target) {
            let _ = std::fs::remove_file(&target);
            return Err(err);
        }
        // Without a path from yt-dlp any of the files will do.
        if kept.is_none() || saved.and_then(Path::file_name) == file.file_name() {
            kept = Some(target);
        }
    }
    Ok(kept)
}

/// Creates an empty `dir/name`, or `dir/name-1` and so on when that exists.
fn free_name(dir: &Path, file: &Path) -> std::io::Result<PathBuf> {
    let stem = file.file_stem().unwrap_or_default();
    crate::convert::reserve_first((0..).map(|number| {
        let mut name = stem.to_os_string();
        if number > 0 {
            name.push(format!("-{number}"));
        }
        if let Some(ext) = file.extension() {
            name.push(".");
            name.push(ext);
        }
        dir.join(name)
    }))
}

/// The yt-dlp call. The folders are options rather than part of the output
/// template, where a `%` in a folder name would be taken for a field.
fn ytdlp_command(
    dir: &Path,
    temp: &Path,
    print_file: &Path,
    action: LinkAction,
    url: &str,
) -> Command {
    let prefixed = |prefix: &str, path: &Path| {
        let mut value = OsString::from(prefix);
        value.push(path);
        value
    };
    let mut command = Command::new("yt-dlp");
    command
        .args(["--newline", "--no-playlist", "--no-simulate", "--progress"])
        .args(["--concurrent-fragments", "8"])
        .args(["--progress-template", "download:%(progress._percent_str)s"])
        .args(["--print-to-file", "after_move:filepath"])
        .arg(print_file)
        .arg("-P")
        .arg(prefixed("home:", dir))
        .arg("-P")
        .arg(prefixed("temp:", temp))
        .args(["-o", "%(title).120B [%(id)s].%(ext)s"])
        .args(action.ytdlp_args())
        .args(["--", url]);
    command
}

/// Accepts the common YouTube URL shapes and returns a canonical watch URL.
/// Keeping only the video id also strips playlist/tracking parameters.
pub fn normalize_youtube_url(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() || trimmed.len() > 2048 {
        return None;
    }
    let scheme = ["https://", "http://"].into_iter().find(|scheme| {
        trimmed
            .get(..scheme.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(scheme))
    });
    let rest = &trimmed[scheme.map_or(0, str::len)..];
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
            .split(['?', '#', '/'])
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
        let query = path["/watch?".len()..]
            .split('#')
            .next()
            .unwrap_or_default();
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
    let mut lines = stderr.lines().rev().map(str::trim);
    let line = lines
        .clone()
        .find_map(|line| line.strip_prefix("ERROR:"))
        .or_else(|| lines.find(|line| !line.is_empty()))
        .unwrap_or("stopped unexpectedly")
        .trim();
    // Drop the "[youtube] VIDEO_ID: " prefix.
    let message = line
        .strip_prefix('[')
        .and_then(|rest| rest.split_once(": "))
        .map_or(line, |(_, message)| message);
    format!("yt-dlp: {message}")
}

/// The user's download folder, which has a translated name on many systems.
fn download_dir() -> PathBuf {
    let set = |name| std::env::var_os(name).filter(|value| !value.is_empty());
    let home = set("HOME").map(PathBuf::from).unwrap_or_default();
    set("XDG_DOWNLOAD_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            let config = set("XDG_CONFIG_HOME").map_or_else(|| home.join(".config"), PathBuf::from);
            let text = std::fs::read_to_string(config.join("user-dirs.dirs")).ok()?;
            parse_download_dir(&text, &home)
        })
        .unwrap_or_else(|| home.join("Downloads"))
}

/// Reads `XDG_DOWNLOAD_DIR="$HOME/Name"` from `user-dirs.dirs`.
fn parse_download_dir(text: &str, home: &Path) -> Option<PathBuf> {
    let value = text
        .lines()
        .find_map(|line| line.trim().strip_prefix("XDG_DOWNLOAD_DIR="))?
        .trim_matches('"');
    match value.strip_prefix("$HOME") {
        // "$HOME/" alone means that the folder is disabled.
        Some(name) => Some(name.trim_matches('/'))
            .filter(|name| !name.is_empty())
            .map(|name| home.join(name)),
        None => Some(PathBuf::from(value)).filter(|path| path.is_absolute()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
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
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ#t=42s",
            "https://youtu.be/dQw4w9WgXcQ/",
            "HTTPS://YOUTU.BE/dQw4w9WgXcQ",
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

    #[test]
    fn downloads_go_to_the_folders_by_option() {
        let dir = Path::new("/home/me/100% Videos");
        let temp = dir.join(".hyprland-converter-1");
        let command = ytdlp_command(
            dir,
            &temp,
            Path::new("/tmp/p"),
            LinkAction::Mp3,
            "https://u",
        );
        let args: Vec<&OsStr> = command.get_args().collect();
        let after = |flag: &str| {
            let at = args.iter().position(|arg| *arg == flag).unwrap();
            args[at + 1]
        };
        assert_eq!(after("-o"), "%(title).120B [%(id)s].%(ext)s");
        assert_eq!(args.iter().filter(|arg| **arg == "-P").count(), 2);
        let paths: Vec<&OsStr> = args
            .windows(2)
            .filter(|pair| pair[0] == "-P")
            .map(|pair| pair[1])
            .collect();
        assert_eq!(paths[0], "home:/home/me/100% Videos");
        assert_eq!(paths[1], "temp:/home/me/100% Videos/.hyprland-converter-1");
        assert_eq!(args[args.len() - 2..], ["--", "https://u"]);
    }

    #[test]
    fn a_download_never_replaces_a_file() {
        let dir = temp_dir("keep");
        let done = dir.join("done");
        fs::create_dir_all(&done).unwrap();
        fs::write(dir.join("a [id].mp3"), "mine").unwrap();
        fs::write(done.join("a [id].mp3"), "new").unwrap();

        let saved = keep(&done, &dir, Some(&done.join("a [id].mp3"))).unwrap();
        assert_eq!(saved, Some(dir.join("a [id]-1.mp3")));
        assert_eq!(fs::read_to_string(dir.join("a [id].mp3")).unwrap(), "mine");
        assert_eq!(fs::read_to_string(saved.unwrap()).unwrap(), "new");
        assert_eq!(keep(&dir.join("none"), &dir, None).unwrap(), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn names_the_cause_of_ytdlp_errors() {
        let errors = "WARNING: old\nERROR: [youtube] jNQXAC9IVRw: Video unavailable\n";
        assert_eq!(download_error(errors), "yt-dlp: Video unavailable");
        assert_eq!(download_error("boom\n\n"), "yt-dlp: boom");
        assert_eq!(download_error(""), "yt-dlp: stopped unexpectedly");
    }

    #[test]
    fn finds_translated_download_folders() {
        let home = Path::new("/home/me");
        let find = |text| parse_download_dir(text, home);
        assert_eq!(
            find("# comment\nXDG_DOWNLOAD_DIR=\"$HOME/Letöltések\"\n"),
            Some(home.join("Letöltések"))
        );
        assert_eq!(
            find("XDG_DOWNLOAD_DIR=\"/data/dl\""),
            Some("/data/dl".into())
        );
        assert_eq!(find("XDG_DOWNLOAD_DIR=\"$HOME/\""), None);
        assert_eq!(find("XDG_MUSIC_DIR=\"$HOME/Music\""), None);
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
        let job = Job::default();
        let url = "https://youtu.be/jNQXAC9IVRw";
        let saved = download_to(&dir, LinkAction::Mp4Small, url, &job).unwrap();
        assert!(saved.is_file(), "{} should exist", saved.display());
        assert_eq!(job.fraction(), 1.0);
        let _ = fs::remove_dir_all(&dir);
    }
}
