//! Keyboard access below the compositor, for desktops without better means.
//!
//! * The daemon watches the keyboards for the Alt gestures, because no Wayland
//!   desktop except Hyprland can bind "hold Alt" or "double-tap Alt". Reading
//!   them needs membership of the `input` group. Keys other than Alt are only
//!   used to cancel a gesture; nothing is stored or forwarded. On KDE Plasma
//!   the keys come through XWayland when no keyboard can be read (`xkeys`).
//! * On KDE Plasma Ctrl+C is typed through `/dev/uinput`.
//! * A wheel watches the mouse buttons, to close when the click is outside it.

use evdev::uinput::VirtualDevice;
use evdev::{AttributeSet, Device, EventSummary, InputEvent, KeyCode, KeyEvent};
use nix::sys::inotify::{AddWatchFlags, InitFlags, Inotify};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::{desktop, kwin, xkeys};

const HOLD: Duration = Duration::from_millis(450);
const DOUBLE_TAP: Duration = Duration::from_millis(450);
const DEVICE_DIR: &str = "/dev/input";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gesture {
    Hold,
    DoubleTap,
}

/// Turns raw key events into gestures. Any other key cancels, so Alt+Tab and
/// other shortcuts never open a wheel.
#[derive(Default)]
struct AltTracker {
    pressed_at: Option<Instant>,
    tapped_at: Option<Instant>,
}

impl AltTracker {
    fn key(&mut self, alt: bool, pressed: bool, now: Instant) -> Option<Gesture> {
        match (alt, pressed) {
            (true, true) => self.pressed_at = Some(now),
            (true, false) => {
                self.pressed_at.take()?;
                let double = self
                    .tapped_at
                    .take()
                    .is_some_and(|tap| now.duration_since(tap) <= DOUBLE_TAP);
                if double {
                    return Some(Gesture::DoubleTap);
                }
                self.tapped_at = Some(now);
            }
            (false, true) => *self = Self::default(),
            (false, false) => {}
        }
        None
    }

    fn deadline(&self) -> Option<Instant> {
        self.pressed_at.map(|pressed| pressed + HOLD)
    }

    fn timeout(&mut self) -> Gesture {
        *self = Self::default();
        Gesture::Hold
    }
}

/// `(is Alt, is pressed)` for one key change.
pub type KeyChange = (bool, bool);

/// How the daemon sees the keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// A keyboard can be read in `/dev/input`.
    Keyboard,
    /// KWin passes the keys to XWayland, where they are read.
    XWayland,
    /// There is no way to see the keys.
    None,
}

/// How long to wait for KWin to say whether it passes keys on: it may still be
/// starting when the daemon is.
const KWIN_ANSWER_TRIES: u32 = 10;

/// Calls `on_gesture` for every Alt gesture, on background threads that run
/// forever, and `on_access` once with what can be seen: at once when a keyboard
/// can be read or on a desktop without XWayland keys, otherwise from a thread
/// once KWin has answered. With inotify the threads run anyway, and pick up a
/// keyboard that is plugged in, or becomes readable, later.
pub fn watch_gestures(
    on_gesture: impl Fn(Gesture) + Send + 'static,
    on_access: impl Fn(Access) + Send + 'static,
) {
    let (sender, keys) = mpsc::channel();
    let watched = Arc::new(Mutex::new(HashSet::new()));

    // Watch the directory before listing it, so no device slips in between.
    let hotplug = Inotify::init(InitFlags::IN_CLOEXEC)
        .and_then(|inotify| {
            // udev grants access after creating the node, hence IN_ATTRIB.
            let events = AddWatchFlags::IN_CREATE | AddWatchFlags::IN_ATTRIB;
            inotify.add_watch(DEVICE_DIR, events).map(|_| inotify)
        })
        .ok();

    let readable = std::fs::read_dir(DEVICE_DIR)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| watch_keyboard(&entry.path(), &sender, &watched))
        .count();

    // Connecting would start XWayland on demand on other desktops.
    let through_x = desktop::is_kde();
    if through_x {
        let (sender, watched) = (sender.clone(), watched.clone());
        xkeys::watch(move |change| {
            // A keyboard that is read directly gives every key already.
            if watched.lock().is_ok_and(|known| known.is_empty()) {
                let _ = sender.send(change);
            }
        });
    }
    if readable > 0 {
        on_access(Access::Keyboard);
    } else if through_x {
        std::thread::spawn(move || on_access(xwayland_access()));
    } else {
        on_access(Access::None);
    }
    // Nothing would ever send a key.
    if hotplug.is_none() && !through_x {
        return;
    }

    if let Some(inotify) = hotplug {
        std::thread::spawn(move || {
            while let Ok(events) = inotify.read_events() {
                for name in events.into_iter().filter_map(|event| event.name) {
                    watch_keyboard(&Path::new(DEVICE_DIR).join(name), &sender, &watched);
                }
            }
        });
    }

    std::thread::spawn(move || {
        let mut tracker = AltTracker::default();
        loop {
            let key = match tracker.deadline() {
                Some(deadline) => {
                    keys.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                }
                None => keys.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            let gesture = match key {
                Ok((alt, pressed)) => tracker.key(alt, pressed, Instant::now()),
                // Alt with a mouse button moves or resizes windows.
                Err(RecvTimeoutError::Timeout) => {
                    (!mouse_button_held()).then_some(tracker.timeout())
                }
                Err(RecvTimeoutError::Disconnected) => return,
            };
            if let Some(gesture) = gesture {
                on_gesture(gesture);
            }
        }
    });
}

/// Whether the keys come through XWayland: asks KWin, a few times.
fn xwayland_access() -> Access {
    for attempt in 0..KWIN_ANSWER_TRIES {
        if attempt > 0 {
            std::thread::sleep(Duration::from_secs(1));
        }
        match kwin::forwards_keys() {
            Some(true) => return Access::XWayland,
            Some(false) => return Access::None,
            None => {}
        }
    }
    Access::None
}

/// Starts a reader thread for a keyboard. Returns false for other devices, for
/// unreadable ones, and for keyboards that already have a reader.
fn watch_keyboard(
    path: &Path,
    sender: &Sender<KeyChange>,
    watched: &Arc<Mutex<HashSet<PathBuf>>>,
) -> bool {
    let mut known = watched.lock().unwrap_or_else(|err| err.into_inner());
    if known.contains(path) {
        return false;
    }
    let Some(device) = open_keyboard(path) else {
        return false;
    };
    known.insert(path.to_path_buf());
    drop(known);

    let (path, sender, watched) = (path.to_path_buf(), sender.clone(), watched.clone());
    std::thread::spawn(move || {
        read_keys(device, &sender);
        // Unplugged: allow a new device to take over the name.
        watched
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .remove(&path);
    });
    true
}

fn open_keyboard(path: &Path) -> Option<Device> {
    path.file_name()?.to_str()?.strip_prefix("event")?;
    let device = Device::open(path).ok()?;
    device
        .supported_keys()
        .is_some_and(|keys| keys.contains(KeyCode::KEY_LEFTALT) && keys.contains(KeyCode::KEY_TAB))
        .then_some(device)
}

/// True while a readable mouse has a button down. Asked only once per held Alt,
/// because reading every mouse event would keep the daemon busy.
fn mouse_button_held() -> bool {
    std::fs::read_dir(DEVICE_DIR)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_name().as_encoded_bytes().starts_with(b"event"))
        .filter_map(|entry| Device::open(entry.path()).ok())
        .any(|device| button_held(&device))
}

fn button_held(device: &Device) -> bool {
    const BUTTONS: [KeyCode; 3] = [KeyCode::BTN_LEFT, KeyCode::BTN_RIGHT, KeyCode::BTN_MIDDLE];
    let has_buttons = device
        .supported_keys()
        .is_some_and(|keys| keys.contains(KeyCode::BTN_LEFT));
    has_buttons
        && device
            .get_key_state()
            .is_ok_and(|held| BUTTONS.iter().any(|button| held.contains(*button)))
}

fn read_keys(mut device: Device, sender: &Sender<KeyChange>) {
    while let Ok(events) = device.fetch_events() {
        for event in events {
            // Value 2 is auto-repeat.
            if let EventSummary::Key(_, key, value @ (0 | 1)) = event.destructure()
                && sender
                    .send((key == KeyCode::KEY_LEFTALT, value == 1))
                    .is_err()
            {
                return;
            }
        }
    }
}

/// Types Ctrl+C through a temporary virtual keyboard, if `allowed` still says so
/// once the keys can be typed. Returns false when nothing was typed, such as
/// without write access to `/dev/uinput`.
pub fn send_copy(allowed: &dyn Fn() -> bool) -> bool {
    try_send_copy(allowed).unwrap_or(false)
}

fn try_send_copy(allowed: &dyn Fn() -> bool) -> std::io::Result<bool> {
    let keys = [KeyCode::KEY_LEFTCTRL, KeyCode::KEY_C];
    let mut keyboard = VirtualDevice::builder()?
        .name("Hyprland Converter")
        .with_keys(&AttributeSet::from_iter(keys))?
        .build()?;
    // Desktops need a moment to pick up a new keyboard.
    std::thread::sleep(Duration::from_millis(250));

    // All keyboards share one modifier state here: while Alt is still held the
    // application would see Ctrl+Alt+C.
    if !wait_for_alt_release(Duration::from_secs(5)) {
        return Ok(false);
    }
    // The wait is long enough to switch windows with Alt+Tab.
    if !allowed() {
        return Ok(false);
    }

    let [control, c] = keys;
    for (key, value) in [(control, 1), (c, 1), (c, 0), (control, 0)] {
        let event: InputEvent = *KeyEvent::new(key, value);
        keyboard.emit(&[event])?;
        std::thread::sleep(Duration::from_millis(12));
    }
    Ok(true)
}

/// Waits until Alt is up. False when nothing can tell, which is no reason to
/// type: with Alt down the application would see Ctrl+Alt+C.
fn wait_for_alt_release(timeout: Duration) -> bool {
    let keyboards: Vec<Device> = std::fs::read_dir(DEVICE_DIR)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| open_keyboard(&entry.path()))
        .collect();
    let pause = Duration::from_millis(15);
    if !keyboards.is_empty() {
        let held = || {
            Some(keyboards.iter().any(|keyboard| {
                keyboard
                    .get_key_state()
                    .is_ok_and(|keys| keys.contains(KeyCode::KEY_LEFTALT))
            }))
        };
        return wait_while(held, timeout, pause);
    }
    // uinput may be writable while no keyboard can be read.
    desktop::is_kde() && wait_while(xkeys::alt_held, timeout, pause)
}

/// Polls `held` until it says no, or the time is up. False when it cannot say.
fn wait_while(mut held: impl FnMut() -> Option<bool>, timeout: Duration, pause: Duration) -> bool {
    let start = Instant::now();
    loop {
        match held() {
            None => return false,
            Some(false) => return true,
            Some(true) if start.elapsed() >= timeout => return true,
            Some(true) => std::thread::sleep(pause),
        }
    }
}

/// Calls `on_click` for every press of a mouse button on the mice that can be
/// read, on threads that run for good. Nothing happens without access.
pub fn watch_clicks(on_click: impl Fn() + Send + Sync + 'static) {
    let on_click = Arc::new(on_click);
    for entry in std::fs::read_dir(DEVICE_DIR)
        .into_iter()
        .flatten()
        .flatten()
    {
        let Some(mut device) = open_mouse(&entry.path()) else {
            continue;
        };
        let on_click = on_click.clone();
        std::thread::spawn(move || {
            while let Ok(events) = device.fetch_events() {
                for event in events {
                    if let EventSummary::Key(_, key, value) = event.destructure()
                        && is_click(key, value)
                    {
                        on_click();
                    }
                }
            }
        });
    }
}

fn open_mouse(path: &Path) -> Option<Device> {
    path.file_name()?.to_str()?.strip_prefix("event")?;
    let device = Device::open(path).ok()?;
    device
        .supported_keys()
        .is_some_and(|keys| keys.contains(KeyCode::BTN_LEFT))
        .then_some(device)
}

/// A button going down. Value 2 would be auto-repeat.
fn is_click(key: KeyCode, value: i32) -> bool {
    value == 1 && [KeyCode::BTN_LEFT, KeyCode::BTN_RIGHT, KeyCode::BTN_MIDDLE].contains(&key)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALT: bool = true;
    const OTHER: bool = false;

    /// Feeds `(milliseconds, is Alt, pressed)` events, firing expired deadlines.
    fn gestures(events: &[(u64, bool, bool)]) -> Vec<Gesture> {
        let start = Instant::now();
        let mut tracker = AltTracker::default();
        let mut found = Vec::new();
        for &(at, alt, pressed) in events {
            let now = start + Duration::from_millis(at);
            if tracker.deadline().is_some_and(|deadline| deadline <= now) {
                found.push(tracker.timeout());
            }
            found.extend(tracker.key(alt, pressed, now));
        }
        found
    }

    #[test]
    fn recognises_hold_and_double_tap() {
        assert_eq!(
            gestures(&[(0, ALT, true), (600, ALT, false)]),
            [Gesture::Hold]
        );
        assert_eq!(
            gestures(&[
                (0, ALT, true),
                (80, ALT, false),
                (200, ALT, true),
                (280, ALT, false)
            ]),
            [Gesture::DoubleTap]
        );
    }

    #[test]
    fn ignores_single_slow_and_combined_presses() {
        assert!(gestures(&[(0, ALT, true), (80, ALT, false)]).is_empty());
        // Two taps far apart.
        assert!(
            gestures(&[
                (0, ALT, true),
                (80, ALT, false),
                (900, ALT, true),
                (980, ALT, false)
            ])
            .is_empty()
        );
        // Alt+Tab, even when Alt stays down for long.
        assert!(
            gestures(&[
                (0, ALT, true),
                (100, OTHER, true),
                (150, OTHER, false),
                (900, ALT, false)
            ])
            .is_empty()
        );
        // Typing between two taps.
        assert!(
            gestures(&[
                (0, ALT, true),
                (50, ALT, false),
                (100, OTHER, true),
                (150, ALT, true),
                (200, ALT, false)
            ])
            .is_empty()
        );
    }

    /// Feeds `(milliseconds, X keycode, pressed, repeat)` as XWayland gives them.
    fn gestures_from_x(events: &[(u64, u32, bool, bool)]) -> Vec<Gesture> {
        let changes: Vec<_> = events
            .iter()
            .filter_map(|&(at, code, pressed, repeat)| {
                let (alt, pressed) = xkeys::key_change(code, pressed, repeat)?;
                Some((at, alt, pressed))
            })
            .collect();
        gestures(&changes)
    }

    #[test]
    fn keys_from_xwayland_make_the_same_gestures() {
        const ALT_KEY: u32 = 64;
        const TAB_KEY: u32 = 23;
        // The repeats of a held key must not start the hold again.
        assert_eq!(
            gestures_from_x(&[
                (0, ALT_KEY, true, false),
                (300, ALT_KEY, true, true),
                (500, ALT_KEY, true, true),
                (700, ALT_KEY, false, false)
            ]),
            [Gesture::Hold]
        );
        assert_eq!(
            gestures_from_x(&[
                (0, ALT_KEY, true, false),
                (80, ALT_KEY, false, false),
                (200, ALT_KEY, true, false),
                (280, ALT_KEY, false, false)
            ]),
            [Gesture::DoubleTap]
        );
        // Alt+Tab: the other key reaches us while Alt is down, and cancels.
        assert!(
            gestures_from_x(&[
                (0, ALT_KEY, true, false),
                (100, TAB_KEY, true, false),
                (150, TAB_KEY, false, false),
                (900, ALT_KEY, false, false)
            ])
            .is_empty()
        );
    }

    #[test]
    fn waits_for_alt_to_go_up_unless_nothing_can_tell() {
        let none = Duration::ZERO;
        let mut answers = [Some(true), Some(true), Some(false)].into_iter();
        assert!(wait_while(
            || answers.next().unwrap(),
            Duration::from_secs(60),
            none
        ));
        assert_eq!(answers.next(), None);
        // Nobody can say whether Alt is down: Ctrl+C is not typed.
        assert!(!wait_while(|| None, Duration::from_secs(60), none));
        // It went on for too long: type anyway, as before.
        assert!(wait_while(|| Some(true), none, none));
        // The keyboard stopped answering in the middle.
        let mut answers = [Some(true), None].into_iter();
        assert!(!wait_while(
            || answers.next().unwrap(),
            Duration::from_secs(60),
            none
        ));
    }

    #[test]
    fn a_click_is_a_button_going_down() {
        assert!(is_click(KeyCode::BTN_LEFT, 1));
        assert!(is_click(KeyCode::BTN_RIGHT, 1));
        assert!(is_click(KeyCode::BTN_MIDDLE, 1));
        assert!(!is_click(KeyCode::BTN_LEFT, 0));
        assert!(!is_click(KeyCode::BTN_LEFT, 2));
        assert!(!is_click(KeyCode::KEY_A, 1));
        assert!(!is_click(KeyCode::BTN_TOUCH, 1));
    }

    /// Creates a real keyboard and grabs it, so the running desktop never sees
    /// the keys.
    #[test]
    #[ignore = "needs access to /dev/uinput and /dev/input"]
    fn reads_a_real_keyboard_device() {
        let keys = [KeyCode::KEY_LEFTALT, KeyCode::KEY_TAB];
        let mut keyboard = VirtualDevice::builder()
            .unwrap()
            .name("Hyprland Converter test")
            .with_keys(&AttributeSet::from_iter(keys))
            .unwrap()
            .build()
            .unwrap();
        let path = keyboard
            .enumerate_dev_nodes_blocking()
            .unwrap()
            .flatten()
            .next()
            .unwrap();
        std::thread::sleep(Duration::from_millis(500));
        let mut device = open_keyboard(&path).expect("readable keyboard");
        device.grab().expect("exclusive access");

        let (sender, received) = mpsc::channel();
        std::thread::spawn(move || read_keys(device, &sender));
        for (key, value) in [(keys[0], 1), (keys[1], 1), (keys[1], 0), (keys[0], 0)] {
            let event: InputEvent = *KeyEvent::new(key, value);
            keyboard.emit(&[event]).unwrap();
        }
        let next = || received.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            [next(), next(), next(), next()],
            [(true, true), (false, true), (false, false), (true, false)]
        );
    }

    #[test]
    #[ignore = "needs access to /dev/uinput and /dev/input"]
    fn notices_a_held_mouse_button() {
        let mut mouse = VirtualDevice::builder()
            .unwrap()
            .name("Hyprland Converter test mouse")
            .with_keys(&AttributeSet::from_iter([KeyCode::BTN_LEFT]))
            .unwrap()
            .build()
            .unwrap();
        let path = mouse
            .enumerate_dev_nodes_blocking()
            .unwrap()
            .flatten()
            .next()
            .unwrap();
        std::thread::sleep(Duration::from_millis(500));
        // Grabbed, so the running desktop never sees the click.
        let mut device = Device::open(&path).expect("readable mouse");
        device.grab().expect("exclusive access");

        assert!(!button_held(&device));
        for (value, held) in [(1, true), (0, false)] {
            let event: InputEvent = *KeyEvent::new(KeyCode::BTN_LEFT, value);
            mouse.emit(&[event]).unwrap();
            std::thread::sleep(Duration::from_millis(50));
            assert_eq!(button_held(&device), held);
        }
    }
}
