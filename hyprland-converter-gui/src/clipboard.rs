//! Saves and restores the Wayland clipboard.
//!
//! Copying the selection of a file manager overwrites what the user had copied.
//! The data-control protocol (the one wl-clipboard uses) lets a client read every
//! format of the clipboard and offer it again later, without a window.
//!
//! `ext-data-control` is preferred; `wlr-data-control` is the older twin that
//! most compositors implement too. They are the same protocol under other names,
//! so [`protocol!`] writes the code for both.

use crate::wayland::dispatch_until;
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::io::AsRawFd;
use std::sync::Arc;
use std::time::{Duration, Instant};
use wayland_client::backend::ObjectId;
use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop};

/// How long all formats together may take to arrive.
const SAVE_TIMEOUT: Duration = Duration::from_millis(800);
/// More than this is not kept: it would sit in the daemon's memory.
const MAX_BYTES: usize = 64 << 20;
/// Marks a request to the daemon that carries [`Contents`].
pub const REQUEST_PREFIX: &[u8] = b"clipboard\0";

/// Every format of a clipboard with its bytes. Empty means an empty clipboard.
pub struct Contents(Vec<(String, Vec<u8>)>);

impl Contents {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The form that goes through the daemon's socket: per format the length of
    /// the name (u32), the name, the length of the data (u64) and the data, all
    /// little-endian.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for (name, data) in &self.0 {
            out.extend((name.len() as u32).to_le_bytes());
            out.extend(name.as_bytes());
            out.extend((data.len() as u64).to_le_bytes());
            out.extend(data);
        }
        out
    }

    /// `None` for anything [`Self::to_bytes`] cannot have written. Lengths are
    /// checked against what is there, never trusted to allocate.
    pub fn from_bytes(mut bytes: &[u8]) -> Option<Self> {
        let mut items = Vec::new();
        while !bytes.is_empty() {
            let length = u32::from_le_bytes(take(&mut bytes, 4)?.try_into().ok()?);
            let name = String::from_utf8(take(&mut bytes, length.into())?.to_vec()).ok()?;
            let length = u64::from_le_bytes(take(&mut bytes, 8)?.try_into().ok()?);
            items.push((name, take(&mut bytes, length)?.to_vec()));
        }
        Some(Self(items))
    }
}

fn take<'a>(bytes: &mut &'a [u8], length: u64) -> Option<&'a [u8]> {
    let (head, tail) = bytes.split_at_checked(usize::try_from(length).ok()?)?;
    *bytes = tail;
    Some(head)
}

/// The formats worth keeping, or `None` when the clipboard must be left alone.
fn savable(offered: &[String]) -> Option<Vec<&str>> {
    // X11 bookkeeping targets, which carry no data of their own.
    const PSEUDO: &[&str] = &["TARGETS", "MULTIPLE", "TIMESTAMP", "SAVE_TARGETS", "DELETE"];
    // Keys that only work while the program that made them runs.
    const PORTAL: &[&str] = &[
        "application/vnd.portal.filetransfer",
        "application/vnd.portal.files",
    ];
    // A password manager clears its own copy after a while; ours would stay.
    if offered
        .iter()
        .any(|name| name == "x-kde-passwordManagerHint")
    {
        return None;
    }
    let mut formats: Vec<&str> = Vec::new();
    for name in offered {
        let name = name.as_str();
        if !PSEUDO.contains(&name) && !PORTAL.contains(&name) && !formats.contains(&name) {
            formats.push(name);
        }
    }
    Some(formats)
}

/// A connection that follows the regular selection (not the primary one).
pub struct Clipboard {
    connection: Connection,
    queue: EventQueue<State>,
    state: State,
    manager: Manager,
    device: Device,
    /// The change counter the caller has dealt with.
    seen: u64,
}

impl Clipboard {
    /// `None` when the compositor has neither data-control protocol.
    pub fn connect() -> Option<Self> {
        let connection = Connection::connect_to_env().ok()?;
        let (globals, mut queue) = registry_queue_init::<State>(&connection).ok()?;
        let handle = queue.handle();
        let seat: wl_seat::WlSeat = globals.bind(&handle, 1..=1, ()).ok()?;
        let (manager, device) =
            ext::bind(&globals, &handle, &seat).or_else(|| wlr::bind(&globals, &handle, &seat))?;
        let mut state = State::default();
        // Announces the existing selection and its formats.
        queue.roundtrip(&mut state).ok()?;
        let seen = state.changes;
        Some(Self {
            connection,
            queue,
            state,
            manager,
            device,
            seen,
        })
    }

    /// Everything the clipboard holds now. `Some(empty)` for an empty clipboard,
    /// `None` when nothing could be read or it must not be kept.
    pub fn save(&self) -> Option<Contents> {
        let Some(offered) = self.offered() else {
            return Some(Contents(Vec::new()));
        };
        let formats = savable(offered)?;
        let items = self.read(&formats, SAVE_TIMEOUT);
        if items.is_empty() && !offered.is_empty() {
            return None;
        }
        Some(Contents(
            items
                .into_iter()
                .map(|(index, data)| (formats[index].to_owned(), data))
                .collect(),
        ))
    }

    /// Waits until the selection changes again since the last call that returned.
    /// A change that came before the call counts.
    pub fn wait_for_change(&mut self, deadline: Instant) -> Option<()> {
        while self.state.changes == self.seen {
            dispatch_until(&self.connection, &mut self.queue, &mut self.state, deadline)?;
        }
        self.seen = self.state.changes;
        Some(())
    }

    /// The first of `formats` that the selection offers, as text.
    pub fn read_first(&self, formats: &[&str]) -> Option<String> {
        let offered = self.offered()?;
        let format = formats
            .iter()
            .find(|format| offered.contains(&format.to_string()))?;
        let (_, data) = self.read(&[format], Duration::from_millis(500)).pop()?;
        Some(String::from_utf8_lossy(&data).into_owned())
    }

    /// Empties the clipboard.
    pub fn clear(&mut self) {
        self.device.set_selection(None);
        let _ = self.queue.roundtrip(&mut self.state);
    }

    /// The formats of the selection, or `None` when there is none.
    fn offered(&self) -> Option<&Vec<String>> {
        let id = self.state.selection.as_ref()?;
        self.state.offers.get(id).map(|(_, formats)| formats)
    }

    /// Reads all `formats` at the same time, so that a slow program delays only
    /// itself. Those not finished by the deadline, or beyond [`MAX_BYTES`] in
    /// total, are left out. Returns the index into `formats` with the data.
    fn read(&self, formats: &[&str], timeout: Duration) -> Vec<(usize, Vec<u8>)> {
        use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
        struct Reading {
            index: usize,
            pipe: File,
            data: Vec<u8>,
        }
        let Some((offer, _)) = self
            .state
            .selection
            .as_ref()
            .and_then(|id| self.state.offers.get(id))
        else {
            return Vec::new();
        };
        let mut reading = Vec::new();
        for (index, format) in formats.iter().enumerate() {
            let Ok((reader, writer)) = std::io::pipe() else {
                continue;
            };
            offer.receive(format.to_string(), writer.as_fd());
            // The sender sees end of file once its copy of the pipe is closed.
            drop(writer);
            reading.push(Reading {
                index,
                pipe: File::from(OwnedFd::from(reader)),
                data: Vec::new(),
            });
        }
        if self.connection.flush().is_err() {
            return Vec::new();
        }

        let deadline = Instant::now() + timeout;
        let mut done = Vec::new();
        let mut total = 0;
        while !reading.is_empty() {
            let left = deadline.saturating_duration_since(Instant::now());
            let Ok(timeout) = PollTimeout::try_from(left.as_millis()) else {
                break;
            };
            let mut polls: Vec<_> = reading
                .iter()
                .map(|item| PollFd::new(item.pipe.as_fd(), PollFlags::POLLIN))
                .collect();
            if poll(&mut polls, timeout).unwrap_or(0) == 0 {
                break;
            }
            let ready: Vec<bool> = polls
                .iter()
                .map(|poll| poll.revents().is_some_and(|events| !events.is_empty()))
                .collect();
            drop(polls);

            let mut position = 0;
            reading.retain_mut(|item| {
                position += 1;
                if !ready[position - 1] {
                    return true;
                }
                let mut chunk = [0; 1 << 16];
                match item.pipe.read(&mut chunk) {
                    Ok(0) => {
                        done.push((item.index, std::mem::take(&mut item.data)));
                        false
                    }
                    Ok(count) if total + count <= MAX_BYTES => {
                        item.data.extend(&chunk[..count]);
                        total += count;
                        true
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => true,
                    _ => {
                        total -= item.data.len();
                        false
                    }
                }
            });
        }
        done.sort_by_key(|(index, _)| *index);
        done
    }
}

/// Offers `contents` as the clipboard until another program takes over, and
/// answers every request for it. Wayland data lives only as long as its owner,
/// so this keeps the process busy until then.
pub fn serve(contents: Contents) {
    let Some(mut clipboard) = Clipboard::connect() else {
        return;
    };
    let contents = Arc::new(contents);
    let handle = clipboard.queue.handle();
    let source = clipboard.manager.create_source(&handle, contents.clone());
    for (name, _) in &contents.0 {
        source.offer(name.clone());
    }
    clipboard.device.set_selection(Some(&source));
    // Blocks until the compositor reports a request or the end of ownership.
    while !clipboard.state.cancelled {
        if clipboard
            .queue
            .blocking_dispatch(&mut clipboard.state)
            .is_err()
        {
            break;
        }
    }
}

/// Writes one format to the program that asked for it. Slow readers get their
/// own thread.
fn send(contents: &Arc<Contents>, format: String, fd: OwnedFd) {
    use nix::fcntl::{FcntlArg, OFlag, fcntl};
    let Some(index) = contents.0.iter().position(|(name, _)| *name == format) else {
        return;
    };
    let contents = Arc::clone(contents);
    std::thread::spawn(move || {
        // The receiver chose non-blocking mode for its end, which `write_all`
        // cannot handle.
        if let Ok(flags) = fcntl(fd.as_raw_fd(), FcntlArg::F_GETFL) {
            let flags = OFlag::from_bits_truncate(flags) - OFlag::O_NONBLOCK;
            let _ = fcntl(fd.as_raw_fd(), FcntlArg::F_SETFL(flags));
        }
        let _ = File::from(fd).write_all(&contents.0[index].1);
    });
}

#[derive(Default)]
struct State {
    /// Offers that were announced and not destroyed yet, with their formats.
    offers: HashMap<ObjectId, (Offer, Vec<String>)>,
    selection: Option<ObjectId>,
    /// Grows with every `selection` event.
    changes: u64,
    cancelled: bool,
}

impl State {
    fn select(&mut self, id: Option<ObjectId>) {
        self.changes += 1;
        if let Some(old) = self.selection.take()
            && let Some((offer, _)) = self.offers.remove(&old)
        {
            offer.destroy();
        }
        self.selection = id;
    }

    /// Primary selections are not ours to keep.
    fn discard(&mut self, id: ObjectId) {
        if let Some((offer, _)) = self.offers.remove(&id) {
            offer.destroy();
        }
    }
}

enum Manager {
    Ext(ext::Manager),
    Wlr(wlr::Manager),
}

impl Manager {
    fn create_source(&self, handle: &QueueHandle<State>, contents: Arc<Contents>) -> Source {
        match self {
            Self::Ext(manager) => Source::Ext(manager.create_data_source(handle, contents)),
            Self::Wlr(manager) => Source::Wlr(manager.create_data_source(handle, contents)),
        }
    }
}

enum Device {
    Ext(ext::Device),
    Wlr(wlr::Device),
}

impl Device {
    fn set_selection(&self, source: Option<&Source>) {
        match (self, source) {
            (Self::Ext(device), None) => device.set_selection(None),
            (Self::Wlr(device), None) => device.set_selection(None),
            (Self::Ext(device), Some(Source::Ext(source))) => device.set_selection(Some(source)),
            (Self::Wlr(device), Some(Source::Wlr(source))) => device.set_selection(Some(source)),
            // Both come from the same protocol.
            _ => {}
        }
    }
}

enum Offer {
    Ext(ext::Offer),
    Wlr(wlr::Offer),
}

impl Offer {
    fn receive(&self, format: String, fd: BorrowedFd) {
        match self {
            Self::Ext(offer) => offer.receive(format, fd),
            Self::Wlr(offer) => offer.receive(format, fd),
        }
    }

    fn destroy(&self) {
        match self {
            Self::Ext(offer) => offer.destroy(),
            Self::Wlr(offer) => offer.destroy(),
        }
    }
}

enum Source {
    Ext(ext::Source),
    Wlr(wlr::Source),
}

impl Source {
    fn offer(&self, format: String) {
        match self {
            Self::Ext(source) => source.offer(format),
            Self::Wlr(source) => source.offer(format),
        }
    }
}

/// Binds one data-control protocol and handles its events. The names it needs
/// (`manager`, `device`, `offer`, `source` and their types) come from the module
/// it is used in.
macro_rules! protocol {
    ($variant:ident) => {
        pub fn bind(
            globals: &GlobalList,
            handle: &QueueHandle<State>,
            seat: &wl_seat::WlSeat,
        ) -> Option<(super::Manager, super::Device)> {
            let manager: Manager = globals.bind(handle, 1..=1, ()).ok()?;
            let device = manager.get_data_device(seat, handle, ());
            Some((
                super::Manager::$variant(manager),
                super::Device::$variant(device),
            ))
        }

        delegate_noop!(State: Manager);

        impl Dispatch<Device, ()> for State {
            fn event(
                state: &mut State,
                _: &Device,
                event: device::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<State>,
            ) {
                match event {
                    device::Event::DataOffer { id } => {
                        state
                            .offers
                            .insert(id.id(), (super::Offer::$variant(id), Vec::new()));
                    }
                    device::Event::Selection { id } => state.select(id.map(|id| id.id())),
                    device::Event::PrimarySelection { id: Some(id) } => state.discard(id.id()),
                    _ => {}
                }
            }

            wayland_client::event_created_child!(State, Device, [
                device::EVT_DATA_OFFER_OPCODE => (Offer, ()),
            ]);
        }

        impl Dispatch<Offer, ()> for State {
            fn event(
                state: &mut State,
                offer: &Offer,
                event: offer::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<State>,
            ) {
                if let offer::Event::Offer { mime_type } = event
                    && let Some((_, formats)) = state.offers.get_mut(&offer.id())
                {
                    formats.push(mime_type);
                }
            }
        }

        impl Dispatch<Source, Arc<Contents>> for State {
            fn event(
                state: &mut State,
                source: &Source,
                event: source::Event,
                contents: &Arc<Contents>,
                _: &Connection,
                _: &QueueHandle<State>,
            ) {
                match event {
                    source::Event::Send { mime_type, fd } => send(contents, mime_type, fd),
                    source::Event::Cancelled => {
                        source.destroy();
                        state.cancelled = true;
                    }
                    _ => {}
                }
            }
        }
    };
}

mod ext {
    use super::*;
    pub use wayland_protocols::ext::data_control::v1::client::{
        ext_data_control_device_v1::{self as device, ExtDataControlDeviceV1 as Device},
        ext_data_control_manager_v1::ExtDataControlManagerV1 as Manager,
        ext_data_control_offer_v1::{self as offer, ExtDataControlOfferV1 as Offer},
        ext_data_control_source_v1::{self as source, ExtDataControlSourceV1 as Source},
    };
    protocol!(Ext);
}

mod wlr {
    use super::*;
    pub use wayland_protocols_wlr::data_control::v1::client::{
        zwlr_data_control_device_v1::{self as device, ZwlrDataControlDeviceV1 as Device},
        zwlr_data_control_manager_v1::ZwlrDataControlManagerV1 as Manager,
        zwlr_data_control_offer_v1::{self as offer, ZwlrDataControlOfferV1 as Offer},
        zwlr_data_control_source_v1::{self as source, ZwlrDataControlSourceV1 as Source},
    };
    protocol!(Wlr);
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

#[cfg(test)]
mod tests {
    use super::*;

    fn contents(items: &[(&str, &[u8])]) -> Contents {
        Contents(
            items
                .iter()
                .map(|(name, data)| (name.to_string(), data.to_vec()))
                .collect(),
        )
    }

    #[test]
    fn contents_survive_the_socket() {
        for original in [
            contents(&[]),
            contents(&[("text/plain", b"hello"), ("image/png", &[0, 255, 128, 0])]),
            contents(&[("text/plain", b"")]),
            contents(&[("application/x-binary", &[0xff, 0xfe, 0xc3, 0x28])]),
        ] {
            let decoded = Contents::from_bytes(&original.to_bytes()).unwrap();
            assert_eq!(decoded.0, original.0);
        }
    }

    #[test]
    fn broken_input_is_rejected() {
        let bytes = contents(&[("text/plain", b"hello")]).to_bytes();
        for cut in 1..bytes.len() {
            assert!(
                Contents::from_bytes(&bytes[..cut]).is_none(),
                "cut at {cut}"
            );
        }
        // A length far beyond the input, in the name and in the data.
        let mut huge = u32::MAX.to_le_bytes().to_vec();
        huge.extend(b"abc");
        assert!(Contents::from_bytes(&huge).is_none());
        let mut huge = 1u32.to_le_bytes().to_vec();
        huge.push(b'a');
        huge.extend(u64::MAX.to_le_bytes());
        huge.extend(b"abc");
        assert!(Contents::from_bytes(&huge).is_none());
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn keeps_only_formats_worth_saving() {
        let offered = names(&[
            "text/plain",
            "TARGETS",
            "text/plain",
            "MULTIPLE",
            "TIMESTAMP",
            "SAVE_TARGETS",
            "DELETE",
            "application/vnd.portal.filetransfer",
            "application/vnd.portal.files",
            "text/html",
        ]);
        assert_eq!(savable(&offered).unwrap(), ["text/plain", "text/html"]);
        assert_eq!(savable(&[]).unwrap(), Vec::<&str>::new());
    }

    #[test]
    fn password_managers_are_left_alone() {
        let offered = names(&["text/plain", "x-kde-passwordManagerHint"]);
        assert!(savable(&offered).is_none());
    }
}
