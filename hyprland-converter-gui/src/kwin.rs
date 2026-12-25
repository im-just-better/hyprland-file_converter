//! KDE Plasma support.
//!
//! KWin shares neither the focused window nor the cursor position with clients,
//! but it runs small scripts on request over D-Bus. A script answers by calling
//! a method back on our connection. Works with Plasma 5 and 6.

use crate::desktop::{Focus, WHEEL_CLASS};
use std::sync::mpsc;
use std::time::Duration;
use zbus::blocking::{Connection, MessageIterator};
use zbus::message::Type;

const REPLY_INTERFACE: &str = "io.github.hyprland_converter.Reply";

const FOCUS_SCRIPT: &str = r#"
const window = workspace.activeWindow || workspace.activeClient;
if (window) reply("window", String(window.resourceClass), String(window.resourceName), String(window.caption));
else reply("none", "", "", "");
"#;

const PLACE_SCRIPT: &str = r#"
const windows = workspace.windowList ? workspace.windowList() : workspace.clientList();
const wheel = windows.find((window) =>
    String(window.resourceClass) === WHEEL_CLASS && (!window.pid || window.pid === PID));
if (wheel) {
    const cursor = workspace.cursorPos;
    const output = workspace.screenAt ? workspace.screenAt(cursor) : wheel.screen;
    const area = workspace.screenAt
        ? workspace.clientArea(KWin.ScreenArea, output, workspace.currentDesktop)
        : workspace.clientArea(KWin.ScreenArea, wheel);
    const { width, height } = wheel.frameGeometry;
    const fit = (value, low, high) => Math.max(low, Math.min(value, high));
    wheel.frameGeometry = {
        x: fit(Math.round(cursor.x - width / 2), area.x, area.x + area.width - width),
        y: fit(Math.round(cursor.y - height / 2), area.y, area.y + area.height - height),
        width, height,
    };
    wheel.keepAbove = true;
}
reply(wheel ? "placed" : "none", "", "", "");
"#;

/// `None` when KWin cannot be reached.
pub fn focus() -> Option<Focus> {
    let [status, class, name, title] = run_script(FOCUS_SCRIPT)?;
    Some(if status == "window" {
        Focus::Window {
            classes: vec![class, name],
            title,
        }
    } else {
        Focus::Nothing
    })
}

/// Whether KWin hands Alt to XWayland, which is how a program without access to
/// the keyboard sees the gestures. `None` when KWin has not said yet.
pub fn forwards_keys() -> Option<bool> {
    let rc = kwinrc();
    let setting = rc
        .as_deref()
        .and_then(|text| ini_value(text, "Xwayland", "XwaylandEavesdrops"));
    forwards(setting, || version(&support_information()?))
}

/// Whether a click is what gives a window the focus.
pub fn focus_follows_clicks() -> bool {
    let rc = kwinrc();
    let policy = rc
        .as_deref()
        .and_then(|text| ini_value(text, "Windows", "FocusPolicy"));
    policy.is_none_or(|policy| policy == "ClickToFocus")
}

fn kwinrc() -> Option<String> {
    std::fs::read_to_string(crate::desktop::config_dir()?.join("kwinrc")).ok()
}

/// The value of a key in a group of an INI file, if it is set to something.
fn ini_value<'a>(text: &'a str, group: &str, key: &str) -> Option<&'a str> {
    let mut inside = false;
    for line in text.lines().map(str::trim) {
        if let Some(name) = line
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
        {
            inside = name == group;
        } else if inside
            && let Some((name, value)) = line.split_once('=')
            && name.trim() == key
        {
            return Some(value.trim()).filter(|value| !value.is_empty());
        }
    }
    None
}

/// What the setting and the version of KWin say. From Plasma 6.1 an unset
/// setting passes the keys on; `None` turns that off, anything else leaves it on.
/// The version is only asked for when the setting does not say.
fn forwards(setting: Option<&str>, version: impl FnOnce() -> Option<(u32, u32)>) -> Option<bool> {
    match setting {
        Some(value) => Some(!value.eq_ignore_ascii_case("none")),
        None => version().map(|version| version >= (6, 1)),
    }
}

/// Major and minor version from the line `KWin version: 6.1.0` of KWin's
/// support information.
fn version(information: &str) -> Option<(u32, u32)> {
    let text = information
        .lines()
        .find_map(|line| line.trim().strip_prefix("KWin version:"))?;
    let mut numbers = text.trim().split('.').map(|part| {
        let digits = part.chars().take_while(char::is_ascii_digit);
        digits.collect::<String>().parse::<u32>().ok()
    });
    Some((numbers.next()??, numbers.next()??))
}

fn support_information() -> Option<String> {
    let connection = Connection::session().ok()?;
    let reply = connection
        .call_method(
            Some("org.kde.KWin"),
            "/KWin",
            Some("org.kde.KWin"),
            "supportInformation",
            &(),
        )
        .ok()?;
    reply.body().deserialize::<String>().ok()
}

/// Moves the wheel under the cursor. False while the window does not exist yet.
pub fn place_wheel(_size: f32) -> bool {
    run_script(PLACE_SCRIPT).is_some_and(|[status, ..]| status == "placed")
}

fn run_script(body: &str) -> Option<[String; 4]> {
    let connection = Connection::session().ok()?;
    let address = connection.unique_name()?.to_string();
    let pid = std::process::id();
    let script = format!(
        "const WHEEL_CLASS = {WHEEL_CLASS:?};\n\
         const PID = {pid};\n\
         const reply = (a, b, c, d) => callDBus({address:?}, \"/\", {REPLY_INTERFACE:?}, \"Reply\", a, b, c, d);\n\
         {body}"
    );

    // The name must be unique: KWin refuses to load the same plugin twice.
    let name = format!(
        "hyprland-converter-{}-{}",
        std::process::id(),
        address.replace([':', '.'], "-")
    );
    let file = crate::daemon::runtime_dir().join(format!("{name}.js"));
    std::fs::write(&file, script).ok()?;

    // Listen before running, so the answer cannot be missed.
    let messages = MessageIterator::from(&connection);
    let (sender, replies) = mpsc::channel();
    std::thread::spawn(move || {
        for message in messages.flatten() {
            let header = message.header();
            if header.message_type() == Type::MethodCall
                && header
                    .interface()
                    .is_some_and(|name| name == REPLY_INTERFACE)
                && let Ok((a, b, c, d)) = message
                    .body()
                    .deserialize::<(String, String, String, String)>()
            {
                let _ = sender.send([a, b, c, d]);
                return;
            }
        }
    });

    let call = |path: &str, interface: &str, method: &str, arguments: &[&str]| {
        let destination = Some("org.kde.KWin");
        let interface = Some(interface);
        match arguments {
            [] => connection.call_method(destination, path, interface, method, &()),
            [one] => connection.call_method(destination, path, interface, method, one),
            [one, two, ..] => {
                connection.call_method(destination, path, interface, method, &(*one, *two))
            }
        }
        .ok()
    };
    const SCRIPTING: &str = "org.kde.kwin.Scripting";

    let loaded = call(
        "/Scripting",
        SCRIPTING,
        "loadScript",
        &[&file.to_string_lossy(), &name],
    );
    let reply = loaded
        .and_then(|message| message.body().deserialize::<i32>().ok())
        .filter(|id| *id >= 0)
        .and_then(|id| {
            // Plasma 6 and Plasma 5 publish the script at different paths.
            [format!("/Scripting/Script{id}"), format!("/{id}")]
                .iter()
                .any(|path| call(path, "org.kde.kwin.Script", "run", &[]).is_some())
                .then(|| replies.recv_timeout(Duration::from_millis(800)).ok())
                .flatten()
        });

    call("/Scripting", SCRIPTING, "unloadScript", &[&name]);
    let _ = std::fs::remove_file(file);
    reply
}

#[cfg(test)]
mod tests {
    use super::*;

    const INFORMATION: &str = "Version\n=======\nKWin version: 6.8.0\nQt Version: 6.9\n";

    #[test]
    fn reads_the_version_of_kwin() {
        assert_eq!(version(INFORMATION), Some((6, 8)));
        assert_eq!(version("KWin version: 5.27.11\n"), Some((5, 27)));
        assert_eq!(version("KWin version: 6.1.0-beta2"), Some((6, 1)));
        assert_eq!(version("Qt Version: 6.9\n"), None);
        assert_eq!(version("KWin version: unknown"), None);
    }

    #[test]
    fn passes_keys_on_from_plasma_6_1_unless_told_not_to() {
        let asked = |setting, found| forwards(setting, || found);
        assert_eq!(asked(None, Some((5, 27))), Some(false));
        assert_eq!(asked(None, Some((6, 0))), Some(false));
        assert_eq!(asked(None, Some((6, 1))), Some(true));
        assert_eq!(asked(None, Some((6, 8))), Some(true));
        // KWin did not answer: not known, ask again later.
        assert_eq!(asked(None, None), None);
        assert_eq!(asked(Some("None"), Some((6, 8))), Some(false));
        assert_eq!(asked(Some("Combinations"), Some((6, 8))), Some(true));
        assert_eq!(asked(Some("All"), None), Some(true));
        // The setting is enough: KWin is not asked.
        assert_eq!(forwards(Some("None"), || panic!("asked")), Some(false));
    }

    #[test]
    fn reads_values_of_kwinrc() {
        let rc = "[Windows]\nFocusPolicy=FocusFollowsMouse\n\n[Xwayland]\n\
                  Scale=1\nXwaylandEavesdrops = Combinations\n[Other]\nXwaylandEavesdrops=None\n";
        assert_eq!(
            ini_value(rc, "Xwayland", "XwaylandEavesdrops"),
            Some("Combinations")
        );
        assert_eq!(
            ini_value(rc, "Windows", "FocusPolicy"),
            Some("FocusFollowsMouse")
        );
        assert_eq!(ini_value(rc, "Windows", "Missing"), None);
        assert_eq!(ini_value(rc, "Nowhere", "FocusPolicy"), None);
        assert_eq!(
            ini_value(
                "[Xwayland]\nXwaylandEavesdrops=\n",
                "Xwayland",
                "XwaylandEavesdrops"
            ),
            None
        );
    }
}
