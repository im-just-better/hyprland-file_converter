//! Alt through XWayland, for KDE Plasma.
//!
//! From Plasma 6.1 KWin passes Alt, and every key that is pressed while Alt is
//! down, to XWayland, also when a native Wayland window has the focus. An X
//! client sees them as raw key events on the root window, which needs no
//! permission at all. Plain keys do not arrive, which is all that the gestures
//! need: any other key cancels them.

use crate::input::KeyChange;
use std::time::Duration;
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xinput::{self, ConnectionExt as _, KeyEventFlags, XIEventMask};
use x11rb::protocol::xproto::ConnectionExt as _;

/// The X keycode of the left Alt key: the evdev code 56, plus 8.
const LEFT_ALT: u32 = 64;
/// XWayland can be started again, and KWin may not be ready at login.
const RETRY: Duration = Duration::from_secs(5);

/// Calls `on_key` for every key event that arrives, on a thread that runs for
/// good and connects again when the connection ends.
pub fn watch(on_key: impl Fn(KeyChange) + Send + 'static) {
    std::thread::spawn(move || {
        loop {
            let _ = run(&on_key);
            std::thread::sleep(RETRY);
        }
    });
}

/// Reads keys until the connection ends. `None` also when it never began.
fn run(on_key: &impl Fn(KeyChange)) -> Option<()> {
    let (connection, screen) = x11rb::connect(None).ok()?;
    connection
        .xinput_xi_query_version(2, 2)
        .ok()?
        .reply()
        .ok()?;
    let root = connection.setup().roots.get(screen)?.root;
    let everything = u16::from(bool::from(xinput::Device::ALL_MASTER));
    let mask = xinput::EventMask {
        deviceid: everything,
        mask: vec![XIEventMask::RAW_KEY_PRESS | XIEventMask::RAW_KEY_RELEASE],
    };
    connection.xinput_xi_select_events(root, &[mask]).ok()?;
    connection.flush().ok()?;
    loop {
        let (detail, pressed, flags) = match connection.wait_for_event().ok()? {
            Event::XinputRawKeyPress(event) => (event.detail, true, event.flags),
            Event::XinputRawKeyRelease(event) => (event.detail, false, event.flags),
            _ => continue,
        };
        let repeat = u32::from(flags) & u32::from(KeyEventFlags::KEY_REPEAT) != 0;
        if let Some(change) = key_change(detail, pressed, repeat) {
            on_key(change);
        }
    }
}

/// `(is Alt, is pressed)`, the same as for a keyboard that is read directly.
/// Auto-repeat is dropped.
pub fn key_change(keycode: u32, pressed: bool, repeat: bool) -> Option<KeyChange> {
    (!repeat).then_some((keycode == LEFT_ALT, pressed))
}

/// Whether Alt is down right now. `None` when XWayland cannot be asked.
pub fn alt_held() -> Option<bool> {
    let (connection, _) = x11rb::connect(None).ok()?;
    let keys = connection.query_keymap().ok()?.reply().ok()?.keys;
    Some(keymap_has(&keys, LEFT_ALT))
}

/// Bit `keycode` of the 32 bytes that `QueryKeymap` answers with.
fn keymap_has(keys: &[u8], keycode: u32) -> bool {
    keys.get(keycode as usize / 8)
        .is_some_and(|byte| byte & (1 << (keycode % 8)) != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn left_alt_is_alt_and_repeats_are_dropped() {
        assert_eq!(key_change(64, true, false), Some((true, true)));
        assert_eq!(key_change(64, false, false), Some((true, false)));
        // Another key: only used to cancel.
        assert_eq!(key_change(38, true, false), Some((false, true)));
        assert_eq!(key_change(64, true, true), None);
        assert_eq!(key_change(38, true, true), None);
    }

    #[test]
    fn reads_a_key_from_the_keymap() {
        let mut keys = [0u8; 32];
        assert!(!keymap_has(&keys, 64));
        keys[8] = 1;
        assert!(keymap_has(&keys, 64));
        assert!(!keymap_has(&keys, 65));
        keys[4] = 0b100;
        assert!(keymap_has(&keys, 34));
        assert!(!keymap_has(&keys, 4000));
    }
}
