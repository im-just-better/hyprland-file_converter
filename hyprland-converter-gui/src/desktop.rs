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
//! | niri                           | foreign-toplevel | virtual-keyboard | overlay, IPC |
//! | labwc, river, Wayfire, …       | foreign-toplevel | virtual-keyboard | overlay, X11 |
//! | KDE Plasma                     | KWin script      | uinput           | KWin script |
//! | GNOME, COSMIC, others          | unknown          | not attempted    | automatic |
//!
//! "Overlay" finds the cursor with an invisible layer-shell surface. "X11" means
//! the wheel positions itself, which only XWayland windows can do. "Automatic"
//! leaves the position to the compositor. When the focus is unknown
//! nothing is typed, because Ctrl+C would interrupt a focused terminal; the
//! caller then uses a file the user has copied.

use crate::{input, kwin, wayland};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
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
    Niri,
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
        } else if set("NIRI_SOCKET") {
            Self::Niri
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
        Desktop::Niri | Desktop::Sway | Desktop::Other => None,
    };
    focus.unwrap_or_else(wayland::focus)
}

/// Types Ctrl+C into the focused window. `allowed` says whether that is a file
/// manager; it is asked again right before typing, because the focus may have
/// moved since it was looked at.
pub fn send_copy(allowed: impl Fn() -> bool) -> bool {
    allowed()
        && ((Desktop::current() == Desktop::Hyprland && hyprland_copy())
            || wayland::send_copy()
            || input::send_copy(&allowed))
}

/// True when the Alt gestures are already handled by the compositor binds that
/// `install-integration.sh` writes for Hyprland.
pub fn has_compositor_gestures() -> bool {
    Desktop::current() == Desktop::Hyprland
        && config_dir().is_some_and(|dir| dir.join("hypr/hyprland-converter.lua").is_file())
}

/// `$XDG_CONFIG_HOME`, or `~/.config`.
pub fn config_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
}

pub fn is_kde() -> bool {
    Desktop::current() == Desktop::Kde
}

/// Whether the focus moves only when a window is clicked, so that losing it
/// means a click outside. On the compositors that also move it with the mouse
/// it means nothing.
pub fn focus_follows_clicks() -> bool {
    match Desktop::current() {
        Desktop::Kde => kwin::focus_follows_clicks(),
        Desktop::Other => true,
        Desktop::Hyprland | Desktop::Niri | Desktop::Sway => false,
    }
}

/// The cursor and the output it is on.
#[derive(Clone, Debug, PartialEq)]
pub struct Cursor {
    /// Name of the output, such as `DP-1`. Empty when unknown.
    pub output: String,
    /// Bounds of the output in layout coordinates.
    pub area: Area,
    /// Cursor position in layout coordinates.
    pub x: f32,
    pub y: f32,
}

impl Cursor {
    /// Top-left corner, in layout coordinates, for a wheel of this size.
    pub fn wheel_position(&self, size: f32) -> [f32; 2] {
        self.area.fit(size, self.x, self.y)
    }
}

/// Finds the cursor. Call it before the wheel opens, because the wheel would
/// cover the overlay. `None` on desktops that place the wheel by themselves.
pub fn cursor() -> Option<Cursor> {
    match Desktop::current() {
        Desktop::Hyprland => hyprland_cursor(),
        Desktop::Niri | Desktop::Other => wayland::cursor(),
        Desktop::Sway | Desktop::Kde => None,
    }
}

/// Floats the freshly opened wheel under the cursor. Wayland windows cannot
/// position themselves, so this asks the compositor, retrying until the window
/// has been mapped. Returns false on desktops without such an interface.
pub fn place_wheel(size: f32, cursor: Option<Cursor>) -> bool {
    let place: Box<dyn Fn(f32) -> bool + Send> = match (Desktop::current(), cursor) {
        (Desktop::Hyprland, _) => Box::new(hyprland_place),
        (Desktop::Sway, _) => Box::new(sway_place),
        (Desktop::Kde, _) => Box::new(kwin::place_wheel),
        (Desktop::Niri, Some(cursor)) => Box::new(move |size| niri_place(size, &cursor)),
        (Desktop::Niri, None) | (Desktop::Other, _) => return false,
    };
    std::thread::spawn(move || {
        // Start fast, because the wheel is visible in the wrong place until then.
        let mut pause = Duration::from_millis(1);
        while !place(size) && pause < Duration::from_millis(500) {
            std::thread::sleep(pause);
            pause = pause * 5 / 4;
        }
    });
    true
}

/// Whether a window with this pid belongs to another wheel of ours, which may
/// still be converting when a new one opens. The pid of a window is not always
/// that of its program (on niri, XWayland windows report xwayland-satellite),
/// so it counts only when it runs the same program as this one.
fn is_other_wheel(pid: &Value) -> bool {
    let Some(pid) = pid.as_u64().filter(|pid| *pid > 0) else {
        return false;
    };
    if pid == u64::from(std::process::id()) {
        return false;
    }
    let name = |path: String| {
        std::fs::read_link(path)
            .ok()?
            .file_name()
            .map(ToOwned::to_owned)
    };
    match (
        name(format!("/proc/{pid}/exe")),
        name("/proc/self/exe".into()),
    ) {
        (Some(other), Some(own)) => other == own,
        _ => false,
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Area {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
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

fn hyprland_cursor() -> Option<Cursor> {
    let cursor = hyprland_json("cursorpos")?;
    let (x, y) = (cursor["x"].as_f64()? as f32, cursor["y"].as_f64()? as f32);
    let monitors = hyprland_json("monitors")?;
    let area = monitors
        .as_array()?
        .iter()
        .filter_map(hyprland_monitor_area)
        .find(|area| area.contains(x, y))?;
    Some(Cursor {
        output: String::new(),
        area,
        x,
        y,
    })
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
    let Some(cursor) = hyprland_cursor() else {
        return false;
    };
    let Some(address) = hyprland_json("clients")
        .as_ref()
        .and_then(hyprland_own_address)
    else {
        return false;
    };
    let [x, y] = cursor.wheel_position(size);
    // By address: an older wheel has the same class.
    let window = format!("address:{address}");
    hyprland_dispatch(
        &format!("hl.dsp.window.float({{ window = \"{window}\", action = \"enable\" }})"),
        &format!("setfloating {window}"),
    ) && hyprland_dispatch(
        &format!(
            "hl.dsp.window.move({{ window = \"{window}\", x = {x:.0}, y = {y:.0}, relative = false }})"
        ),
        &format!("movewindowpixel exact {x:.0} {y:.0},{window}"),
    ) && hyprland_wheel_is_at(&address, x, y)
}

/// The address of the wheel that this process opened, skipping older ones.
fn hyprland_own_address(clients: &Value) -> Option<String> {
    clients
        .as_array()?
        .iter()
        .find(|client| client["class"] == WHEEL_CLASS && !is_other_wheel(&client["pid"]))?["address"]
        .as_str()
        .map(str::to_owned)
}

/// Dispatchers also report success before the window exists, so check.
fn hyprland_wheel_is_at(address: &str, x: f32, y: f32) -> bool {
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
                client["address"] == address
                    && close(&client["at"][0], x)
                    && close(&client["at"][1], y)
            })
        })
}

// ---------------------------------------------------------------------------
// niri
// ---------------------------------------------------------------------------

/// Sends one request and returns the `Ok` part of the reply.
fn niri_request(request: &Value) -> Option<Value> {
    let mut stream = UnixStream::connect(std::env::var_os("NIRI_SOCKET")?).ok()?;
    stream
        .set_read_timeout(Some(Duration::from_millis(500)))
        .ok()?;
    stream.write_all(format!("{request}\n").as_bytes()).ok()?;
    let mut reply = String::new();
    BufReader::new(stream).read_line(&mut reply).ok()?;
    let reply: Value = serde_json::from_str(&reply).ok()?;
    reply.get("Ok").cloned()
}

fn niri_wheel() -> Option<Value> {
    let windows = niri_request(&json!("Windows"))?;
    newest_niri_wheel(windows["Windows"].as_array()?).cloned()
}

/// The wheel that this process opened: the newest, as ids only grow.
fn newest_niri_wheel(windows: &[Value]) -> Option<&Value> {
    windows
        .iter()
        .filter(|window| window["app_id"] == WHEEL_CLASS && !is_other_wheel(&window["pid"]))
        .max_by_key(|window| window["id"].as_u64())
}

fn niri_place(size: f32, cursor: &Cursor) -> bool {
    let Some(id) = niri_wheel().and_then(|window| window["id"].as_u64()) else {
        return false;
    };
    let act = |action: Value| niri_request(&json!({ "Action": action })).is_some();

    // The wheel opens on the focused output, which may not have the cursor.
    act(json!({ "MoveWindowToMonitor": { "id": id, "output": cursor.output } }));
    act(json!({ "MoveWindowToFloating": { "id": id } }));

    // Absolute positions exclude bars, but windows report theirs including
    // them. Moving by the difference avoids having to know the bars.
    let Some([left, top]) = niri_wheel().as_ref().and_then(niri_window_position) else {
        return false;
    };
    let [x, y] = cursor.wheel_position(size);
    act(json!({ "MoveFloatingWindow": {
        "id": id,
        "x": { "AdjustFixed": x - cursor.area.x - left },
        "y": { "AdjustFixed": y - cursor.area.y - top },
    } }))
}

/// Position on the output. Missing for tiled windows.
fn niri_window_position(window: &Value) -> Option<[f32; 2]> {
    let layout = &window["layout"];
    let along = |axis: usize| {
        let part = |name: &str| layout[name][axis].as_f64();
        Some((part("tile_pos_in_workspace_view")? + part("window_offset_in_tile")?) as f32)
    };
    Some([along(0)?, along(1)?])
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
    let Some(id) = swaymsg(&["-t", "get_tree"])
        .as_ref()
        .and_then(sway_wheel_node)
        .and_then(|node| node["id"].as_u64())
    else {
        return false;
    };
    // By container: an older wheel has the same app id.
    let criteria = format!("[con_id={id}]");
    if swaymsg(&[&format!(
        "{criteria} floating enable, border none, move position cursor"
    )])
    .is_none()
    {
        return false;
    }

    // "move position cursor" can push the wheel over the edge of the output.
    if let (Some(tree), Some(outputs)) = (
        swaymsg(&["-t", "get_tree"]),
        swaymsg(&["-t", "get_outputs"]),
    ) && let Some(window) = sway_wheel_node(&tree).and_then(|node| sway_area(&node["rect"]))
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

/// The wheel that this process opened. XWayland windows have a class, native
/// ones an app id.
fn sway_wheel_node(node: &Value) -> Option<&Value> {
    if (node["app_id"] == WHEEL_CLASS || node["window_properties"]["class"] == WHEEL_CLASS)
        && !is_other_wheel(&node["pid"])
    {
        return Some(node);
    }
    ["nodes", "floating_nodes"]
        .iter()
        .filter_map(|name| node[*name].as_array())
        .flatten()
        .find_map(sway_wheel_node)
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn reads_niri_window_positions() {
        let floating = json!({"layout": {
            "tile_pos_in_workspace_view": [520.0, 220.5], "window_offset_in_tile": [2.0, 2.0]
        }});
        assert_eq!(niri_window_position(&floating), Some([522.0, 222.5]));
        let tiled = json!({"layout": {
            "tile_pos_in_workspace_view": null, "window_offset_in_tile": [0.0, 0.0]
        }});
        assert_eq!(niri_window_position(&tiled), None);
    }

    #[test]
    fn finds_the_wheel_in_the_sway_tree() {
        let rect = json!({"x": 1, "y": 2, "width": 560, "height": 560});
        for wheel in [
            json!({"app_id": WHEEL_CLASS, "rect": rect}),
            json!({"app_id": null, "window_properties": {"class": WHEEL_CLASS}, "rect": rect}),
        ] {
            let tree = json!({"nodes": [{"nodes": [], "floating_nodes": [wheel]}]});
            let node = sway_wheel_node(&tree).unwrap();
            assert_eq!(sway_area(&node["rect"]).unwrap().x, 1.0);
        }
        assert!(sway_wheel_node(&json!({"nodes": []})).is_none());
    }

    /// A process that counts as another wheel: a program of the same name.
    struct OtherWheel(std::process::Child, PathBuf);

    impl OtherWheel {
        fn start(tag: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("hyprland-converter-{tag}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let exe = dir.join(std::env::current_exe().unwrap().file_name().unwrap());
            std::fs::copy("/bin/sleep", &exe).unwrap();
            // A program that another test forks at this moment still holds the
            // copy open for writing, which makes the start fail for a moment.
            let child = (0..100)
                .find_map(|_| {
                    Command::new(&exe).arg("20").spawn().ok().or_else(|| {
                        std::thread::sleep(Duration::from_millis(20));
                        None
                    })
                })
                .expect("the copy of sleep starts");
            Self(child, dir)
        }

        fn pid(&self) -> u32 {
            self.0.id()
        }
    }

    impl Drop for OtherWheel {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
            let _ = std::fs::remove_dir_all(&self.1);
        }
    }

    #[test]
    fn recognises_other_wheels_by_their_program() {
        let other = OtherWheel::start("pid");
        assert!(is_other_wheel(&json!(other.pid())));
        assert!(!is_other_wheel(&json!(std::process::id())));
        assert!(!is_other_wheel(&json!(0)));
        assert!(!is_other_wheel(&json!(-1)));
        assert!(!is_other_wheel(&Value::Null));
        // Another program, such as xwayland-satellite on niri.
        assert!(!is_other_wheel(&json!(1)));
    }

    #[test]
    fn skips_older_wheels_when_two_are_open() {
        let other = OtherWheel::start("two");
        let old = json!(other.pid());
        let ours = json!(std::process::id());

        let clients = json!([
            {"class": WHEEL_CLASS, "pid": old, "address": "0x1"},
            {"class": "kitty", "pid": ours, "address": "0x2"},
            {"class": WHEEL_CLASS, "pid": ours, "address": "0x3"},
        ]);
        assert_eq!(hyprland_own_address(&clients).as_deref(), Some("0x3"));
        assert_eq!(hyprland_own_address(&json!([clients[0]])), None);

        let windows = [
            json!({"app_id": WHEEL_CLASS, "pid": old, "id": 9}),
            json!({"app_id": WHEEL_CLASS, "pid": ours, "id": 4}),
            json!({"app_id": WHEEL_CLASS, "pid": ours, "id": 7}),
        ];
        assert_eq!(newest_niri_wheel(&windows).unwrap()["id"], 7);
        assert!(newest_niri_wheel(&windows[..1]).is_none());

        let rect = json!({"x": 1, "y": 2, "width": 560, "height": 560});
        let tree = json!({"nodes": [{"nodes": [], "floating_nodes": [
            {"app_id": WHEEL_CLASS, "pid": old, "id": 10, "rect": rect},
            {"app_id": WHEEL_CLASS, "pid": ours, "id": 11, "rect": rect},
        ]}]});
        assert_eq!(sway_wheel_node(&tree).unwrap()["id"], 11);
    }
}
