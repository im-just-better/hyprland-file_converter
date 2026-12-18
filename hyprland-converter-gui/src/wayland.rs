//! Small Wayland client for the protocols most compositors share:
//!
//!   * `wlr-foreign-toplevel-management` tells which window is focused;
//!   * `virtual-keyboard` types Ctrl+C into it;
//!   * `wlr-layer-shell` finds the cursor.
//!
//! Sway, labwc, niri, Wayfire, river, Hyprland and other wlroots-style
//! compositors implement all of them.

use crate::desktop::{Area, Cursor, Focus};
use std::io::Write;
use std::os::fd::{AsFd, OwnedFd};
use std::time::{Duration, Instant};
use wayland_client::backend::ObjectId;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_output, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool,
    wl_surface,
};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop, event_created_child,
};
use wayland_protocols::xdg::xdg_output::zv1::client::{
    zxdg_output_manager_v1::ZxdgOutputManagerV1,
    zxdg_output_v1::{self, ZxdgOutputV1},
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

use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, Anchor, ZwlrLayerSurfaceV1},
};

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
        std::thread::sleep(Duration::from_millis(2));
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

/// How long the compositor may take to report the cursor. It usually answers
/// within a frame or two.
const CURSOR_TIMEOUT: Duration = Duration::from_millis(400);

/// Finds the cursor. Wayland only reports it over a window of ours, so this
/// covers every output with an invisible overlay for a moment.
pub fn cursor() -> Option<Cursor> {
    let connection = Connection::connect_to_env().ok()?;
    let (globals, mut queue) = registry_queue_init::<Probe>(&connection).ok()?;
    let handle = queue.handle();
    let compositor: wl_compositor::WlCompositor = globals.bind(&handle, 1..=4, ()).ok()?;
    let shm: wl_shm::WlShm = globals.bind(&handle, 1..=1, ()).ok()?;
    let shell: ZwlrLayerShellV1 = globals.bind(&handle, 1..=4, ()).ok()?;
    let positions: ZxdgOutputManagerV1 = globals.bind(&handle, 2..=3, ()).ok()?;
    let seat: wl_seat::WlSeat = globals.bind(&handle, 1..=1, ()).ok()?;

    let mut probe = Probe {
        shm: Some(shm),
        ..Default::default()
    };
    for global in globals.contents().clone_list() {
        if global.interface != wl_output::WlOutput::interface().name {
            continue;
        }
        let index = probe.overlays.len();
        let output: wl_output::WlOutput =
            globals
                .registry()
                .bind(global.name, global.version.min(3), &handle, ());
        positions.get_xdg_output(&output, &handle, index);
        let surface = compositor.create_surface(&handle, ());
        let layer = shell.get_layer_surface(
            &surface,
            Some(&output),
            Layer::Overlay,
            "hyprland-converter-cursor".into(),
            &handle,
            index,
        );
        layer.set_anchor(Anchor::all());
        // Also cover the bars, so positions start at the corner of the output.
        layer.set_exclusive_zone(-1);
        surface.commit();
        probe.overlays.push(Overlay {
            surface,
            name: String::new(),
            x: 0,
            y: 0,
            size: (0, 0),
        });
    }
    // A seat without a pointer answers get_pointer with a fatal error.
    queue.roundtrip(&mut probe).ok()?;
    if !probe.has_pointer {
        return None;
    }
    seat.get_pointer(&handle, ());

    let deadline = Instant::now() + CURSOR_TIMEOUT;
    while probe.entered.is_none() {
        dispatch_until(&connection, &mut queue, &mut probe, deadline)?;
    }
    let (index, x, y) = probe.entered?;
    let overlay = &probe.overlays[index];
    let area = Area {
        x: overlay.x as f32,
        y: overlay.y as f32,
        width: overlay.size.0 as f32,
        height: overlay.size.1 as f32,
    };
    Some(Cursor {
        output: overlay.name.clone(),
        x: area.x + x,
        y: area.y + y,
        area,
    })
    // Disconnecting removes the overlays.
}

/// Handles the next events. `None` after the deadline or a connection error.
fn dispatch_until(
    connection: &Connection,
    queue: &mut EventQueue<Probe>,
    probe: &mut Probe,
    deadline: Instant,
) -> Option<()> {
    use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
    if queue.dispatch_pending(probe).ok()? > 0 {
        return Some(());
    }
    connection.flush().ok()?;
    let Some(guard) = queue.prepare_read() else {
        return Some(());
    };
    let left = deadline.saturating_duration_since(Instant::now());
    let timeout = PollTimeout::try_from(left.as_millis()).ok()?;
    let mut sockets = [PollFd::new(guard.connection_fd(), PollFlags::POLLIN)];
    if poll(&mut sockets, timeout).ok()? == 0 {
        return None;
    }
    guard.read().ok()?;
    queue.dispatch_pending(probe).ok()?;
    Some(())
}

struct Overlay {
    surface: wl_surface::WlSurface,
    name: String,
    x: i32,
    y: i32,
    size: (u32, u32),
}

#[derive(Default)]
struct Probe {
    shm: Option<wl_shm::WlShm>,
    has_pointer: bool,
    overlays: Vec<Overlay>,
    /// Overlay under the cursor and the position on it.
    entered: Option<(usize, f32, f32)>,
}

impl Probe {
    /// Shows a fully transparent image on an overlay.
    fn show(&self, index: usize, handle: &QueueHandle<Self>) -> Option<()> {
        let overlay = &self.overlays[index];
        let (width, height) = (
            i32::try_from(overlay.size.0).ok()?,
            i32::try_from(overlay.size.1).ok()?,
        );
        let stride = width.checked_mul(4)?;
        let bytes = stride.checked_mul(height).filter(|bytes| *bytes > 0)?;
        // New memory is zeroed, and zero is transparent.
        let memory = std::fs::File::from(memory_file()?);
        memory.set_len(bytes as u64).ok()?;
        let pool = self
            .shm
            .as_ref()?
            .create_pool(memory.as_fd(), bytes, handle, ());
        let buffer = pool.create_buffer(
            0,
            width,
            height,
            stride,
            wl_shm::Format::Argb8888,
            handle,
            (),
        );
        overlay.surface.attach(Some(&buffer), 0, 0);
        overlay.surface.damage(0, 0, width, height);
        overlay.surface.commit();
        Some(())
    }
}

pub fn memory_file() -> Option<OwnedFd> {
    nix::sys::memfd::memfd_create(
        c"hyprland-converter",
        nix::sys::memfd::MemFdCreateFlag::MFD_CLOEXEC,
    )
    .ok()
}

fn keymap_file() -> Option<(OwnedFd, u32)> {
    const KEYMAP: &[u8] = b"xkb_keymap {\n\
        xkb_keycodes { include \"evdev+aliases(qwerty)\" };\n\
        xkb_types { include \"complete\" };\n\
        xkb_compat { include \"complete\" };\n\
        xkb_symbols { include \"pc+us+inet(evdev)\" };\n\
        };\n\0";
    let mut file = std::fs::File::from(memory_file()?);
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

impl Dispatch<ZwlrLayerSurfaceV1, usize> for Probe {
    fn event(
        probe: &mut Self,
        layer: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        index: &usize,
        _: &Connection,
        handle: &QueueHandle<Self>,
    ) {
        if let zwlr_layer_surface_v1::Event::Configure {
            serial,
            width,
            height,
        } = event
        {
            layer.ack_configure(serial);
            probe.overlays[*index].size = (width, height);
            probe.show(*index, handle);
        }
    }
}

impl Dispatch<ZxdgOutputV1, usize> for Probe {
    fn event(
        probe: &mut Self,
        _: &ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let overlay = &mut probe.overlays[*index];
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => (overlay.x, overlay.y) = (x, y),
            zxdg_output_v1::Event::Name { name } => overlay.name = name,
            _ => {}
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for Probe {
    fn event(
        probe: &mut Self,
        _: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(capabilities),
        } = event
        {
            probe.has_pointer = capabilities.contains(wl_seat::Capability::Pointer);
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for Probe {
    fn event(
        probe: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_pointer::Event::Enter {
            surface,
            surface_x,
            surface_y,
            ..
        } = event
        {
            probe.entered = probe
                .overlays
                .iter()
                .position(|overlay| overlay.surface == surface)
                .map(|index| (index, surface_x as f32, surface_y as f32));
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Probe {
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

delegate_noop!(Probe: wl_compositor::WlCompositor);
delegate_noop!(Probe: ignore wl_shm::WlShm);
delegate_noop!(Probe: wl_shm_pool::WlShmPool);
delegate_noop!(Probe: ignore wl_buffer::WlBuffer);
delegate_noop!(Probe: ignore wl_surface::WlSurface);
delegate_noop!(Probe: ignore wl_output::WlOutput);
delegate_noop!(Probe: ZwlrLayerShellV1);
delegate_noop!(Probe: ZxdgOutputManagerV1);
