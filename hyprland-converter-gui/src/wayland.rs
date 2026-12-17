//! Small Wayland client for the two protocols most compositors share:
//!
//!   * `wlr-foreign-toplevel-management` tells which window is focused;
//!   * `virtual-keyboard` types Ctrl+C into it.
//!
//! Sway, labwc, niri, Wayfire, river, Hyprland and other wlroots-style
//! compositors implement both.

use crate::desktop::Focus;
use std::io::Write;
use std::os::fd::{AsFd, OwnedFd};
use std::time::Duration;
use wayland_client::backend::ObjectId;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_registry, wl_seat};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, delegate_noop, event_created_child,
};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
    zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
};
use wayland_protocols_wlr::foreign_toplevel::v1::client::{
    zwlr_foreign_toplevel_handle_v1::{self, ZwlrForeignToplevelHandleV1},
    zwlr_foreign_toplevel_manager_v1::{self, ZwlrForeignToplevelManagerV1},
};

#[derive(Default)]
struct Toplevel {
    id: Option<ObjectId>,
    class: String,
    title: String,
    active: bool,
}

#[derive(Default)]
struct State {
    toplevels: Vec<Toplevel>,
}

/// The focused window, or [`Focus::Unknown`] when the compositor does not
/// support the protocol.
pub fn focus() -> Focus {
    query_focus().unwrap_or(Focus::Unknown)
}

fn query_focus() -> Option<Focus> {
    let connection = Connection::connect_to_env().ok()?;
    let (globals, mut queue) = registry_queue_init::<State>(&connection).ok()?;
    let _manager: ZwlrForeignToplevelManagerV1 = globals.bind(&queue.handle(), 1..=3, ()).ok()?;

    let mut state = State::default();
    // The first roundtrip announces the windows, the second their details.
    queue.roundtrip(&mut state).ok()?;
    queue.roundtrip(&mut state).ok()?;

    Some(
        state
            .toplevels
            .into_iter()
            .find(|toplevel| toplevel.active)
            .map_or(Focus::Nothing, |toplevel| Focus::Window {
                classes: vec![toplevel.class],
                title: toplevel.title,
            }),
    )
}

/// Types Ctrl+C into the focused window. Returns false when the compositor does
/// not offer virtual keyboards.
pub fn send_copy() -> bool {
    try_send_copy().is_some()
}

fn try_send_copy() -> Option<()> {
    const KEY_LEFTCTRL: u32 = 29;
    const KEY_C: u32 = 46;
    const CONTROL_MASK: u32 = 1 << 2;
    const KEYMAP_FORMAT_XKB_V1: u32 = 1;
    const RELEASED: u32 = 0;
    const PRESSED: u32 = 1;

    let connection = Connection::connect_to_env().ok()?;
    let (globals, mut queue) = registry_queue_init::<State>(&connection).ok()?;
    let handle = queue.handle();
    let seat: wl_seat::WlSeat = globals.bind(&handle, 1..=1, ()).ok()?;
    let manager: ZwpVirtualKeyboardManagerV1 = globals.bind(&handle, 1..=1, ()).ok()?;
    let keyboard = manager.create_virtual_keyboard(&seat, &handle, ());

    // The keyboard brings its own US layout, so "C" is "C" whatever layout the
    // user types with.
    let (keymap, size) = keymap_file()?;
    keyboard.keymap(KEYMAP_FORMAT_XKB_V1, keymap.as_fd(), size);

    let mut state = State::default();
    let mut flush = || {
        queue.roundtrip(&mut state).ok()?;
        // Toolkits drop shortcuts whose press and release share a timestamp.
        std::thread::sleep(Duration::from_millis(8));
        Some(())
    };
    flush()?;
    keyboard.key(0, KEY_LEFTCTRL, PRESSED);
    keyboard.modifiers(CONTROL_MASK, 0, 0, 0);
    flush()?;
    keyboard.key(8, KEY_C, PRESSED);
    flush()?;
    keyboard.key(16, KEY_C, RELEASED);
    flush()?;
    keyboard.key(24, KEY_LEFTCTRL, RELEASED);
    keyboard.modifiers(0, 0, 0, 0);
    flush()?;
    keyboard.destroy();
    flush()
}

fn keymap_file() -> Option<(OwnedFd, u32)> {
    const KEYMAP: &[u8] = b"xkb_keymap {\n\
        xkb_keycodes { include \"evdev+aliases(qwerty)\" };\n\
        xkb_types { include \"complete\" };\n\
        xkb_compat { include \"complete\" };\n\
        xkb_symbols { include \"pc+us+inet(evdev)\" };\n\
        };\n\0";
    let fd = nix::sys::memfd::memfd_create(
        c"hyprland-converter-keymap",
        nix::sys::memfd::MemFdCreateFlag::MFD_CLOEXEC,
    )
    .ok()?;
    let mut file = std::fs::File::from(fd);
    file.write_all(KEYMAP).ok()?;
    Some((file.into(), KEYMAP.len() as u32))
}

impl Dispatch<ZwlrForeignToplevelManagerV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZwlrForeignToplevelManagerV1,
        event: zwlr_foreign_toplevel_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_foreign_toplevel_manager_v1::Event::Toplevel { toplevel } = event {
            state.toplevels.push(Toplevel {
                id: Some(toplevel.id()),
                ..Default::default()
            });
        }
    }

    event_created_child!(State, ZwlrForeignToplevelManagerV1, [
        zwlr_foreign_toplevel_manager_v1::EVT_TOPLEVEL_OPCODE => (ZwlrForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<ZwlrForeignToplevelHandleV1, ()> for State {
    fn event(
        state: &mut Self,
        handle: &ZwlrForeignToplevelHandleV1,
        event: zwlr_foreign_toplevel_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwlr_foreign_toplevel_handle_v1::{Event, State as WindowState};
        let id = Some(handle.id());
        let Some(toplevel) = state.toplevels.iter_mut().find(|item| item.id == id) else {
            return;
        };
        match event {
            Event::AppId { app_id } => toplevel.class = app_id,
            Event::Title { title } => toplevel.title = title,
            // An array of native-endian u32 values.
            Event::State { state } => {
                toplevel.active = state
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .any(|value| u32::from_ne_bytes(*value) == WindowState::Activated as u32);
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(State: ignore wl_seat::WlSeat);
delegate_noop!(State: ZwpVirtualKeyboardManagerV1);
delegate_noop!(State: ZwpVirtualKeyboardV1);
