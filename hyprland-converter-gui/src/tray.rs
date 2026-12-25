//! StatusNotifier tray icon for the background daemon.
//!
//! It is the app's only permanent presence; its menu opens the wheels or quits
//! the daemon.

use crate::access::{self, Needs};
use crate::daemon::{self, spawn_self};
use ksni::blocking::{Handle, TrayMethods};
use ksni::menu::{MenuItem, StandardItem};
use std::sync::{LazyLock, Mutex};

const ICON_BYTES: &[u8] = include_bytes!("../assets/hyprland-converter.png");

static ICON: LazyLock<ksni::Icon> = LazyLock::new(|| {
    let image = image::load_from_memory(ICON_BYTES)
        .expect("bundled tray icon is a valid PNG")
        .resize(64, 64, image::imageops::FilterType::Triangle)
        .to_rgba8();
    let (width, height) = image.dimensions();
    let mut data = image.into_raw();
    // StatusNotifierItem expects ARGB32 in network byte order.
    for pixel in data.as_chunks_mut::<4>().0 {
        pixel.rotate_right(1);
    }
    ksni::Icon {
        width: width as i32,
        height: height as i32,
        data,
    }
});

/// The running tray, for `set_needs`.
static HANDLE: Mutex<Option<Handle<ConverterTray>>> = Mutex::new(None);

/// Keeps the tray service alive for as long as the value is held.
pub(crate) struct TrayHandle;

impl Drop for TrayHandle {
    fn drop(&mut self) {
        HANDLE.lock().unwrap_or_else(|err| err.into_inner()).take();
    }
}

/// Registers the tray icon. The icon appears when a StatusNotifier host starts,
/// which may be after the daemon. Returns `None` when the tray service cannot
/// be set up; the daemon still works without it.
pub(crate) fn spawn() -> Option<TrayHandle> {
    let tray = ConverterTray {
        needs: Needs::default(),
    };
    match tray.assume_sni_available(true).spawn() {
        Ok(handle) => {
            *HANDLE.lock().unwrap_or_else(|err| err.into_inner()) = Some(handle);
            Some(TrayHandle)
        }
        Err(err) => {
            eprintln!("hyprland-converter tray: {err}");
            None
        }
    }
}

/// Shows the menu item that sets the permission up while something is needed.
/// Not for the tray's own thread, which it would wait for.
pub(crate) fn set_needs(needs: Needs) {
    let handle = HANDLE.lock().unwrap_or_else(|err| err.into_inner());
    if let Some(handle) = handle.as_ref() {
        handle.update(|tray| tray.needs = needs);
    }
}

struct ConverterTray {
    /// What the Alt gestures still lack.
    needs: Needs,
}

impl ksni::Tray for ConverterTray {
    fn id(&self) -> String {
        "hyprland-converter".into()
    }

    fn title(&self) -> String {
        "Hyprland Converter".into()
    }

    // No `icon_name`: tray hosts prefer it and cache the themed image, so an old
    // icon would outlive an update.
    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        vec![ICON.clone()]
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: "Hyprland Converter".into(),
            description: "Double-tap Alt for the YouTube wheel, hold Alt with a file selected or copied for the format wheel.".into(),
            ..Default::default()
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        spawn_self(["--links"]);
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let mut items = vec![
            StandardItem {
                label: "Open YouTube link wheel".into(),
                activate: Box::new(|_| {
                    spawn_self(["--links"]);
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Convert a file…".into(),
                activate: Box::new(|_| spawn_self(["--pick"])),
                ..Default::default()
            }
            .into(),
        ];
        if self.needs.any() {
            items.push(
                StandardItem {
                    label: "Set up the Alt gestures…".into(),
                    activate: Box::new(|tray: &mut ConverterTray| access::start(tray.needs)),
                    ..Default::default()
                }
                .into(),
            );
        }
        items.push(MenuItem::Separator);
        items.push(
            StandardItem {
                label: "Quit".into(),
                activate: Box::new(|_| {
                    daemon::quit();
                }),
                ..Default::default()
            }
            .into(),
        );
        items
    }
}
