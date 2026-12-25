//! The borderless, transparent window that shows a wheel.
//!
//! egui lays out the frame, [`raster`](crate::raster) draws it and this module
//! hands the pixels to the display server, without OpenGL.

use crate::desktop::{self, Cursor, WHEEL_CLASS};
use crate::outside::{self, Answer, Guard, Outside, Reaction, Step, Way};
use crate::raster::{Canvas, Region};
use crate::ring::WHEEL_SIZE;
use crate::{input, job};
use anyhow::{Context as _, Result, anyhow};
use egui::{ViewportCommand, ViewportId};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use winit::dpi::{LogicalSize, PhysicalPosition};
use winit::event::{ElementState, Event, StartCause, WindowEvent};
use winit::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use winit::platform::run_return::EventLoopExtRunReturn;
use winit::platform::x11::EventLoopBuilderExtX11;
use winit::window::{Window, WindowBuilder, WindowLevel};

/// Widest font texture. egui always fills this width, so a narrow one is cheaper
/// to prepare; it grows downwards.
const TEXTURE_SIDE: usize = 1024;

/// What wakes the event loop from outside.
#[derive(Clone, Copy, Debug)]
enum Wake {
    Repaint,
    /// A press of a mouse button, seen from outside the window.
    Click,
    /// Which window has the focus, asked for after a click outside.
    Focus(Answer),
}

pub trait App: Send {
    fn update(&mut self, ctx: &egui::Context);
    /// What a click outside the wheel does now.
    fn reaction(&self, now: Instant) -> Reaction;
    /// Called once the window is gone.
    fn on_exit(&mut self);
}

/// Shows the app until it closes itself. `prepare` returns it together with the
/// cursor, or `None` to open nothing. `place` moves the window when it appears and
/// returns whether the desktop takes care of its position.
pub fn run<A: App>(
    prepare: impl FnOnce() -> Option<(A, Option<Cursor>)> + Send,
    place: impl FnOnce(Option<Cursor>) -> bool,
) -> Result<()> {
    let ctx = egui::Context::default();
    let mut canvas = Canvas::default();
    // Connecting to the display is mostly waiting. Find the file and draw the
    // first frame meanwhile; if its size turns out wrong, it is drawn again.
    let (x11, mut event_loop, prepared) = std::thread::scope(|scope| {
        let prepared = scope.spawn(|| {
            let (mut app, cursor) = prepare()?;
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::Vec2::splat(WHEEL_SIZE),
                )),
                max_texture_side: Some(TEXTURE_SIDE),
                ..Default::default()
            };
            let output = ctx.run(input, |ctx| app.update(ctx));
            canvas.draw((WHEEL_SIZE as usize, WHEEL_SIZE as usize), output, &ctx);
            Some((app, cursor))
        });
        let x11 = x11::connect();
        let mut builder = EventLoopBuilder::<Wake>::with_user_event();
        if x11.is_some() {
            builder.with_x11();
        }
        (x11, builder.build(), prepared.join())
    });
    let prepared = prepared.map_err(|_| anyhow!("Could not prepare the wheel"))?;
    let Some((mut app, cursor)) = prepared else {
        return Ok(());
    };

    let wake = Arc::new(Mutex::new(event_loop.create_proxy()));
    let repaint = wake.clone();
    ctx.set_request_repaint_callback(move |info| {
        // The event loop itself reads the longer delays after each frame.
        if info.delay.is_zero() {
            send(&repaint, Wake::Repaint);
        }
    });
    // Before the window appears, so that no click is missed.
    let way = if desktop::focus_follows_clicks() {
        Way::Focus
    } else {
        Way::Click
    };
    if way == Way::Click {
        let (signal, mice) = (wake.clone(), wake.clone());
        job::on_urgent(move || send(&signal, Wake::Click));
        // Opening every device takes a moment, which the wheel need not wait for.
        std::thread::spawn(move || input::watch_clicks(move || send(&mice, Wake::Click)));
    }

    let guess = event_loop
        .primary_monitor()
        .or_else(|| event_loop.available_monitors().next())
        .map_or(1.0, |monitor| monitor.scale_factor());
    // X11 windows are measured in pixels, so scaling makes the wheel larger.
    let position = |scale: f64| {
        cursor.as_ref().map(|cursor| {
            let [x, y] = cursor.wheel_position(WHEEL_SIZE * scale as f32);
            PhysicalPosition::new(x, y)
        })
    };
    let size = LogicalSize::new(WHEEL_SIZE, WHEEL_SIZE);
    let mut builder = WindowBuilder::new()
        .with_title("Hyprland Converter")
        .with_inner_size(size)
        // A fixed size also makes tiling compositors float the window.
        .with_min_inner_size(size)
        .with_max_inner_size(size)
        .with_resizable(false)
        .with_decorations(false)
        .with_transparent(true)
        .with_window_level(WindowLevel::AlwaysOnTop)
        .with_visible(false);
    if let Some(position) = position(guess) {
        builder = builder.with_position(position);
    }
    let window = with_class(builder)
        .build(&event_loop)
        .context("Could not open a window")?;
    // The scale may differ from the guess, and Wayfire ignores the position that a
    // window is created with.
    let position = position(window.scale_factor());
    if let Some(position) = position {
        window.set_outer_position(position);
    }

    let mut painter = Painter {
        input: egui_winit::State::new(
            ViewportId::ROOT,
            &event_loop,
            Some(window.scale_factor() as f32),
            Some(TEXTURE_SIDE),
        ),
        screen: match x11 {
            Some(connection) => Screen::X11(Box::new(x11::Screen::new(connection, &window)?)),
            None => Screen::Wayland(
                wayland::Screen::new(&window).context("The display does not accept images")?,
            ),
        },
        canvas,
        shown: false,
        ctx,
        window,
    };
    let mut result = Ok(());
    let mut open = true;
    // X11 can be given the first frame before the window appears. Wayland asks
    // for it when the window is ready.
    if matches!(painter.screen, Screen::X11(_)) {
        open = painter.frame(&mut app)? != ControlFlow::Exit;
    }
    painter.window.set_visible(true);
    let shown_at = Instant::now();
    let placed_by_desktop = place(cursor);
    let mut expected = position.filter(|_| !placed_by_desktop);

    let mut clicks = Clicks::new(way, wake);
    if open {
        let mut closing = false;
        event_loop.run_return(|event, _, flow| {
            // A decision to close stands, whatever comes after it.
            if closing {
                *flow = ControlFlow::Exit;
                return;
            }
            let now = Instant::now();
            match event {
                Event::NewEvents(StartCause::ResumeTimeReached { .. })
                | Event::UserEvent(Wake::Repaint) => {
                    painter.window.request_redraw();
                }
                Event::UserEvent(Wake::Click) => clicks.outside.outside_press(now),
                Event::UserEvent(Wake::Focus(answer)) => {
                    let step = clicks.guard.answer(answer, now);
                    closing = clicks.step(step, &app, now);
                }
                Event::MainEventsCleared => {
                    closing = clicks.tick(&app, now);
                    wake_by(flow, clicks.due());
                }
                Event::WindowEvent {
                    event: WindowEvent::CloseRequested | WindowEvent::Destroyed,
                    ..
                } => *flow = ControlFlow::Exit,
                Event::WindowEvent { event, .. } => {
                    match &event {
                        WindowEvent::Focused(focused) => clicks.focus(*focused, now),
                        WindowEvent::CursorMoved { position, .. } => {
                            clicks.pointer = Some(*position)
                        }
                        WindowEvent::MouseInput {
                            state: ElementState::Pressed,
                            ..
                        } => closing = clicks.press(painter.window.scale_factor(), &app, now),
                        _ => {}
                    }
                    // Some desktops move new windows away from their bars. Correct
                    // that once, but never a window that the user moves.
                    if let WindowEvent::Moved(actual) = event
                        && shown_at.elapsed() < Duration::from_millis(500)
                        && let Some(position) =
                            expected.take_if(|position| actual != position.cast())
                    {
                        painter.window.set_outer_position(position);
                    }
                    let response = painter.input.on_window_event(&painter.ctx, &event);
                    if response.repaint {
                        painter.window.request_redraw();
                    }
                }
                Event::RedrawRequested(_) => match painter.frame(&mut app) {
                    Ok(next) => {
                        *flow = next;
                        wake_by(flow, clicks.due());
                    }
                    Err(err) => {
                        result = Err(err);
                        *flow = ControlFlow::Exit;
                    }
                },
                _ => {}
            }
            if closing {
                *flow = ControlFlow::Exit;
            }
        });
    }

    // Cancelling a conversion may take a moment, and a job that goes on in the
    // background takes as long as it takes: the window must be gone by then,
    // not only hidden, so it is destroyed. winit does not send that right away:
    // on X11 hiding it first does, on Wayland the end of the event loop.
    painter.window.set_visible(false);
    drop(painter);
    drop(event_loop);
    app.on_exit();
    result
}

fn send(proxy: &Mutex<EventLoopProxy<Wake>>, wake: Wake) {
    if let Ok(proxy) = proxy.lock() {
        let _ = proxy.send_event(wake);
    }
}

/// Brings the next wake-up forward to `due`, when that is earlier.
fn wake_by(flow: &mut ControlFlow, due: Option<Instant>) {
    let Some(due) = due else {
        return;
    };
    *flow = match *flow {
        ControlFlow::WaitUntil(at) if at <= due => ControlFlow::WaitUntil(at),
        ControlFlow::Wait | ControlFlow::WaitUntil(_) => ControlFlow::WaitUntil(due),
        other => other,
    };
}

/// What the window knows about clicks outside it, and what to do about them.
struct Clicks {
    outside: Outside,
    guard: Guard,
    focused: bool,
    pointer: Option<PhysicalPosition<f64>>,
    wake: Arc<Mutex<EventLoopProxy<Wake>>>,
}

impl Clicks {
    fn new(way: Way, wake: Arc<Mutex<EventLoopProxy<Wake>>>) -> Self {
        Self {
            outside: Outside::new(way),
            guard: Guard::default(),
            focused: false,
            pointer: None,
            wake,
        }
    }

    fn focus(&mut self, focused: bool, now: Instant) {
        self.focused = focused;
        self.outside.focused(focused, now);
        if focused {
            self.guard.stop();
        }
    }

    /// The window got a press. True when the wheel is to close: the press is in
    /// the transparent corners, which is outside as well.
    fn press(&mut self, scale: f64, app: &impl App, now: Instant) -> bool {
        match self.pointer {
            Some(at) if outside::outside_ring(at.x, at.y, scale) => self.found(app, now),
            _ => {
                self.outside.own_press(now);
                false
            }
        }
    }

    /// Looks at the clock. True when the wheel is to close.
    fn tick(&mut self, app: &impl App, now: Instant) -> bool {
        if self.outside.tick(now) && self.found(app, now) {
            return true;
        }
        // A file that hovers, or the focus coming back, ends the wait.
        let blocked = self.focused || app.reaction(now) == Reaction::Ignore;
        let step = self.guard.tick(now, blocked);
        self.step(step, app, now)
    }

    fn due(&self) -> Option<Instant> {
        [self.outside.due(), self.guard.due()]
            .into_iter()
            .flatten()
            .min()
    }

    /// A click outside is certain. True when the wheel is to close.
    fn found(&mut self, app: &impl App, now: Instant) -> bool {
        match app.reaction(now) {
            Reaction::Ignore => false,
            Reaction::Close => true,
            Reaction::Ask => {
                let step = self.guard.start();
                self.step(step, app, now)
            }
        }
    }

    /// True when the wheel is to close.
    fn step(&mut self, step: Step, app: &impl App, now: Instant) -> bool {
        match step {
            Step::Nothing => false,
            Step::Ask => {
                let wake = self.wake.clone();
                // Asking the desktop takes a while.
                std::thread::spawn(move || {
                    let answer = outside::classify(&desktop::focus());
                    send(&wake, Wake::Focus(answer));
                });
                false
            }
            // Not while a job runs, or a file is on its way.
            Step::Close => app.reaction(now) != Reaction::Ignore,
        }
    }
}

/// Sets the Wayland app id and the X11 window class.
fn with_class(builder: WindowBuilder) -> WindowBuilder {
    use winit::platform::{wayland, x11};
    let builder = wayland::WindowBuilderExtWayland::with_name(builder, WHEEL_CLASS, "");
    x11::WindowBuilderExtX11::with_name(builder, WHEEL_CLASS, "")
}

struct Painter {
    ctx: egui::Context,
    input: egui_winit::State,
    canvas: Canvas,
    /// The canvas is already drawn before the display is connected.
    shown: bool,
    // Uses the window's surface, so it must be dropped first.
    screen: Screen,
    window: Window,
}

impl Painter {
    /// Runs and shows one frame. Returns when the next one is due.
    fn frame(&mut self, app: &mut impl App) -> Result<ControlFlow> {
        let input = self.input.take_egui_input(&self.window);
        let mut output = self.ctx.run(input, |ctx| app.update(ctx));
        self.input.handle_platform_output(
            &self.window,
            &self.ctx,
            std::mem::take(&mut output.platform_output),
        );
        let viewport = output.viewport_output.get(&ViewportId::ROOT);
        if viewport.is_some_and(|viewport| viewport.commands.contains(&ViewportCommand::Close)) {
            return Ok(ControlFlow::Exit);
        }

        let size = self.window.inner_size();
        let repaint_delay = viewport.map(|viewport| viewport.repaint_delay);
        let size = (size.width as usize, size.height as usize);
        let mut changed = self.canvas.draw(size, output, &self.ctx);
        if !std::mem::replace(&mut self.shown, true) {
            changed = Some(self.canvas.everything());
        }
        if let Some(changed) = changed {
            match &mut self.screen {
                Screen::X11(screen) => screen.show(&self.canvas, changed)?,
                Screen::Wayland(screen) => screen
                    .show(&self.canvas, changed, self.window.scale_factor() as usize)
                    .ok_or_else(|| anyhow!("The display does not accept images"))?,
            }
        }

        Ok(match repaint_delay {
            Some(delay) if delay.is_zero() => {
                self.window.request_redraw();
                ControlFlow::Wait
            }
            Some(delay) => Instant::now()
                .checked_add(delay)
                .map_or(ControlFlow::Wait, ControlFlow::WaitUntil),
            None => ControlFlow::Wait,
        })
    }
}

enum Screen {
    X11(Box<x11::Screen>),
    Wayland(wayland::Screen),
}

mod x11 {
    use super::{Canvas, Region, Result, Window};
    use winit::platform::x11::WindowExtX11;
    use x11rb::connection::{Connection, RequestConnection};
    use x11rb::protocol::xproto::{
        ChangeWindowAttributesAux, ConnectionExt, CreateGCAux, ImageFormat,
    };
    use x11rb::rust_connection::RustConnection;

    /// Connects to the X server, or returns `None` to use native Wayland.
    ///
    /// winit only implements file drag-and-drop on X11, so on Wayland the window
    /// goes through XWayland, which nearly every compositor provides.
    pub fn connect() -> Option<RustConnection> {
        let set = |name| std::env::var_os(name).is_some_and(|value| !value.is_empty());
        let native = match std::env::var("WINIT_UNIX_BACKEND") {
            Ok(backend) => backend == "wayland",
            Err(_) => set("WAYLAND_DISPLAY") && set("HYPR_CONVERTER_NATIVE_WAYLAND"),
        };
        if native {
            return None;
        }
        Some(x11rb::connect(None).ok()?.0)
    }

    /// Keeps the image on the server as the window background, so the server
    /// can show it at once and restore it without asking.
    pub struct Screen {
        connection: RustConnection,
        window: u32,
        depth: u8,
        context: u32,
        pixmap: Option<(u32, (usize, usize))>,
    }

    impl Screen {
        pub fn new(connection: RustConnection, window: &Window) -> Result<Self> {
            let window = window
                .xlib_window()
                .ok_or_else(|| anyhow::anyhow!("The window has no X11 id"))?
                as u32;
            let depth = connection.get_geometry(window)?.reply()?.depth;
            let context = connection.generate_id()?;
            connection.create_gc(context, window, &CreateGCAux::new())?;
            Ok(Self {
                connection,
                window,
                depth,
                context,
                pixmap: None,
            })
        }

        pub fn show(&mut self, canvas: &Canvas, changed: Region) -> Result<()> {
            let connection = &self.connection;
            let size = canvas.size();
            let pixmap = match self.pixmap {
                Some((pixmap, known)) if known == size => pixmap,
                old => {
                    if let Some((old, _)) = old {
                        connection.free_pixmap(old)?;
                    }
                    let pixmap = connection.generate_id()?;
                    let (width, height) = (size.0 as u16, size.1 as u16);
                    connection.create_pixmap(self.depth, pixmap, self.window, width, height)?;
                    connection.change_window_attributes(
                        self.window,
                        &ChangeWindowAttributesAux::new().background_pixmap(pixmap),
                    )?;
                    self.pixmap = Some((pixmap, size));
                    pixmap
                }
            };

            let (x, width) = (changed.x0 as i16, changed.width() as u16);
            // Servers limit the size of a request; the header takes 28 bytes.
            let rows = (connection.maximum_request_bytes() - 28) / (changed.width() * 4);
            for top in (changed.y0..changed.y1).step_by(rows.max(1)) {
                let bottom = (top + rows.max(1)).min(changed.y1);
                let bytes = canvas.bytes(Region {
                    y0: top,
                    y1: bottom,
                    ..changed
                });
                connection.put_image(
                    ImageFormat::Z_PIXMAP,
                    pixmap,
                    self.context,
                    width,
                    (bottom - top) as u16,
                    x,
                    top as i16,
                    0,
                    self.depth,
                    &bytes,
                )?;
            }
            let (y, height) = (changed.y0 as i16, changed.height() as u16);
            connection.clear_area(false, self.window, x, y, width, height)?;
            // winit has its own connection: wait, so that the image is there
            // before the window appears.
            connection.get_input_focus()?.reply()?;
            Ok(())
        }
    }
}

/// Only used without XWayland. Shares winit's connection, which is why it needs
/// the same version of `wayland-client`.
mod wayland {
    use super::{Canvas, Region, Window};
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use wayland_client_winit::protocol::{wl_buffer, wl_shm, wl_surface};
    use wayland_client_winit::{Display, EventQueue, GlobalManager, Main, Proxy};
    use winit::platform::wayland::WindowExtWayland;

    pub struct Screen {
        queue: EventQueue,
        shm: Main<wl_shm::WlShm>,
        surface: wl_surface::WlSurface,
    }

    impl Screen {
        pub fn new(window: &Window) -> Option<Self> {
            // SAFETY: both pointers belong to winit, which keeps them valid for
            // as long as the window exists; the painter drops this first.
            let (display, surface) = unsafe {
                (
                    Display::from_external_display(window.wayland_display()?.cast()),
                    Proxy::<wl_surface::WlSurface>::from_c_ptr(window.wayland_surface()?.cast()),
                )
            };
            let mut queue = display.create_event_queue();
            let globals = GlobalManager::new(&display.attach(queue.token()));
            queue.sync_roundtrip(&mut (), |_, _, _| {}).ok()?;
            let shm = globals.instantiate_exact(1).ok()?;
            Some(Self {
                queue,
                shm,
                surface: surface.into(),
            })
        }

        pub fn show(&mut self, canvas: &Canvas, changed: Region, scale: usize) -> Option<()> {
            // Frees the images the compositor is done with.
            self.queue.dispatch_pending(&mut (), |_, _, _| {}).ok()?;

            let (width, height) = canvas.size();
            let bytes = canvas.bytes(canvas.everything());
            let mut memory = std::fs::File::from(crate::wayland::memory_file()?);
            memory.write_all(&bytes).ok()?;

            let pool = self.shm.create_pool(memory.as_raw_fd(), bytes.len() as i32);
            let buffer = pool.create_buffer(
                0,
                width as i32,
                height as i32,
                width as i32 * 4,
                wl_shm::Format::Argb8888,
            );
            pool.destroy();
            buffer.quick_assign(|buffer, event, _| {
                if let wl_buffer::Event::Release = event {
                    buffer.destroy();
                }
            });
            self.surface.attach(Some(&buffer), 0, 0);
            // Damage is given in points.
            self.surface.damage(
                (changed.x0 / scale) as i32,
                (changed.y0 / scale) as i32,
                (changed.width() / scale + 2) as i32,
                (changed.height() / scale + 2) as i32,
            );
            self.surface.commit();
            self.queue.display().flush().ok()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wake_up_for_a_click_comes_before_the_next_frame_only_when_earlier() {
        let now = Instant::now();
        let later = now + Duration::from_secs(1);
        let sooner = now + Duration::from_millis(150);

        let mut flow = ControlFlow::Wait;
        wake_by(&mut flow, None);
        assert_eq!(flow, ControlFlow::Wait);
        wake_by(&mut flow, Some(sooner));
        assert_eq!(flow, ControlFlow::WaitUntil(sooner));

        let mut flow = ControlFlow::WaitUntil(later);
        wake_by(&mut flow, Some(sooner));
        assert_eq!(flow, ControlFlow::WaitUntil(sooner));

        let mut flow = ControlFlow::WaitUntil(sooner);
        wake_by(&mut flow, Some(later));
        assert_eq!(flow, ControlFlow::WaitUntil(sooner));

        let mut flow = ControlFlow::Exit;
        wake_by(&mut flow, Some(sooner));
        assert_eq!(flow, ControlFlow::Exit);
    }
}
