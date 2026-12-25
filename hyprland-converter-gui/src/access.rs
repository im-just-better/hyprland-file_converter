//! Permission for the Alt gestures with one click.
//!
//! What the daemon needs is read access to the keyboard and mice (when KWin does
//! not hand Alt to XWayland) and, on KDE Plasma, write access to `/dev/uinput`.
//! Both are a udev rule, which only root may add. The tray offers to add them:
//! a question that says what is allowed, then `pkexec` asks for the password.
//! The script that runs as root is made only of constants. It adds to the rules
//! that are already there, so a second run keeps what the first one granted.

use crate::input::Access;
use crate::{desktop, notify, tray};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};

const TITLE: &str = "Hyprland Converter";
/// The name that USAGE.md tells the user to put the rules in by hand.
const RULES_FILE: &str = "/etc/udev/rules.d/60-hyprland-converter.rules";
const MODULES_FILE: &str = "/etc/modules-load.d/hyprland-converter.conf";

const TYPING_RULE: &str =
    r#"KERNEL=="uinput", SUBSYSTEM=="misc", TAG+="uaccess", OPTIONS+="static_node=uinput""#;
/// The mice come with the keyboard: Alt with a mouse button must open nothing.
const KEYBOARD_RULES: [&str; 2] = [
    r#"KERNEL=="event*", SUBSYSTEM=="input", ENV{ID_INPUT_KEYBOARD}=="1", TAG+="uaccess""#,
    r#"KERNEL=="event*", SUBSYSTEM=="input", ENV{ID_INPUT_MOUSE}=="1", TAG+="uaccess""#,
];

/// What is missing for the gestures.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Needs {
    /// No keyboard can be read and XWayland does not pass the keys.
    pub keyboard: bool,
    /// Ctrl+C cannot be typed on KDE Plasma.
    pub typing: bool,
}

impl Needs {
    pub fn any(self) -> bool {
        self.keyboard || self.typing
    }
}

/// What to ask for, and no more: when XWayland works, the keyboard stays closed.
pub fn needs(access: Access, kde: bool, uinput_writable: bool) -> Needs {
    Needs {
        keyboard: access == Access::None,
        typing: kde && !uinput_writable,
    }
}

fn uinput_writable() -> bool {
    use nix::unistd::{AccessFlags, access};
    access("/dev/uinput", AccessFlags::W_OK).is_ok()
}

/// The title and text of the notification at the start, when no key can be seen.
fn notice(access: Access) -> Option<(&'static str, &'static str)> {
    (access == Access::None).then_some((
        "The Alt gestures are off",
        "This desktop does not let the app see the Alt key. \
         Right-click the tray icon and choose “Set up the Alt gestures…”.",
    ))
}

/// What `input::watch_gestures` found: shows the tray item when something is
/// needed, and tells the user when the gestures do not work. May run on a
/// thread of its own, and does not wait.
pub fn report(access: Access) {
    let needs = needs(access, desktop::is_kde(), uinput_writable());
    tray::set_needs(needs);
    if access == Access::None {
        eprintln!(
            "hyprland-converter daemon: no readable keyboard in /dev/input; choose \
             \"Set up the Alt gestures…\" in the tray menu, or bind keys to --trigger and --links"
        );
    }
    if let Some((title, text)) = notice(access) {
        std::thread::spawn(move || notify::notify(title, text));
    }
}

/// The question that comes before the password: what is allowed.
fn question(needs: Needs) -> String {
    let mut parts = Vec::new();
    if needs.keyboard {
        parts.push("read the keyboard");
    }
    if needs.typing {
        parts.push("type keys");
    }
    format!(
        "The Alt gestures need your permission. Every program you run can then {}. \
         Allow it?",
        parts.join(" and ")
    )
}

/// The lines that the rules file needs for these needs.
fn rule_lines(needs: Needs) -> Vec<&'static str> {
    let mut lines = Vec::new();
    if needs.typing {
        lines.push(TYPING_RULE);
    }
    if needs.keyboard {
        lines.extend(KEYBOARD_RULES);
    }
    lines
}

/// The script that root runs. `root` is empty, except in tests that must not
/// touch the system, and `apply` is false there too. Lines are added only when
/// they are missing, which keeps what an earlier run granted.
fn script(needs: Needs, root: &str, apply: bool) -> String {
    let mut script = String::from("set -e\numask 022\n");
    let add = |script: &mut String, file: &str, line: &str| {
        assert!(!line.contains('\''), "a rule that cannot be quoted");
        let file = format!("{root}{file}");
        let folder = file.rsplit_once('/').map_or(".", |(folder, _)| folder);
        script.push_str(&format!(
            "mkdir -p '{folder}'\n\
             grep -qxF -- '{line}' '{file}' 2>/dev/null || printf '%s\n' '{line}' >> '{file}'\n"
        ));
    };
    for line in rule_lines(needs) {
        add(&mut script, RULES_FILE, line);
    }
    if needs.typing {
        add(&mut script, MODULES_FILE, "uinput");
    }
    if apply {
        if needs.typing {
            script.push_str("modprobe uinput || true\n");
        }
        script.push_str("udevadm control --reload\n");
        script.push_str("udevadm trigger --action=change --subsystem-match=input\n");
        if needs.typing {
            script.push_str(
                "udevadm trigger --action=change --subsystem-match=misc --sysname-match=uinput\n",
            );
        }
        script.push_str("udevadm settle\n");
    }
    script
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Done,
    /// Nobody agreed: the dialog was closed.
    Dismissed,
    Failed,
}

/// `pkexec` answers 126 when the dialog was dismissed. `None`: it did not start.
fn outcome(code: Option<i32>) -> Outcome {
    match code {
        Some(0) => Outcome::Done,
        Some(126) => Outcome::Dismissed,
        _ => Outcome::Failed,
    }
}

static RUNNING: AtomicBool = AtomicBool::new(false);

/// Asks, then sets the permission up. Runs on a thread of its own, because the
/// tray must not wait for the dialogs.
pub fn start(needs: Needs) {
    if !needs.any() || RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(move || {
        if set_up(needs) {
            tray::set_needs(Needs::default());
        }
        RUNNING.store(false, Ordering::SeqCst);
    });
}

fn set_up(needs: Needs) -> bool {
    if !agreed(&question(needs)) {
        return false;
    }
    let status = Command::new("pkexec")
        .args(["/bin/sh", "-c", &script(needs, "", true)])
        .stdin(Stdio::null())
        .status();
    match outcome(status.ok().and_then(|status| status.code())) {
        Outcome::Done => {
            notify::notify("The Alt gestures are ready", "Hold or double-tap Alt.");
            true
        }
        Outcome::Dismissed => false,
        Outcome::Failed => {
            notify::notify(
                "Could not set up the Alt gestures",
                "See “Permission for the Alt gestures” in USAGE.md for the commands to run yourself.",
            );
            false
        }
    }
}

/// Whether the user agrees. Without a dialog program the text goes into a
/// notification and the answer is yes: the password dialog still asks.
fn agreed(text: &str) -> bool {
    for (program, arguments) in [
        (
            "zenity",
            vec!["--question", "--title", TITLE, "--text", text],
        ),
        ("kdialog", vec!["--title", TITLE, "--yesno", text]),
    ] {
        if let Ok(status) = Command::new(program)
            .args(arguments)
            .stderr(Stdio::null())
            .status()
        {
            return status.success();
        }
    }
    notify::notify(TITLE, text);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const KEYBOARD: Needs = Needs {
        keyboard: true,
        typing: false,
    };
    const TYPING: Needs = Needs {
        keyboard: false,
        typing: true,
    };
    const BOTH: Needs = Needs {
        keyboard: true,
        typing: true,
    };

    #[test]
    fn asks_for_no_more_than_is_needed() {
        // XWayland works: the keyboard stays closed.
        assert_eq!(needs(Access::XWayland, true, true), Needs::default());
        assert_eq!(needs(Access::XWayland, true, false), TYPING);
        assert_eq!(needs(Access::Keyboard, true, false), TYPING);
        assert_eq!(needs(Access::None, true, false), BOTH);
        assert_eq!(needs(Access::None, true, true), KEYBOARD);
        // Typing is only needed on KDE.
        assert_eq!(needs(Access::None, false, false), KEYBOARD);
        assert_eq!(needs(Access::Keyboard, false, false), Needs::default());
        assert!(!Needs::default().any() && KEYBOARD.any() && TYPING.any());
    }

    #[test]
    fn the_question_says_what_is_allowed() {
        assert!(question(KEYBOARD).contains("can then read the keyboard"));
        assert!(!question(KEYBOARD).contains("type keys"));
        assert!(question(TYPING).contains("can then type keys"));
        assert!(question(BOTH).contains("read the keyboard and type keys"));
    }

    #[test]
    fn tells_the_user_only_when_no_key_can_be_seen() {
        let (title, text) = notice(Access::None).unwrap();
        assert_eq!(title, "The Alt gestures are off");
        assert!(text.contains("Set up the Alt gestures…"));
        assert!(notice(Access::Keyboard).is_none());
        assert!(notice(Access::XWayland).is_none());
    }

    #[test]
    fn the_rules_fit_each_need() {
        let keyboard = rule_lines(KEYBOARD);
        assert_eq!(keyboard.len(), 2);
        assert!(keyboard[0].contains("ID_INPUT_KEYBOARD"));
        assert!(keyboard[1].contains("ID_INPUT_MOUSE"));
        assert!(keyboard.iter().all(|line| line.contains("uaccess")));
        assert_eq!(
            rule_lines(TYPING),
            [
                r#"KERNEL=="uinput", SUBSYSTEM=="misc", TAG+="uaccess", OPTIONS+="static_node=uinput""#
            ]
        );
        assert_eq!(rule_lines(BOTH).len(), 3);
        assert!(rule_lines(Needs::default()).is_empty());
    }

    /// Runs the script in a folder of its own, and returns the two files.
    fn run(root: &std::path::Path, needs: Needs) -> (String, String) {
        let script = script(needs, root.to_str().unwrap(), false);
        let status = Command::new("sh").args(["-c", &script]).status().unwrap();
        assert!(status.success());
        let read = |file: &str| {
            fs::read_to_string(format!("{}{file}", root.display())).unwrap_or_default()
        };
        (read(RULES_FILE), read(MODULES_FILE))
    }

    #[test]
    fn a_second_run_keeps_what_the_first_granted() {
        let root = std::env::temp_dir().join(format!(
            "hyprland-converter-access-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);

        let (rules, modules) = run(&root, TYPING);
        assert_eq!(rules, format!("{TYPING_RULE}\n"));
        assert_eq!(modules, "uinput\n");
        // The keyboard is added to it, and nothing is written twice.
        let (rules, _) = run(&root, KEYBOARD);
        let lines: Vec<_> = rules.lines().collect();
        assert_eq!(lines, [TYPING_RULE, KEYBOARD_RULES[0], KEYBOARD_RULES[1]]);
        let (again, modules) = run(&root, BOTH);
        assert_eq!(again, rules);
        assert_eq!(modules, "uinput\n");
        // The other way round, in a new place.
        let _ = fs::remove_dir_all(&root);
        let (rules, modules) = run(&root, KEYBOARD);
        assert_eq!(rules.lines().count(), 2);
        assert_eq!(modules, "");
        let (rules, _) = run(&root, TYPING);
        assert_eq!(rules.lines().count(), 3);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_script_for_root_is_made_of_constants() {
        for needs in [KEYBOARD, TYPING, BOTH] {
            let script = script(needs, "", true);
            assert!(script.contains(RULES_FILE));
            assert!(script.contains("udevadm control --reload"));
            assert!(script.contains("udevadm settle"));
            assert_eq!(script.contains("modprobe uinput"), needs.typing);
            assert_eq!(script.contains("sysname-match=uinput"), needs.typing);
        }
        // Tests must not reload the rules of the system.
        assert!(!script(BOTH, "/x", false).contains("udevadm"));
    }

    #[test]
    fn tells_a_dismissed_dialog_from_a_failure() {
        assert_eq!(outcome(Some(0)), Outcome::Done);
        assert_eq!(outcome(Some(126)), Outcome::Dismissed);
        assert_eq!(outcome(Some(127)), Outcome::Failed);
        assert_eq!(outcome(Some(1)), Outcome::Failed);
        // pkexec is not installed, or the script was killed.
        assert_eq!(outcome(None), Outcome::Failed);
    }
}
