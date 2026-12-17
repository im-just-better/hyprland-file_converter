//! Everything that differs between Wayland desktops.
//!
//! Wayland has no common way to ask which window is focused, to type into it,
//! or to place a window at the cursor. Each task uses the desktop's own
//! interface when it has one and a widely shared protocol otherwise:
//!
//! | desktop                        | focus            | Ctrl+C           | placement |
//! |--------------------------------|------------------|------------------|-----------|
//! | Hyprland                       | IPC              | IPC              | IPC       |
//! | Sway                           | foreign-toplevel | virtual-keyboard | IPC       |
//! | niri, labwc, river, Wayfire, … | foreign-toplevel | virtual-keyboard | automatic |
//! | KDE Plasma                     | KWin script      | uinput           | KWin script |
//! | GNOME, COSMIC, others          | unknown          | not attempted    | automatic |
//!
//! "Automatic" leaves the position to the compositor. When the focus is unknown
//! nothing is typed, because Ctrl+C would interrupt a focused terminal; the
//! caller then uses a file the user has copied.

use crate::{input, kwin, wayland};
use serde_json::Value;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

/// App id / window class of the wheel, shared with the compositor rules.
pub const WHEEL_CLASS: &str = "hyprland-converter-wheel";

#[derive(Debug, PartialEq)]
pub enum Focus {
    Window {
        classes: Vec<String>,
        title: String,
    },
    /// The desktop works, but no window has the focus.
    Nothing,
    /// The desktop does not tell.
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Desktop {
    Hyprland,
    Sway,
    Kde,
    Other,
}

impl Desktop {
    fn current() -> Self {
        let set = |name| std::env::var_os(name).is_some_and(|value| !value.is_empty());
        let names = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
        if set("HYPRLAND_INSTANCE_SIGNATURE") {
            Self::Hyprland
        } else if set("SWAYSOCK") {
            Self::Sway
        } else if names
            .split(':')
            .any(|name| name.eq_ignore_ascii_case("kde"))
        {
            Self::Kde
        } else {
            Self::Other
        }
    }
}

pub fn focus() -> Focus {
    let focus = match Desktop::current() {
        Desktop::Hyprland => hyprland_focus(),
        Desktop::Kde => kwin::focus(),
        Desktop::Sway | Desktop::Other => None,
    };
    focus.unwrap_or_else(wayland::focus)
}

/// Types Ctrl+C into the focused window. Only call this for file managers.
pub fn send_copy() -> bool {
    (Desktop::current() == Desktop::Hyprland && hyprland_copy())
        || wayland::send_copy()
        || input::send_copy()
}

/// True when the Alt gestures are already handled by the compositor binds that
/// `install-integration.sh` writes for Hyprland.
pub fn has_compositor_gestures() -> bool {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")));
    Desktop::current() == Desktop::Hyprland
        && config.is_some_and(|dir| dir.join("hypr/hyprland-converter.lua").is_file())
}

/// Where an X11 window of this size should open, if the cursor is known.
pub fn initial_position(size: f32) -> Option<[f32; 2]> {
    (Desktop::current() == Desktop::Hyprland)
        .then(|| hyprland_position(size))
        .flatten()
}

/// Floats the freshly opened wheel under the cursor. Wayland windows cannot
/// position themselves, so this asks the compositor, retrying until the window
/// has been mapped. Does nothing on desktops without such an interface.
pub fn place_wheel(size: f32) {
    let place: fn(f32) -> bool = match Desktop::current() {
        Desktop::Hyprland => hyprland_place,
        Desktop::Sway => sway_place,
        Desktop::Kde => kwin::place_wheel,
        Desktop::Other => return,
    };
    std::thread::spawn(move || {
        for _ in 0..25 {
            if place(size) {
                return;
            }
            std::thread::sleep(Duration::from_millis(40));
        }
    });
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Area {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
}

impl Area {
    fn contains(&self, x: f32, y: f32) -> bool {
        (self.x..self.x + self.width).contains(&x) && (self.y..self.y + self.height).contains(&y)
    }

    /// Top-left corner of a square centered on a point but kept inside.
    fn fit(&self, size: f32, x: f32, y: f32) -> [f32; 2] {
        [
            (x - size / 2.0).clamp(self.x, (self.x + self.width - size).max(self.x)),
            (y - size / 2.0).clamp(self.y, (self.y + self.height - size).max(self.y)),
        ]
    }
}

// ---------------------------------------------------------------------------
// Hyprland
// ---------------------------------------------------------------------------

/// Talks to the compositor socket directly; this is what `hyprctl` does, minus
/// a process launch per request.
fn hyprland_request(request: &str) -> Option<String> {
    let signature = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE")?;
    let path = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?)
        .join("hypr")
        .join(signature)
        .join(".socket.sock");
    let mut stream = UnixStream::connect(path).ok()?;
    stream
        .set_read_timeout(Some(Duration::from_millis(500)))
        .ok()?;
    stream.write_all(request.as_bytes()).ok()?;
    let mut reply = String::new();
    stream.read_to_string(&mut reply).ok()?;
    Some(reply)
}

fn hyprland_json(request: &str) -> Option<Value> {
    serde_json::from_str(&hyprland_request(&format!("j/{request}"))?).ok()
}

/// Runs a dispatcher written for Lua configs, or its older equivalent.
fn hyprland_dispatch(lua: &str, classic: &str) -> bool {
    [lua, classic].iter().any(|command| {
        hyprland_request(&format!("dispatch {command}")).is_some_and(|reply| reply.trim() == "ok")
    })
}

fn hyprland_focus() -> Option<Focus> {
    let window = hyprland_json("activewindow")?;
    let field = |name: &str| window[name].as_str().unwrap_or_default().to_string();
    let classes = vec![field("class"), field("initialClass")];
    Some(if classes.iter().all(String::is_empty) {
        Focus::Nothing
    } else {
        Focus::Window {
            classes,
            title: field("title"),
        }
    })
}

fn hyprland_copy() -> bool {
    hyprland_dispatch(
        "hl.dsp.send_shortcut({ mods = \"CTRL\", key = \"C\" })",
        "sendshortcut CTRL,C,activewindow",
    )
}

fn hyprland_position(size: f32) -> Option<[f32; 2]> {
    let cursor = hyprland_json("cursorpos")?;
    let (x, y) = (cursor["x"].as_f64()? as f32, cursor["y"].as_f64()? as f32);
    let monitors = hyprland_json("monitors")?;
    let area = monitors
        .as_array()?
        .iter()
        .filter_map(hyprland_monitor_area)
        .find(|area| area.contains(x, y));
    Some(area.map_or([x - size / 2.0, y - size / 2.0], |area| {
        area.fit(size, x, y)
    }))
}

/// Monitor bounds in layout coordinates: Hyprland reports physical pixels, so
/// undo the scale and swap the sides of rotated monitors.
fn hyprland_monitor_area(monitor: &Value) -> Option<Area> {
    let number = |name: &str| monitor[name].as_f64().map(|value| value as f32);
    let scale = number("scale").filter(|scale| *scale > 0.0).unwrap_or(1.0);
    let (mut width, mut height) = (number("width")? / scale, number("height")? / scale);
    if monitor["transform"].as_u64().unwrap_or(0) % 2 == 1 {
        std::mem::swap(&mut width, &mut height);
    }
    Some(Area {
        x: number("x")?,
        y: number("y")?,
        width,
        height,
    })
}

fn hyprland_place(size: f32) -> bool {
    let Some([x, y]) = hyprland_position(size) else {
        return false;
    };
    let window = format!("class:{WHEEL_CLASS}");
    hyprland_dispatch(
        &format!("hl.dsp.window.float({{ window = \"{window}\", action = \"enable\" }})"),
        &format!("setfloating {window}"),
    ) && hyprland_dispatch(
        &format!(
            "hl.dsp.window.move({{ window = \"{window}\", x = {x:.0}, y = {y:.0}, relative = false }})"
        ),
        &format!("movewindowpixel exact {x:.0} {y:.0},{window}"),
    ) && hyprland_wheel_is_at(x, y)
}

/// Dispatchers also report success before the window exists, so check.
fn hyprland_wheel_is_at(x: f32, y: f32) -> bool {
    let close = |value: &Value, target: f32| {
        value
            .as_f64()
            .is_some_and(|value| (value as f32 - target).abs() <= 2.0)
    };
    hyprland_json("clients")
        .as_ref()
        .and_then(Value::as_array)
        .is_some_and(|clients| {
            clients.iter().any(|client| {
                client["class"] == WHEEL_CLASS
                    && close(&client["at"][0], x)
                    && close(&client["at"][1], y)
            })
        })
}

// ---------------------------------------------------------------------------
// Sway
// ---------------------------------------------------------------------------

fn swaymsg(args: &[&str]) -> Option<Value> {
    let output = Command::new("swaymsg")
        .arg("--raw")
        .args(args)
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success())?;
    serde_json::from_slice(&output.stdout).ok()
}

fn sway_place(size: f32) -> bool {
    // XWayland windows have a class, native ones an app id.
    let Some(criteria) = ["app_id", "class"].into_iter().find_map(|key| {
        let criteria = format!("[{key}=\"^{WHEEL_CLASS}$\"]");
        swaymsg(&[&format!(
            "{criteria} floating enable, border none, move position cursor"
        )])?;
        Some(criteria)
    }) else {
        return false;
    };

    // "move position cursor" can push the wheel over the edge of the output.
    if let (Some(tree), Some(outputs)) = (
        swaymsg(&["-t", "get_tree"]),
        swaymsg(&["-t", "get_outputs"]),
    ) && let Some(window) = sway_wheel_area(&tree)
    {
        let (x, y) = (
            window.x + window.width / 2.0,
            window.y + window.height / 2.0,
        );
        let output = outputs
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|output| sway_area(&output["rect"]))
            .find(|area| area.contains(x, y));
        if let Some([left, top]) = output.map(|area| area.fit(size, x, y))
            && (left - window.x, top - window.y) != (0.0, 0.0)
        {
            swaymsg(&[&format!(
                "{criteria} move absolute position {left:.0} {top:.0}"
            )]);
        }
    }
    true
}

fn sway_area(rect: &Value) -> Option<Area> {
    let number = |name: &str| rect[name].as_f64().map(|value| value as f32);
    Some(Area {
        x: number("x")?,
        y: number("y")?,
        width: number("width")?,
        height: number("height")?,
    })
}

fn sway_wheel_area(node: &Value) -> Option<Area> {
    if node["app_id"] == WHEEL_CLASS || node["window_properties"]["class"] == WHEEL_CLASS {
        return sway_area(&node["rect"]);
    }
    ["nodes", "floating_nodes"]
        .iter()
        .filter_map(|name| node[*name].as_array())
        .flatten()
        .find_map(sway_wheel_area)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn keeps_the_wheel_inside_the_monitor() {
        let area = Area {
            x: 1920.0,
            y: 0.0,
            width: 1280.0,
            height: 720.0,
        };
        assert!(area.contains(1920.0, 0.0));
        assert!(!area.contains(3200.0, 0.0));
        assert_eq!(area.fit(560.0, 2500.0, 360.0), [2220.0, 80.0]);
        assert_eq!(area.fit(560.0, 1930.0, 10.0), [1920.0, 0.0]);
        assert_eq!(area.fit(560.0, 3199.0, 719.0), [2640.0, 160.0]);
        // A monitor smaller than the wheel must not panic.
        assert_eq!(area.fit(900.0, 2500.0, 360.0), [2050.0, 0.0]);
    }

    #[test]
    fn hyprland_monitors_use_layout_coordinates() {
        let monitor = json!({
            "x": 100, "y": 50, "width": 3840, "height": 2160, "scale": 2.0, "transform": 1
        });
        assert_eq!(
            hyprland_monitor_area(&monitor),
            Some(Area {
                x: 100.0,
                y: 50.0,
                width: 1080.0,
                height: 1920.0
            })
        );
    }

    #[test]
    fn finds_the_wheel_in_the_sway_tree() {
        let rect = json!({"x": 1, "y": 2, "width": 560, "height": 560});
        for wheel in [
            json!({"app_id": WHEEL_CLASS, "rect": rect}),
            json!({"app_id": null, "window_properties": {"class": WHEEL_CLASS}, "rect": rect}),
        ] {
            let tree = json!({"nodes": [{"nodes": [], "floating_nodes": [wheel]}]});
            assert_eq!(sway_wheel_area(&tree).unwrap().x, 1.0);
        }
        assert!(sway_wheel_area(&json!({"nodes": []})).is_none());
    }
}
