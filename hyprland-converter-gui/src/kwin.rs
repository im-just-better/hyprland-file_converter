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
