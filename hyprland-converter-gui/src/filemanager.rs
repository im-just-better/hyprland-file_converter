//! Recognises whether the focused window belongs to a graphical file manager.
//!
//! There is no Wayland protocol for "which file is selected", so the trigger
//! sends Ctrl+C and reads the clipboard. Ctrl+C interrupts programs in a
//! terminal, so it must only ever reach real file managers. Windows are matched
//! by class against, in order:
//!
//!   1. `HYPR_CONVERTER_FILE_MANAGERS`, a comma-separated list from the user;
//!   2. a built-in list of well-known file managers;
//!   3. every installed application whose desktop entry declares the standard
//!      `FileManager` category.
//!
//! Window titles are deliberately ignored: a terminal or browser tab can be
//! called "dolphin" too.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

const USER_LIST_VAR: &str = "HYPR_CONVERTER_FILE_MANAGERS";

/// Full window classes, or the last component of a reverse-DNS class
/// (`dolphin` also matches `org.kde.dolphin`).
const KNOWN: &[&str] = &[
    "caja",
    "com.system76.cosmicfiles",
    "dde-file-manager",
    "dolphin",
    "doublecmd",
    "io.elementary.files",
    "krusader",
    "nautilus",
    "nemo",
    "pcmanfm",
    "pcmanfm-qt",
    "peony",
    "spacefm",
    "thunar",
];

/// True when any of the window's classes belongs to a file manager. Pass both
/// the current and the initial class; some toolkits only set one correctly.
pub fn is_file_manager(classes: &[impl AsRef<str>]) -> bool {
    let classes: Vec<String> = classes
        .iter()
        .map(|class| class.as_ref().trim().to_lowercase())
        .filter(|class| !class.is_empty())
        .collect();
    let user_list = std::env::var(USER_LIST_VAR).unwrap_or_default();

    classes.iter().any(|class| {
        user_list
            .split(',')
            .map(|name| name.trim().to_lowercase())
            .any(|name| name == *class)
            || KNOWN.contains(&class.as_str())
            || KNOWN.contains(&last_component(class))
    }) || {
        // Only scan the disk for windows the fast checks do not know.
        let installed = installed_file_managers(&application_dirs());
        classes.iter().any(|class| installed.contains(class))
    }
}

fn last_component(class: &str) -> &str {
    class.rsplit('.').next().unwrap_or(class)
}

fn application_dirs() -> Vec<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut dirs = Vec::new();
    if let Some(data) = std::env::var_os("XDG_DATA_HOME").filter(|dir| !dir.is_empty()) {
        dirs.push(PathBuf::from(data));
    } else if let Some(home) = &home {
        dirs.push(home.join(".local/share"));
    }
    if let Some(home) = &home {
        dirs.push(home.join(".local/share/flatpak/exports/share"));
    }
    if let Some(data) = std::env::var_os("XDG_DATA_DIRS") {
        dirs.extend(std::env::split_paths(&data).filter(|dir| !dir.as_os_str().is_empty()));
    }
    // Always include the usual places: the AppImage runtime or a minimal
    // session may leave XDG_DATA_DIRS unset or incomplete.
    dirs.extend(
        [
            "/usr/local/share",
            "/usr/share",
            "/var/lib/flatpak/exports/share",
        ]
        .map(PathBuf::from),
    );
    let mut seen = HashSet::new();
    dirs.into_iter()
        .map(|dir| dir.join("applications"))
        .filter(|dir| seen.insert(dir.clone()))
        .collect()
}

/// Window classes that installed file managers may use, in lowercase.
fn installed_file_managers(dirs: &[PathBuf]) -> HashSet<String> {
    let mut classes = HashSet::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for path in entries.flatten().map(|entry| entry.path()) {
            if path.extension().is_some_and(|ext| ext == "desktop")
                && let Ok(text) = std::fs::read_to_string(&path)
            {
                classes.extend(classes_from_entry(&path, &text));
            }
        }
    }
    classes
}

/// Returns the classes a desktop entry's window may have, or nothing when it is
/// not a graphical file manager. Terminal file managers are skipped: their
/// Ctrl+C means quit or interrupt, not copy.
fn classes_from_entry(path: &Path, text: &str) -> Vec<String> {
    let mut file_manager = false;
    let mut startup_class = None;
    let mut executable = None;

    let main_group = text
        .lines()
        .map(str::trim)
        .skip_while(|line| *line != "[Desktop Entry]")
        .skip(1)
        .take_while(|line| !line.starts_with('['));
    for line in main_group {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "Categories" => {
                let mut categories = value.split(';').map(str::trim);
                file_manager = categories.clone().any(|item| item == "FileManager")
                    && !categories.any(|item| matches!(item, "ConsoleOnly" | "TerminalEmulator"));
            }
            "Terminal" if value == "true" => return Vec::new(),
            "StartupWMClass" => startup_class = Some(value.to_lowercase()),
            // `kitty --class yazi -e yazi`: the window is a terminal, whatever
            // class it was given.
            "Exec" if opens_a_terminal(value) => return Vec::new(),
            "Exec" => executable = executable_name(value),
            _ => {}
        }
    }
    if !file_manager {
        return Vec::new();
    }

    let id = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_lowercase());
    [id, startup_class, executable]
        .into_iter()
        .flatten()
        .filter(|class| !class.is_empty())
        .collect()
}

/// Whether any word of an `Exec` line starts a terminal.
fn opens_a_terminal(exec: &str) -> bool {
    const TERMINALS: &[&str] = &[
        "alacritty",
        "foot",
        "footclient",
        "ghostty",
        "gnome-terminal",
        "kgx",
        "kitty",
        "konsole",
        "ptyxis",
        "rio",
        "st",
        "terminator",
        "tilix",
        "urxvt",
        "wezterm",
        "xdg-terminal-exec",
        "xfce4-terminal",
        "xterm",
    ];
    exec.split_whitespace().any(|word| {
        Path::new(word.trim_matches(['"', '\'']))
            .file_name()
            .is_some_and(|name| TERMINALS.iter().any(|terminal| name == *terminal))
    })
}

/// The program name in an `Exec` line. Launchers that merely wrap another
/// program are ignored.
fn executable_name(exec: &str) -> Option<String> {
    const WRAPPERS: &[&str] = &["bash", "env", "flatpak", "sh", "snap"];
    let program = exec.split_whitespace().next()?.trim_matches('"');
    let name = Path::new(program)
        .file_name()?
        .to_string_lossy()
        .to_lowercase();
    (!WRAPPERS.contains(&name.as_str())).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_known_window_classes() {
        for class in [
            "thunar",
            "Thunar",
            "org.gnome.Nautilus",
            "org.kde.dolphin",
            "nemo",
            "pcmanfm-qt",
            "com.system76.CosmicFiles",
        ] {
            assert!(is_file_manager(&[class]), "{class}");
        }
        assert!(is_file_manager(&["", "thunar"]));
    }

    #[test]
    fn never_matches_terminals_or_lookalikes() {
        for class in ["", "kitty", "foot", "code-oss", "dolphin-emu", "firefox"] {
            assert!(!is_file_manager(&[class]), "{class}");
        }
    }

    #[test]
    fn reads_file_managers_from_desktop_entries() {
        let entry = "[Desktop Entry]\nName=Files\nExec=/usr/bin/myfm %U\n\
            StartupWMClass=MyFM-Window\nCategories=Utility;FileManager;\n\
            [Desktop Action new]\nExec=other\nTerminal=true\n";
        assert_eq!(
            classes_from_entry(Path::new("/x/org.example.Files.desktop"), entry),
            ["org.example.files", "myfm-window", "myfm"]
        );
    }

    #[test]
    fn skips_terminal_and_unrelated_desktop_entries() {
        let path = Path::new("/x/app.desktop");
        for entry in [
            "[Desktop Entry]\nExec=yazi %f\nTerminal=true\nCategories=FileManager;\n",
            "[Desktop Entry]\nExec=mc\nCategories=FileManager;ConsoleOnly;\n",
            // Editors can open folders without being file managers.
            "[Desktop Entry]\nExec=code\nMimeType=inode/directory;\nCategories=Development;\n",
        ] {
            assert!(classes_from_entry(path, entry).is_empty(), "{entry}");
        }
        for exec in [
            "kitty --class yazi -e yazi",
            "urxvt -e mc",
            "env A=1 /usr/bin/foot lf",
        ] {
            let entry = format!(
                "[Desktop Entry]\nExec={exec}\nStartupWMClass=yazi\nCategories=FileManager;\n"
            );
            assert!(classes_from_entry(path, &entry).is_empty(), "{exec}");
        }
    }
}
