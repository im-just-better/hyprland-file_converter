//! Making pictures larger with a neural network, a tile at a time.
//!
//! The network only takes so much at once, and the graphics card only has so
//! much memory, so a picture is cut into tiles. Each tile comes with a border of
//! its real neighbours, which is cut off again, so that the seams do not show.

use crate::gpu::{Gpu, GpuKind};
use crate::job::Job;
use crate::ncnn::{self, Net, Settings};
use crate::tuning::Way;
use crate::vulkan::{self, Vulkan};
use crate::{graphics, tuning, upscale_cpu};
use anyhow::{Context, Result, bail};
use rayon::prelude::*;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::Duration;

/// Pixels of real neighbours around every tile. The network sees a little
/// further than this, but what it sees beyond has next to no effect.
pub const PAD: usize = 14;
/// Where a tile is at the edge of the frame, the border is only repeated pixels,
/// and the network needs fewer of them.
pub(crate) const EDGE: usize = 6;
/// The graphics memory that ncnn needs for one input pixel, with room.
const BYTES_PER_PIXEL: u64 = 1200;
/// The same for our own engine, at 4x with 16 bits: two layers of 64 numbers, the
/// last layer's 48, the error, the frame and the result. It has one set of
/// buffers, however many runs wait.
const ENGINE_BYTES_PER_PIXEL: u64 = 480;
/// Tiles that fail are cut into quarters, but not below this.
const SMALLEST_TILE: usize = 64;
/// One run on the card may take this long at most. A driver that is kept busy
/// for longer is reset (amdgpu does after 2 s on new kernels), and the desktop
/// stutters before that.
const LONGEST_RUN: f64 = 0.4;
/// Changed areas start and end at multiples of this.
const ALIGN: usize = 32;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Scale {
    Two,
    Four,
}

impl Scale {
    pub fn factor(self) -> usize {
        match self {
            Scale::Two => 2,
            Scale::Four => 4,
        }
    }

    /// Added to the name of the file that is made.
    pub fn suffix(self) -> &'static str {
        match self {
            Scale::Two => "_upscaled-2x",
            Scale::Four => "_upscaled-4x",
        }
    }
}

/// A kind of number that a picture is made of: 8 or 16 bits.
pub trait Sample: Copy + Send + Sync + Default + PartialEq {
    /// The brightest value.
    const MAX: Self;
    /// 0 to 1.
    fn to_unit(self) -> f32;
    /// Rounds and clamps to the range. What is not a number becomes 0.
    fn from_unit(value: f32) -> Self;
}

impl Sample for u8 {
    const MAX: Self = u8::MAX;

    fn to_unit(self) -> f32 {
        f32::from(self) * (1.0 / 255.0)
    }

    fn from_unit(value: f32) -> Self {
        // Float to integer casts saturate, and turn NaN into 0.
        (value * 255.0 + 0.5) as u8
    }
}

impl Sample for u16 {
    const MAX: Self = u16::MAX;

    fn to_unit(self) -> f32 {
        f32::from(self) * (1.0 / 65535.0)
    }

    fn from_unit(value: f32) -> Self {
        (value * 65535.0 + 0.5) as u16
    }
}

/// A picture to read from. Pixels are `step` samples apart, and the first
/// `channels` of them are used: 3 for color, 1 for gray. A larger `step` lets
/// the color and the alpha of one buffer be read without copying them apart.
#[derive(Clone, Copy)]
pub struct Frame<'a, T> {
    pub samples: &'a [T],
    pub width: usize,
    pub height: usize,
    pub step: usize,
    pub channels: usize,
}

/// A part of a frame, in pixels of the frame.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Rect {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
}

impl Rect {
    pub fn whole(width: usize, height: usize) -> Self {
        Self {
            x: 0,
            y: 0,
            width,
            height,
        }
    }

    pub fn pixels(self) -> usize {
        self.width * self.height
    }

    /// Up to four parts that cover it.
    fn quarters(self) -> impl Iterator<Item = Rect> {
        let halves = |start: usize, length: usize| {
            let first = length.div_ceil(2);
            [(start, first), (start + first, length - first)]
        };
        let [columns, rows] = [halves(self.x, self.width), halves(self.y, self.height)];
        rows.into_iter()
            .flat_map(move |(y, height)| {
                columns.into_iter().map(move |(x, width)| Rect {
                    x,
                    y,
                    width,
                    height,
                })
            })
            .filter(|part| part.pixels() > 0)
    }
}

/// What differs between two frames of `width` × `height` pixels of `step`
/// samples: the smallest rectangle around it, grown by `PAD` because the network
/// looks that far, and aligned outwards to multiples of 32 so that few
/// different sizes occur and a dither pattern stays in step. `None` when the
/// frames are the same, and the whole frame when the rectangle would be most of
/// it anyway.
pub fn changed_rect<T: PartialEq + Sync>(
    previous: &[T],
    current: &[T],
    (width, height): (usize, usize),
    step: usize,
) -> Option<Rect> {
    let row = width * step;
    let (left, right, top, bottom) = previous
        .par_chunks_exact(row)
        .zip(current.par_chunks_exact(row))
        .enumerate()
        // Equal rows are compared as a whole, which is fast; only the others
        // are looked through for the first and last pixel that differs.
        .filter(|(_, (old, new))| old != new)
        .map(|(y, (old, new))| {
            let differs = |(old, new): (&[T], &[T])| old != new;
            let pairs = || old.chunks_exact(step).zip(new.chunks_exact(step));
            let first = pairs().position(|(a, b)| differs((a, b))).unwrap_or(0);
            let last = pairs().rposition(|(a, b)| differs((a, b))).unwrap_or(first);
            (first, last + 1, y, y + 1)
        })
        .reduce_with(|a, b| (a.0.min(b.0), a.1.max(b.1), a.2.min(b.2), a.3.max(b.3)))?;
    let grow = |low: usize, high: usize, limit: usize| {
        let low = low.saturating_sub(PAD) / ALIGN * ALIGN;
        let high = ((high + PAD).div_ceil(ALIGN) * ALIGN).min(limit);
        (low, high)
    };
    let ((x0, x1), (y0, y1)) = (grow(left, right, width), grow(top, bottom, height));
    let rect = Rect {
        x: x0,
        y: y0,
        width: x1 - x0,
        height: y1 - y0,
    };
    // Most of the frame: one big run is cheaper than the bookkeeping.
    Some(if rect.pixels() * 5 > width * height * 4 {
        Rect::whole(width, height)
    } else {
        rect
    })
}

/// Copies `pixels`, which have `channels` samples and fill `rect`, into a canvas
/// that is `width` pixels wide.
pub fn paste<T: Copy>(canvas: &mut [T], width: usize, channels: usize, rect: Rect, pixels: &[T]) {
    let row = rect.width * channels;
    for (y, line) in pixels.chunks_exact(row).enumerate() {
        let at = ((rect.y + y) * width + rect.x) * channels;
        canvas[at..at + row].copy_from_slice(line);
    }
}

/// How a long run tells the outside about itself.
#[derive(Clone, Copy)]
pub struct Hooks<'a> {
    /// Gets how much is done, from 0 to 1, and is called from several threads.
    pub progress: &'a (dyn Fn(f32) + Sync),
    /// Asked between tiles, and on the processor inside them. A run that returns
    /// true ends with an error.
    pub cancelled: &'a (dyn Fn() -> bool + Sync),
}

impl Hooks<'_> {
    /// For a part of the work: its progress is mapped to `from..to` of ours.
    pub fn within<R>(&self, from: f32, to: f32, run: impl FnOnce(Hooks<'_>) -> R) -> R {
        let progress = |done: f32| (self.progress)(from + (to - from) * done);
        run(Hooks {
            progress: &progress,
            cancelled: self.cancelled,
        })
    }
}

/// Where the network runs: our own engine or ncnn on a graphics card, or our
/// own kernel on the processor.
enum Network {
    Own(Box<vulkan::Engine>),
    Card(Net),
    Processor(upscale_cpu::Network),
}

/// The network, and how much it can take at once.
pub struct Upscaler<'a> {
    /// Replaced when the card was lost. A tile holds the read lock until it is
    /// done with its result, which may belong to the network.
    net: RwLock<Option<Network>>,
    /// Counts the times that the network was loaded again.
    generation: AtomicUsize,
    /// Loaded again without a tile that worked since.
    strikes: AtomicUsize,
    /// Seconds to wait before each new try.
    pauses: [Duration; 3],
    scale: Scale,
    /// The card and what it was told to do, `None` on the processor, which is
    /// also where it goes when the card fails for good.
    target: Mutex<Option<(Gpu, Way)>>,
    /// The most pixels of a tile, without its border. Lowered when bigger ones
    /// turn out not to fit.
    tile: Mutex<(usize, usize)>,
    /// What the test of the card measured, in nanoseconds for a pixel of the
    /// source. 0 on the processor. Kept when the card fails for good.
    #[allow(dead_code)] // The video reads it.
    nanoseconds: f64,
    /// How many tiles are worked on at once. While one is on the card, the other
    /// is made ready or put together, which keeps the card busy.
    workers: usize,
    /// However many threads ask, only so many runs of the network are on the
    /// card at once.
    slots: Slots,
    /// Told when the card fails.
    job: Option<&'a Job>,
    /// For tests: 1 makes every run fail like a card that was lost, until the
    /// network is loaded again, and 2 for good.
    #[cfg(test)]
    pub broken: std::sync::atomic::AtomicU8,
    /// For tests: runs with more input pixels than this fail (0: no limit), as
    /// when the card is out of memory.
    #[cfg(test)]
    pub fail_above: AtomicUsize,
    /// For tests: how many runs failed that way, and how many were made.
    #[cfg(test)]
    pub failed_runs: AtomicUsize,
    #[cfg(test)]
    pub made_runs: AtomicUsize,
}

/// A counter that threads wait on.
struct Slots {
    free: Mutex<usize>,
    freed: Condvar,
}

struct Slot<'a>(&'a Slots);

impl Slots {
    fn take(&self) -> Slot<'_> {
        let mut free = self.free.lock().unwrap_or_else(|err| err.into_inner());
        while *free == 0 {
            free = self.freed.wait(free).unwrap_or_else(|err| err.into_inner());
        }
        *free -= 1;
        Slot(self)
    }
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        *self.0.free.lock().unwrap_or_else(|err| err.into_inner()) += 1;
        self.0.freed.notify_one();
    }
}

/// How the network is started.
#[derive(Clone, Copy)]
enum Start<'a> {
    /// The first card that works, with the way that was found by testing; the job
    /// hears what goes on.
    Auto(Option<&'a Job>),
    Processor,
    #[cfg(test)]
    Fixed(Way),
}

/// The size that tiles are cut to for this card with this way, before the time
/// limit.
pub fn card_tile(gpu: &Gpu, way: Way) -> (usize, usize) {
    // The time limit and the memory make it smaller for slow cards.
    match way {
        Way::Engine => fit_tile((1920, 1088), 1, ENGINE_BYTES_PER_PIXEL, gpu.memory),
        Way::Ncnn(_) => fit_tile((1920, 1088), 2, BYTES_PER_PIXEL, gpu.memory),
    }
}

/// What the test of a card is given as its tile: ncnn's, the smaller.
pub fn test_tile(gpu: &Gpu) -> (usize, usize) {
    card_tile(gpu, Way::Ncnn(Settings::SAFE))
}

/// How a note begins that says that the work will take long. Its second line, if
/// it has one, says more.
pub const SLOW: &str = "This will be slow";

/// The note for work that the processor does because of what `why` says.
pub fn slow_on_processor(why: &str) -> String {
    format!("{SLOW}: using the processor\n{why}")
}

/// An integrated card that needs more than this (nanoseconds per pixel) is slow
/// for the user: less than two 1080p frames a second. An RTX 3060 needs 27 with
/// our own engine, and 85 with ncnn.
const SLOW_FOR_THE_USER: f64 = 300.0;

/// What the user is told when the work starts. `failed` is the note about a card
/// that did not work, `hint` what is missing or wrong in the system, and
/// `has_card` whether any card has a Vulkan driver that works.
fn start_note(
    used: Option<(GpuKind, f64)>,
    failed: Option<String>,
    hint: Option<String>,
    has_card: bool,
) -> Option<String> {
    let why = match used {
        Some((GpuKind::Discrete, _)) => return failed,
        Some((_, nanoseconds)) if nanoseconds <= SLOW_FOR_THE_USER => return failed.or(hint),
        Some(_) if failed.is_none() && hint.is_some() => "no working GPU driver",
        Some(_) => "no dedicated graphics card",
        None if has_card => "using the processor",
        None if hint.is_some() => "no working GPU driver",
        None => "no graphics card found",
    };
    Some(match failed.or(hint) {
        Some(more) => format!("{SLOW}: {why}\n{more}"),
        None => format!("{SLOW}: {why}"),
    })
}

/// What the user is told when the first card did not work and another does.
fn failed_card_note(failed: u32, used: u32) -> String {
    let (failed_name, used_name) = (graphics::vendor_name(failed), graphics::vendor_name(used));
    if failed == used {
        format!("{failed_name} card failed: using another one")
    } else {
        format!("{failed_name} card failed: using the {used_name} one")
    }
}

/// What the processor works on, as much as a card: the kernel cuts it up itself,
/// and small tiles cost 1.5 times the time, for their borders.
const PROCESSOR_TILE: (usize, usize) = (1920, 1088);

/// Set in the worker that was told to keep to the processor.
static PROCESSOR_ONLY: AtomicBool = AtomicBool::new(false);

/// From now on `for_job` makes an upscaler that uses the processor only.
pub fn use_processor_only() {
    PROCESSOR_ONLY.store(true, Ordering::SeqCst);
}

impl<'a> Upscaler<'a> {
    #[cfg(test)]
    pub fn new(scale: Scale) -> Result<Self> {
        Self::open(scale, Start::Auto(None))
    }

    /// Like `new`, and tells `job` what the user should know: that the card is
    /// being tested, or what is wrong with it.
    pub fn for_job(scale: Scale, job: &'a Job) -> Result<Self> {
        if PROCESSOR_ONLY.load(Ordering::SeqCst) {
            return Self::open(scale, Start::Processor);
        }
        Self::open(scale, Start::Auto(Some(job)))
    }

    /// Ends the use of the network. A worker leaves right after this, and the
    /// system takes a card back faster than the driver gives it back piece by
    /// piece.
    pub fn finish(self) {
        if crate::worker::is_worker() {
            std::mem::forget(self);
        }
    }

    /// The processor only: about 1.2 s for a 1080p picture at 2x. ncnn is not
    /// used for it, so no graphics driver is loaded.
    #[cfg(test)]
    pub fn on_cpu(scale: Scale) -> Result<Self> {
        Self::open(scale, Start::Processor)
    }

    /// With a way that the test did not choose.
    #[cfg(test)]
    pub fn with_way(scale: Scale, way: Way) -> Result<Self> {
        Self::open(scale, Start::Fixed(way))
    }

    fn open(scale: Scale, start: Start<'a>) -> Result<Self> {
        let job = match start {
            Start::Auto(job) => job,
            _ => None,
        };
        let processor = matches!(start, Start::Processor);
        let note = |text: Option<&str>| {
            if let Some(job) = job {
                job.note(text.map(str::to_string));
            }
        };
        // Without a Vulkan driver there is no card, and the processor goes on.
        let vulkan = if processor {
            None
        } else {
            Vulkan::start()
                .map_err(|_| {
                    if job.is_some() {
                        let hint = graphics::hint_here(&[], None);
                        note(start_note(None, None, hint, false).as_deref());
                    }
                })
                .ok()
        };
        // The first card of the list that has a way that is right and not slower
        // than the processor. The others are told apart by why they failed:
        // (vendor, whether the processor is simply faster).
        let mut found: Option<(Network, Gpu, Way, f64)> = None;
        let mut failures: Vec<(u32, bool)> = Vec::new();
        // The memory of a card is only asked for when it comes to its turn.
        let cards = vulkan.iter().flat_map(|vulkan| {
            vulkan
                .usable()
                .into_iter()
                .map(|card| vulkan.with_memory(&card))
        });
        for gpu in cards {
            let vulkan = vulkan.as_ref().expect("the cards came from it");
            let (chosen, slow);
            match start {
                #[cfg(test)]
                Start::Fixed(fixed) => (chosen, slow) = (Some((fixed, 0.0)), false),
                _ => {
                    let cancelled = || job.is_some_and(Job::is_cancelled);
                    let testing = || note(Some("First time: testing your graphics card…"));
                    let choice =
                        tuning::choose(scale, vulkan, &gpu, test_tile(&gpu), &cancelled, &testing)?;
                    note(None);
                    slow = choice.slow();
                    chosen = choice.way.map(|way| (way, choice.nanoseconds));
                }
            }
            // A card that cannot even load the network is as good as none.
            let net = chosen.and_then(|(way, nanoseconds)| {
                let net = load(scale, vulkan, &gpu, way).ok()?;
                Some((net, gpu.clone(), way, nanoseconds))
            });
            if net.is_some() {
                found = net;
                break;
            }
            failures.push((gpu.vendor, slow));
        }
        if let Some(vulkan) = vulkan.as_ref().filter(|_| job.is_some()) {
            let first_failed = failures.first().filter(|(_, slow)| !slow);
            let all_slow = !failures.is_empty() && failures.iter().all(|(_, slow)| *slow);
            let used = found.as_ref().map(|(_, gpu, _, _)| gpu);
            let cards = vulkan.cards();
            // Cards that only ncnn can drive, and ncnn is not there: say so, not
            // that the driver is old.
            let without_ncnn = ncnn::missing().filter(|_| {
                used.is_none() && !failures.is_empty() && !cards.iter().any(|card| card.engine)
            });
            let failed = match (used, first_failed) {
                (Some(gpu), Some((vendor, _))) => Some(failed_card_note(*vendor, gpu.vendor)),
                (None, _) if all_slow => Some("Your processor is faster than the card".into()),
                _ => without_ncnn,
            };
            let hint = match failed {
                Some(_) => None,
                None => graphics::hint_here(&cards, used),
            };
            let speed = found.as_ref().map(|(_, gpu, _, ns)| (gpu.kind, *ns));
            let text = start_note(speed, failed, hint, !failures.is_empty());
            if let Some(text) = text {
                note(Some(&text));
            }
        }
        let (net, target, tile, workers, nanoseconds) = match found {
            Some((net, gpu, way, nanoseconds)) => {
                crate::worker::on_card(Some((way.name(), &tuning::key(scale, &gpu))));
                let tile = limit_run(card_tile(&gpu, way), nanoseconds);
                (net, Some((gpu, way)), tile, 2, nanoseconds)
            }
            None => (
                Network::Processor(upscale_cpu::load(scale)?),
                None,
                PROCESSOR_TILE,
                1,
                0.0,
            ),
        };
        // One run at a time on the card. Two at once made the graphics driver fail
        // on an RTX 3060 in about one test run in seven (Xid 13, device lost; none
        // in 72 runs with one). It costs 10 to 15% of the speed: the second thread
        // still prepares the next tile while the first one is on the card.
        let runs = 1;
        Ok(Self {
            net: RwLock::new(Some(net)),
            generation: AtomicUsize::new(0),
            strikes: AtomicUsize::new(0),
            pauses: [1, 3, 10].map(Duration::from_secs),
            scale,
            target: Mutex::new(target),
            tile: Mutex::new(tile),
            nanoseconds,
            workers,
            slots: Slots {
                free: Mutex::new(runs),
                freed: Condvar::new(),
            },
            job,
            #[cfg(test)]
            broken: Default::default(),
            #[cfg(test)]
            fail_above: AtomicUsize::new(0),
            #[cfg(test)]
            failed_runs: AtomicUsize::new(0),
            #[cfg(test)]
            made_runs: AtomicUsize::new(0),
        })
    }

    /// What the card runs with, `None` on the processor.
    #[cfg(test)]
    pub fn way(&self) -> Option<Way> {
        self.target
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .as_ref()
            .map(|(_, way)| *way)
    }

    /// Nanoseconds for a pixel of the source that the test of the card measured.
    /// `None` on the processor or when it is not known.
    #[allow(dead_code)] // The video reads it.
    pub fn nanoseconds(&self) -> Option<f64> {
        (self.nanoseconds > 0.0).then_some(self.nanoseconds)
    }

    /// How many frames can be worked on at once.
    pub fn workers(&self) -> usize {
        self.workers
    }

    pub fn scale(&self) -> Scale {
        self.scale
    }

    /// Whether the graphics card does the work.
    #[cfg(test)]
    pub fn on_gpu(&self) -> bool {
        self.net
            .read()
            .unwrap_or_else(|err| err.into_inner())
            .as_ref()
            .is_some_and(|net| !matches!(net, Network::Processor(_)))
    }

    #[cfg(test)]
    pub fn no_pauses(&mut self) {
        self.pauses = [Duration::ZERO; 3];
    }

    /// How often the network was loaded again.
    #[cfg(test)]
    pub fn reloads(&self) -> usize {
        self.generation.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub fn limit_tile(&mut self, width: usize, height: usize) {
        *self.tile.get_mut().unwrap() = (width, height);
    }

    /// The most that a tile may have now.
    pub fn tile_limit(&self) -> (usize, usize) {
        *self.tile.lock().unwrap_or_else(|err| err.into_inner())
    }

    /// A tile of this size works: bigger ones are not tried any more.
    fn lower_tile(&self, (width, height): (usize, usize)) {
        let mut tile = self.tile.lock().unwrap_or_else(|err| err.into_inner());
        *tile = (tile.0.min(width), tile.1.min(height));
    }

    /// Makes `rect` of `frame` larger, as `channels` samples per pixel, row after
    /// row. The result is `scale` times as wide and high as `rect`. Video uses
    /// this for the part of a frame that changed.
    pub fn upscale_rect<T: Sample>(
        &self,
        frame: &Frame<'_, T>,
        rect: Rect,
        hooks: Hooks<'_>,
    ) -> Result<Vec<T>> {
        let needed = (frame.width * frame.height).saturating_sub(1) * frame.step + frame.channels;
        let inside = rect.x + rect.width <= frame.width && rect.y + rect.height <= frame.height;
        if !matches!(frame.channels, 1 | 3)
            || frame.step < frame.channels
            || frame.samples.len() < needed
            || !inside
            || rect.pixels() == 0
        {
            bail!("The upscaler was given a picture of the wrong size.");
        }

        let tiles = grid(rect, self.tile_limit());
        // A frame that is a single tile, which video is mostly, needs no
        // putting together, and the 25 MB copy that it takes.
        if let [tile] = tiles[..] {
            if (hooks.cancelled)() {
                bail!("Cancelled");
            }
            if let Ok(pixels) = self.run_tile(frame, tile, hooks) {
                (hooks.progress)(1.0);
                return Ok(pixels);
            }
            // Perhaps it was too much for the card: its quarters follow below.
        }
        let total = rect.pixels() as f32;
        let scale = self.scale.factor();
        let sink = Sink {
            rect,
            scale,
            channels: frame.channels,
            buffer: Mutex::new(vec![
                T::default();
                rect.pixels() * scale * scale * frame.channels
            ]),
        };
        let next = AtomicUsize::new(0);
        let done = AtomicUsize::new(0);
        let stop = AtomicBool::new(false);
        let failure = Mutex::new(None);
        let fail = |err: anyhow::Error| {
            stop.store(true, Ordering::SeqCst);
            failure
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .get_or_insert(err);
        };

        std::thread::scope(|scope| {
            for _ in 0..self.workers.min(tiles.len()) {
                scope.spawn(|| {
                    while !stop.load(Ordering::SeqCst) {
                        let Some(&tile) = tiles.get(next.fetch_add(1, Ordering::SeqCst)) else {
                            break;
                        };
                        // Only the processor reports inside a tile, and one tile is
                        // on it at a time, so its share starts where the last ended.
                        let before = done.load(Ordering::SeqCst) as f32 / total;
                        let to = before + tile.pixels() as f32 / total;
                        let result = hooks.within(before, to, |hooks| {
                            self.tile(frame, tile, &sink, hooks, &stop)
                        });
                        match result {
                            Ok(()) => {
                                let finished =
                                    done.fetch_add(tile.pixels(), Ordering::SeqCst) + tile.pixels();
                                (hooks.progress)(finished as f32 / total);
                            }
                            Err(err) => fail(err),
                        }
                    }
                });
            }
        });
        if let Some(err) = failure.into_inner().unwrap_or_else(|err| err.into_inner()) {
            return Err(err);
        }
        Ok(sink
            .buffer
            .into_inner()
            .unwrap_or_else(|err| err.into_inner()))
    }

    /// Does one tile. When it fails, which happens when the graphics card is out
    /// of memory, the four quarters are tried instead.
    fn tile<T: Sample>(
        &self,
        frame: &Frame<'_, T>,
        tile: Rect,
        sink: &Sink<T>,
        hooks: Hooks<'_>,
        stop: &AtomicBool,
    ) -> Result<()> {
        let cancelled = hooks.cancelled;
        // The quarters of a tile do not report their progress one by one.
        let quarters = Hooks {
            progress: &|_| {},
            cancelled,
        };
        if cancelled() {
            bail!("Cancelled");
        }
        // Another tile has failed for good: the card is probably gone, and its
        // quarters would fail one by one.
        if stop.load(Ordering::SeqCst) {
            bail!("Stopped");
        }
        // Larger than what works now (the processor takes less than the card
        // did, and a tile that did not fit has lowered the limit): in parts.
        let limit = self.tile_limit();
        if (tile.width > limit.0 || tile.height > limit.1)
            && tile.width.max(tile.height) > SMALLEST_TILE
        {
            return tile
                .quarters()
                .try_for_each(|part| self.tile(frame, part, sink, quarters, stop));
        }
        let seen = self.generation.load(Ordering::SeqCst);
        match self.run_tile(frame, tile, hooks) {
            Ok(pixels) => {
                sink.put(tile, &pixels);
                Ok(())
            }
            Err(_) if tile.width.max(tile.height) <= SMALLEST_TILE => {
                // Not for want of memory, so the card is probably gone. Load
                // everything again, or go on the processor, and then this tile
                // once more.
                if self.recover(seen, cancelled) {
                    return self.tile(frame, tile, sink, hooks, stop);
                }
                if cancelled() {
                    bail!("Cancelled");
                }
                bail!("The upscaler stopped working.")
            }
            Err(_) => {
                tile.quarters()
                    .try_for_each(|part| self.tile(frame, part, sink, quarters, stop))?;
                // The quarters worked and the whole did not: for want of
                // memory, so the others need not try that again. Not so after
                // the card was loaded again, which was not for the memory, nor
                // for a narrow tile from the edge: larger ones have worked.
                let limit = self.tile_limit();
                let large = tile.width * tile.height * 2 >= limit.0 * limit.1;
                if large && self.generation.load(Ordering::SeqCst) == seen {
                    self.lower_tile((tile.width.div_ceil(2), tile.height.div_ceil(2)));
                }
                Ok(())
            }
        }
    }

    /// Makes `tile` larger. On the processor `hooks` hear how far it is, and a
    /// cancel ends the run with the error "Cancelled".
    fn run_tile<T: Sample>(
        &self,
        frame: &Frame<'_, T>,
        tile: Rect,
        hooks: Hooks<'_>,
    ) -> Result<Vec<T>> {
        let borders = Borders::of(tile, (frame.width, frame.height));
        let (width, height) = borders.grow(tile);
        let scale = self.scale.factor();
        // Kept until the result is used: it may live in memory of the network.
        let net = self.net.read().unwrap_or_else(|err| err.into_inner());
        let net = net.as_ref().context("The upscaler is not loaded.")?;
        // Filled before the slot is taken, so the other worker can run meanwhile.
        match net {
            Network::Own(engine) => {
                // The engine has a turn of its own, and copies to and from its
                // staging memory beside it.
                self.check_for_tests(true, width * height)?;
                let pixels = engine.run(frame, tile)?;
                self.strikes.store(0, Ordering::SeqCst);
                Ok(pixels)
            }
            Network::Card(net) => {
                let mut input = net.input(width, height)?;
                planes(frame, tile, borders, input.planes());
                self.check_for_tests(true, width * height)?;
                let output = {
                    let _slot = self.slots.take();
                    net.run(&input)?
                };
                self.strikes.store(0, Ordering::SeqCst);
                let planes = [output.plane(0), output.plane(1), output.plane(2)];
                Ok(interleave(
                    planes,
                    output.width,
                    scale,
                    tile,
                    borders,
                    frame.channels,
                ))
            }
            Network::Processor(net) => {
                let mut input = vec![0_f32; 3 * width * height];
                planes(frame, tile, borders, three_mut(&mut input));
                self.check_for_tests(false, width * height)?;
                let part = |share: f32| {
                    (hooks.progress)(share);
                    !(hooks.cancelled)()
                };
                let output = {
                    let _slot = self.slots.take();
                    net.run(&input, (width, height), &part)
                };
                let Some(output) = output else {
                    bail!("Cancelled");
                };
                self.strikes.store(0, Ordering::SeqCst);
                Ok(interleave(
                    three(&output),
                    width * scale,
                    scale,
                    tile,
                    borders,
                    frame.channels,
                ))
            }
        }
    }

    /// For tests: fails the way a card that is out of memory or lost does.
    fn check_for_tests(&self, card: bool, pixels: usize) -> Result<()> {
        #[cfg(test)]
        {
            let too_big = self.fail_above.load(Ordering::SeqCst);
            if too_big != 0 && pixels > too_big {
                self.failed_runs.fetch_add(1, Ordering::SeqCst);
                bail!("The upscaler failed (-3).");
            }
            if self.broken.load(Ordering::SeqCst) != 0 && card {
                bail!("The upscaler failed (-4).");
            }
            self.made_runs.fetch_add(1, Ordering::SeqCst);
        }
        #[cfg(not(test))]
        let _ = (card, pixels);
        Ok(())
    }

    /// Loads the network and the graphics instance again, after a pause, for the
    /// card that was lost with a suspend or a driver reset. It waits for the
    /// other worker to leave the network first. The fourth time without a tile
    /// that worked in between the processor takes over, for the rest of the
    /// job. `seen` is how often it was loaded when the failing tile began: if
    /// more, another worker did it already. False when there is nothing to
    /// load: the processor failed too, or the job was cancelled.
    fn recover(&self, seen: usize, cancelled: &(dyn Fn() -> bool + Sync)) -> bool {
        let mut net = self.net.write().unwrap_or_else(|err| err.into_inner());
        if self.generation.load(Ordering::SeqCst) != seen {
            return net.is_some();
        }
        let target = self
            .target
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone();
        let Some(target) = target else {
            return false;
        };
        // A card that cannot be loaded yet gets the next, longer pause.
        while let Some(pause) = self.pauses.get(self.strikes.fetch_add(1, Ordering::SeqCst)) {
            let end = std::time::Instant::now() + *pause;
            while let Some(left) = end.checked_duration_since(std::time::Instant::now()) {
                if cancelled() {
                    return false;
                }
                std::thread::sleep(left.min(Duration::from_millis(100)));
            }
            // The old network goes first, so that the last user of the graphics
            // instance destroys it, and the new one starts a fresh one: a lost
            // card needs a new instance, and may have another place in the list.
            drop(net.take());
            let reload = || -> Result<Network> {
                let vulkan = Vulkan::start()?;
                let gpu = vulkan
                    .same_card(&target.0)
                    .context("The graphics card is gone.")?;
                load(self.scale, &vulkan, &gpu, target.1)
            };
            *net = reload().ok();
            #[cfg(test)]
            self.broken
                .compare_exchange(1, 0, Ordering::SeqCst, Ordering::SeqCst)
                .ok();
            self.generation.fetch_add(1, Ordering::SeqCst);
            if net.is_some() {
                return true;
            }
        }
        // The card does not come back: the processor does the rest.
        drop(net.take());
        *net = upscale_cpu::load(self.scale).ok().map(Network::Processor);
        *self.target.lock().unwrap_or_else(|err| err.into_inner()) = None;
        self.lower_tile(PROCESSOR_TILE);
        if let Some(job) = self.job {
            job.note(Some(slow_on_processor("The graphics card failed")));
        }
        crate::worker::on_card(None);
        self.generation.fetch_add(1, Ordering::SeqCst);
        net.is_some()
    }
}

/// The network on `gpu`, in this way.
fn load(scale: Scale, vulkan: &Arc<Vulkan>, gpu: &Gpu, way: Way) -> Result<Network> {
    Ok(match way {
        Way::Engine => Network::Own(Box::new(vulkan::Engine::load(vulkan, gpu, scale)?)),
        Way::Ncnn(settings) => Network::Card(Net::load(scale, gpu.clone(), settings)?),
    })
}

/// The pixels around a tile that the network gets to see.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Borders {
    pub(crate) left: usize,
    pub(crate) right: usize,
    pub(crate) top: usize,
    pub(crate) bottom: usize,
}

impl Borders {
    /// `PAD` where there are real neighbours, `EDGE` at the edge of the frame.
    pub(crate) fn of(tile: Rect, (width, height): (usize, usize)) -> Self {
        let side = |touches: bool| if touches { EDGE } else { PAD };
        Self {
            left: side(tile.x == 0),
            right: side(tile.x + tile.width == width),
            top: side(tile.y == 0),
            bottom: side(tile.y + tile.height == height),
        }
    }

    /// The size of what the network is given for `tile`.
    pub(crate) fn grow(self, tile: Rect) -> (usize, usize) {
        (
            tile.width + self.left + self.right,
            tile.height + self.top + self.bottom,
        )
    }
}

/// Where the results of the tiles are put together.
struct Sink<T> {
    rect: Rect,
    scale: usize,
    channels: usize,
    buffer: Mutex<Vec<T>>,
}

impl<T: Sample> Sink<T> {
    /// Copies the already enlarged tile to its place.
    fn put(&self, tile: Rect, pixels: &[T]) {
        let samples = self.scale * self.channels;
        let row = tile.width * samples;
        let stride = self.rect.width * samples;
        let start = (tile.y - self.rect.y) * self.scale * stride + (tile.x - self.rect.x) * samples;
        let mut buffer = self.buffer.lock().unwrap_or_else(|err| err.into_inner());
        for (y, line) in pixels.chunks_exact(row).enumerate() {
            let at = start + y * stride;
            buffer[at..at + row].copy_from_slice(line);
        }
    }
}

/// Tiles that cover `rect`, about as large as each other and no larger than
/// `most`.
fn grid(rect: Rect, most: (usize, usize)) -> Vec<Rect> {
    let columns = rect.width.div_ceil(most.0);
    let rows = rect.height.div_ceil(most.1);
    let edge = |start: usize, length: usize, count: usize, index: usize| {
        (
            start + index * length / count,
            start + (index + 1) * length / count,
        )
    };
    let mut tiles = Vec::with_capacity(columns * rows);
    for row in 0..rows {
        let (top, bottom) = edge(rect.y, rect.height, rows, row);
        for column in 0..columns {
            let (left, right) = edge(rect.x, rect.width, columns, column);
            tiles.push(Rect {
                x: left,
                y: top,
                width: right - left,
                height: bottom - top,
            });
        }
    }
    tiles
}

/// The largest tile that fits in `memory` for `workers` runs at once that need
/// `bytes` for an input pixel, using at most half of it, because the card has
/// other things to do.
fn fit_tile(most: (usize, usize), workers: u64, bytes: u64, memory: u64) -> (usize, usize) {
    if memory == 0 {
        // Unknown.
        return (most.0.min(512), most.1.min(512));
    }
    shrink_to(most, memory / 2 / (workers * bytes))
}

/// A tile that one run of takes at most `LONGEST_RUN`, when the card needs
/// `nanoseconds` for a pixel. Unknown speed: no limit.
fn limit_run(tile: (usize, usize), nanoseconds: f64) -> (usize, usize) {
    if !nanoseconds.is_finite() || nanoseconds <= 0.0 {
        return tile;
    }
    shrink_to(tile, (LONGEST_RUN * 1e9 / nanoseconds) as u64)
}

/// The pixels that the network is given for a tile: with its borders.
fn bordered((width, height): (usize, usize)) -> u64 {
    ((width + 2 * PAD) * (height + 2 * PAD)) as u64
}

/// `most`, made smaller with the same shape until the tile and its borders are
/// at most `room` pixels, but not below `SMALLEST_TILE`.
fn shrink_to(most: (usize, usize), room: u64) -> (usize, usize) {
    let wanted = bordered(most);
    if wanted <= room {
        return most;
    }
    let shrink = (room as f64 / wanted as f64).sqrt();
    let side = |value: usize| {
        let with_border = (value + 2 * PAD) as f64 * shrink;
        (with_border as usize)
            .saturating_sub(2 * PAD)
            .max(SMALLEST_TILE)
    };
    (side(most.0), side(most.1))
}

/// One buffer as three planes, which are a third of it each.
pub(crate) fn three_mut(buffer: &mut [f32]) -> [&mut [f32]; 3] {
    let len = buffer.len() / 3;
    let (first, rest) = buffer.split_at_mut(len);
    let (second, third) = rest.split_at_mut(len);
    [first, second, third]
}

pub(crate) fn three(buffer: &[f32]) -> [&[f32]; 3] {
    let len = buffer.len() / 3;
    [&buffer[..len], &buffer[len..2 * len], &buffer[2 * len..]]
}

/// The tile and its borders as three planes of numbers from 0 to 1. Beyond the
/// edge of the frame the outermost pixels are repeated, which does not leave
/// the dark rims that zeros would.
pub(crate) fn planes<T: Sample>(
    frame: &Frame<'_, T>,
    tile: Rect,
    borders: Borders,
    planes: [&mut [f32]; 3],
) {
    let (width, _) = borders.grow(tile);
    let column_offsets: Vec<usize> = (0..width)
        .map(|x| {
            (tile.x + x)
                .saturating_sub(borders.left)
                .min(frame.width - 1)
                * frame.step
        })
        .collect();
    // The planes are not cleared: every element of every row is written here.
    planes
        .into_par_iter()
        .enumerate()
        .for_each(|(plane, data)| {
            data.par_chunks_mut(width)
                .enumerate()
                .for_each(|(row, line)| {
                    let y = (tile.y + row)
                        .saturating_sub(borders.top)
                        .min(frame.height - 1);
                    let source = &frame.samples[y * frame.width * frame.step..];
                    // Gray is the same in all three planes.
                    let channel = plane.min(frame.channels - 1);
                    for (value, offset) in line.iter_mut().zip(&column_offsets) {
                        *value = source[offset + channel].to_unit();
                    }
                });
        });
}

/// Cuts the border off the result and writes what is left as whole numbers, a
/// pixel after the other. Gray is the mean of the three planes. At 4K this
/// takes a few milliseconds, because it runs on all cores. `row_length` is the
/// length of a row of the planes.
pub(crate) fn interleave<T: Sample>(
    planes: [&[f32]; 3],
    row_length: usize,
    scale: usize,
    tile: Rect,
    borders: Borders,
    channels: usize,
) -> Vec<T> {
    let (width, height) = (tile.width * scale, tile.height * scale);
    let (left, top) = (borders.left * scale, borders.top * scale);
    let mut pixels = vec![T::default(); width * height * channels];
    pixels
        .par_chunks_mut(width * channels)
        .enumerate()
        .for_each(|(y, line)| {
            let start = (top + y) * row_length + left;
            let [red, green, blue] = planes.map(|plane| &plane[start..start + width]);
            if channels == 3 {
                for (x, pixel) in line.as_chunks_mut::<3>().0.iter_mut().enumerate() {
                    pixel[0] = T::from_unit(red[x]);
                    pixel[1] = T::from_unit(green[x]);
                    pixel[2] = T::from_unit(blue[x]);
                }
            } else {
                for (x, value) in line.iter_mut().enumerate() {
                    *value = T::from_unit((red[x] + green[x] + blue[x]) * (1.0 / 3.0));
                }
            }
        });
    pixels
}

/// What the tests of the modules that use the network have in common.
#[cfg(test)]
pub mod testing {
    use super::*;
    use std::sync::MutexGuard;

    /// The network on the card, or nothing where the library is not installed.
    /// Tests take turns with it: several networks started and stopped at the
    /// same time have made the graphics driver fail.
    pub fn engine(scale: Scale) -> Option<(MutexGuard<'static, ()>, Upscaler<'static>)> {
        engine_on(scale, true)
    }

    pub fn engine_on(
        scale: Scale,
        gpu: bool,
    ) -> Option<(MutexGuard<'static, ()>, Upscaler<'static>)> {
        // The processor needs no library.
        let turn = if gpu { take_turn()? } else { turn() };
        let up = if gpu {
            Upscaler::new(scale)
        } else {
            Upscaler::on_cpu(scale)
        };
        Some((turn, up.unwrap()))
    }

    /// For tests that need a card: nothing where there is none.
    pub fn take_turn() -> Option<MutexGuard<'static, ()>> {
        let turn = turn();
        let cards = Vulkan::start().ok()?.usable();
        (!cards.is_empty()).then_some(turn)
    }

    pub fn turn() -> MutexGuard<'static, ()> {
        static TURN: Mutex<()> = Mutex::new(());
        TURN.lock().unwrap_or_else(|err| err.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_round_and_clamp() {
        assert_eq!(u8::from_unit(0.5), 128);
        assert_eq!(u8::from_unit(-3.0), 0);
        assert_eq!(u8::from_unit(7.0), 255);
        assert_eq!(u8::from_unit(f32::NAN), 0);
        assert_eq!(u16::from_unit(1.0), 65535);
        assert_eq!(u16::from_unit(f32::NAN), 0);
        for value in [0, 1, 127, 128, 254, 255] {
            assert_eq!(u8::from_unit(u8::to_unit(value)), value);
        }
        for value in [0, 1, 257, 40000, 65535] {
            assert_eq!(u16::from_unit(u16::to_unit(value)), value);
        }
    }

    #[test]
    fn tiles_cover_the_rectangle_once() {
        let rect = Rect {
            x: 5,
            y: 7,
            width: 4001,
            height: 2161,
        };
        let tiles = grid(rect, (1920, 1088));
        assert_eq!(tiles.len(), 3 * 2);
        let mut covered = vec![0_u8; rect.width * rect.height];
        for tile in &tiles {
            assert!(tile.width <= 1920 && tile.height <= 1088);
            for y in tile.y..tile.y + tile.height {
                for x in tile.x..tile.x + tile.width {
                    covered[(y - rect.y) * rect.width + x - rect.x] += 1;
                }
            }
        }
        assert!(covered.iter().all(|count| *count == 1));
        assert_eq!(grid(Rect::whole(1, 1), (512, 512)), [Rect::whole(1, 1)]);
    }

    #[test]
    fn quarters_cover_the_tile() {
        let tile = Rect {
            x: 3,
            y: 4,
            width: 101,
            height: 1,
        };
        let parts: Vec<Rect> = tile.quarters().collect();
        assert_eq!(parts.iter().map(|part| part.pixels()).sum::<usize>(), 101);
        assert_eq!(parts.len(), 2);
    }

    #[test]
    fn tiles_shrink_to_the_memory() {
        let gigabyte = 1_u64 << 30;
        let fit = |memory| fit_tile((1920, 1088), 2, BYTES_PER_PIXEL, memory);
        assert_eq!(fit(12 * gigabyte), (1920, 1088));
        let (width, height) = fit(gigabyte);
        let used = 2 * ((width + 2 * PAD) * (height + 2 * PAD)) as u64 * BYTES_PER_PIXEL;
        assert!(used <= gigabyte / 2, "{width}x{height} needs {used}");
        assert!(width < 1920 && height < 1088);
        assert_eq!(fit(0), (512, 512));
        assert_eq!(fit(1), (SMALLEST_TILE, SMALLEST_TILE));
        // The engine needs less for a pixel, and one set of buffers: more fits.
        let engine = fit_tile((1920, 1088), 1, ENGINE_BYTES_PER_PIXEL, gigabyte);
        assert!(engine.0 * engine.1 > width * height, "{engine:?}");
    }

    #[test]
    fn a_slow_card_gets_tiles_that_one_run_finishes_in_time() {
        let time = |tile: (usize, usize), ns: f64| bordered(tile) as f64 * ns * 1e-9;
        // The RTX 3060 (about 85 ns with ncnn, 27 with the engine) keeps its tile.
        assert_eq!(limit_run((1920, 1088), 130.0), (1920, 1088));
        assert_eq!(limit_run((1920, 1088), 0.0), (1920, 1088));
        assert_eq!(limit_run((1920, 1088), f64::NAN), (1920, 1088));
        // A card ten times slower gets about a tenth of the pixels, same shape.
        let slow = limit_run((1920, 1088), 1300.0);
        assert!(slow.0 < 1920 && slow.1 < 1088);
        assert!(time(slow, 1300.0) <= LONGEST_RUN, "{slow:?}");
        assert!(time(slow, 1300.0) > LONGEST_RUN * 0.8, "{slow:?}");
        let shape = |tile: (usize, usize)| tile.0 as f64 / tile.1 as f64;
        assert!((shape(slow) - shape((1920, 1088))).abs() < 0.05);
        // Never below the smallest.
        assert_eq!(limit_run((512, 512), 1e12), (SMALLEST_TILE, SMALLEST_TILE));
    }

    /// A noisy picture of `width` x `height` pixels, as 8-bit colors.
    fn noise(width: usize, height: usize) -> Vec<u8> {
        let mut state = 5_u32;
        (0..width * height * 3)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (state >> 24) as u8
            })
            .collect()
    }

    fn hooks() -> Hooks<'static> {
        Hooks {
            progress: &|_| {},
            cancelled: &|| false,
        }
    }

    #[test]
    fn a_tile_that_does_not_fit_lowers_the_limit_for_the_rest() {
        use super::testing::engine_on;
        // On the processor, so that this needs no card: only the sizes count.
        let Some((_turn, mut up)) = engine_on(Scale::Two, false) else {
            return;
        };
        up.limit_tile(100, 80);
        let (width, height) = (100, 80);
        let samples = noise(width, height);
        let frame = Frame {
            samples: &samples,
            width,
            height,
            step: 3,
            channels: 3,
        };
        let whole = Rect::whole(width, height);
        let expected = up.upscale_rect(&frame, whole, hooks()).unwrap();
        // Runs of more input pixels than the edge frame has fail: the whole
        // tile (with its short edge borders 112 x 92) does not fit, its quarters do.
        up.fail_above.store(80 * 70, Ordering::SeqCst);
        up.failed_runs.store(0, Ordering::SeqCst);
        let result = up.upscale_rect(&frame, whole, hooks()).unwrap();
        assert_eq!(result.len(), expected.len());
        assert_eq!(up.failed_runs.load(Ordering::SeqCst), 2);
        // The limit is what worked, with the same shape.
        assert_eq!(up.tile_limit(), (50, 40));
        // The next frame goes by quarters at once.
        up.failed_runs.store(0, Ordering::SeqCst);
        up.upscale_rect(&frame, whole, hooks()).unwrap();
        assert_eq!(up.failed_runs.load(Ordering::SeqCst), 0);
        // And the pixels are those of any other way of cutting.
        let again = up.upscale_rect(&frame, whole, hooks()).unwrap();
        let worst = again
            .iter()
            .zip(&expected)
            .map(|(a, b)| a.abs_diff(*b))
            .max();
        assert!(worst.unwrap() <= 6, "{worst:?}");
    }

    #[test]
    fn a_tile_larger_than_the_limit_is_cut_before_it_is_tried() {
        use super::testing::engine_on;
        let Some((_turn, up)) = engine_on(Scale::Two, false) else {
            return;
        };
        let (width, height) = (200, 150);
        let samples = noise(width, height);
        let frame = Frame {
            samples: &samples,
            width,
            height,
            step: 3,
            channels: 3,
        };
        let sink = Sink {
            rect: Rect::whole(width, height),
            scale: 2,
            channels: 3,
            buffer: Mutex::new(vec![0_u8; width * height * 4 * 3]),
        };
        // The processor takes as much as a card; this one is smaller still.
        up.lower_tile((100, 75));
        up.made_runs.store(0, Ordering::SeqCst);
        let stop = AtomicBool::new(false);
        // The quarters do not report their progress one by one.
        let heard = AtomicUsize::new(0);
        let counting = Hooks {
            progress: &|_| {
                heard.fetch_add(1, Ordering::SeqCst);
            },
            cancelled: &|| false,
        };
        up.tile(&frame, Rect::whole(width, height), &sink, counting, &stop)
            .unwrap();
        assert_eq!(up.made_runs.load(Ordering::SeqCst), 4);
        assert_eq!(heard.load(Ordering::SeqCst), 0);
        assert!(sink.buffer.lock().unwrap().iter().any(|value| *value != 0));
    }

    /// A picture that the kernel cuts into two rectangles, which one thread does
    /// one after the other.
    fn wide_frame(samples: &[u8]) -> Frame<'_, u8> {
        Frame {
            samples,
            width: 200,
            height: 3,
            step: 3,
            channels: 3,
        }
    }

    fn one_thread() -> rayon::ThreadPool {
        rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap()
    }

    #[test]
    fn the_processor_needs_no_graphics_driver_and_reports_its_progress() {
        use super::testing::engine_on;
        // Not even the library: this runs where there is none.
        let Some((_turn, up)) = engine_on(Scale::Two, false) else {
            return;
        };
        assert!(!up.on_gpu());
        assert_eq!(crate::ncnn::instance_users(), 0);
        let samples = noise(200, 3);
        let heard = Mutex::new(Vec::new());
        let hooks = Hooks {
            progress: &|share| heard.lock().unwrap().push(share),
            cancelled: &|| false,
        };
        let rect = Rect::whole(200, 3);
        let pixels = one_thread()
            .install(|| up.upscale_rect(&wide_frame(&samples), rect, hooks))
            .unwrap();
        assert_eq!(pixels.len(), 400 * 6 * 3);
        assert_eq!(crate::ncnn::instance_users(), 0);
        // One tile of two rectangles: half, all (the kernel), and all again.
        let heard = heard.into_inner().unwrap();
        assert!(heard.len() >= 3, "{heard:?}");
        assert!(heard.windows(2).all(|pair| pair[0] <= pair[1]), "{heard:?}");
        assert!(heard[0] > 0.0 && heard[0] < 1.0, "{heard:?}");
        assert_eq!(heard.last(), Some(&1.0));
    }

    #[test]
    fn a_cancel_stops_the_processor_inside_a_tile() {
        use super::testing::engine_on;
        let Some((_turn, up)) = engine_on(Scale::Two, false) else {
            return;
        };
        let samples = noise(200, 3);
        let stop = AtomicBool::new(false);
        let heard = AtomicUsize::new(0);
        // The user cancels while the first rectangle is done.
        let hooks = Hooks {
            progress: &|_| {
                heard.fetch_add(1, Ordering::SeqCst);
                stop.store(true, Ordering::SeqCst);
            },
            cancelled: &|| stop.load(Ordering::SeqCst),
        };
        let result = one_thread()
            .install(|| up.upscale_rect(&wide_frame(&samples), Rect::whole(200, 3), hooks));
        assert_eq!(result.unwrap_err().to_string(), "Cancelled");
        // The second rectangle was skipped: only the first one reported.
        assert_eq!(heard.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn the_user_is_told_that_it_will_be_slow_and_why() {
        let note = |used, failed: Option<&str>, hint: Option<&str>, has_card| {
            start_note(
                used,
                failed.map(String::from),
                hint.map(String::from),
                has_card,
            )
        };
        let discrete = Some((GpuKind::Discrete, 900.0));
        let (weak, strong) = (
            Some((GpuKind::Integrated, 800.0)),
            Some((GpuKind::Integrated, 120.0)),
        );
        // A dedicated card needs no words.
        assert_eq!(note(discrete, None, None, true), None);
        // On the processor: no card, no driver, or a card that does not work.
        assert_eq!(
            note(None, None, None, false).unwrap(),
            "This will be slow: no graphics card found"
        );
        assert_eq!(
            note(None, None, Some("Install x"), false).unwrap(),
            "This will be slow: no working GPU driver\nInstall x"
        );
        assert_eq!(
            note(None, None, Some("AMD driver failed"), true).unwrap(),
            "This will be slow: using the processor\nAMD driver failed"
        );
        // On an integrated card, unless it is a fast one.
        assert_eq!(
            note(weak, None, None, true).unwrap(),
            "This will be slow: no dedicated graphics card"
        );
        assert_eq!(
            note(weak, None, Some("Install x"), true).unwrap(),
            "This will be slow: no working GPU driver\nInstall x"
        );
        assert_eq!(note(strong, None, None, true), None);
        assert_eq!(
            note(strong, None, Some("Install x"), true).unwrap(),
            "Install x"
        );
    }

    #[test]
    fn borders_are_short_only_at_the_edge_of_the_frame() {
        let frame = (100, 80);
        let tile = |x, y, width, height| Rect {
            x,
            y,
            width,
            height,
        };
        let whole = Borders::of(tile(0, 0, 100, 80), frame);
        assert_eq!(
            (whole.left, whole.right, whole.top, whole.bottom),
            (EDGE, EDGE, EDGE, EDGE)
        );
        let middle = Borders::of(tile(30, 20, 40, 40), frame);
        assert_eq!(
            middle.grow(tile(30, 20, 40, 40)),
            (40 + 2 * PAD, 40 + 2 * PAD)
        );
        let corner = Borders::of(tile(60, 40, 40, 40), frame);
        assert_eq!(
            (corner.left, corner.right, corner.top, corner.bottom),
            (PAD, EDGE, PAD, EDGE)
        );
    }

    #[test]
    fn changed_areas_are_grown_and_aligned() {
        let (width, height) = (200, 100);
        let before = vec![0_u8; width * height * 3];
        assert_eq!(changed_rect(&before, &before, (width, height), 3), None);
        let mut after = before.clone();
        after[(50 * width + 90) * 3 + 1] = 9;
        let rect = changed_rect(&before, &after, (width, height), 3).unwrap();
        // 90 - 14 = 76 down to 64, 91 + 14 = 105 up to 128, and so on.
        assert_eq!(
            rect,
            Rect {
                x: 64,
                y: 32,
                width: 64,
                height: 64
            }
        );
        // Two corners: the rectangle around both is most of the frame.
        after[1] = 9;
        after[((height - 1) * width + width - 1) * 3] = 9;
        assert_eq!(
            changed_rect(&before, &after, (width, height), 3),
            Some(Rect::whole(width, height))
        );
        // The edges are not passed.
        let mut edge = before.clone();
        edge[(width - 1) * 3] = 1;
        let rect = changed_rect(&before, &edge, (width, height), 3).unwrap();
        assert_eq!((rect.x + rect.width, rect.y), (width, 0));
    }

    #[test]
    fn a_changed_area_alone_equals_the_whole_frame_made_again() {
        use super::testing::engine;
        let Some((_turn, up)) = engine(Scale::Two) else {
            return;
        };
        let hooks = Hooks {
            progress: &|_| {},
            cancelled: &|| false,
        };
        // A still noisy background with a box that moves.
        let (width, height) = (200, 150);
        let mut state = 3_u32;
        let background: Vec<u8> = (0..width * height * 3)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                80 + (state >> 27) as u8
            })
            .collect();
        let with_box = |x: usize| {
            let mut frame = background.clone();
            for y in 60..90 {
                for column in x..x + 30 {
                    frame[(y * width + column) * 3..][..3].copy_from_slice(&[250, 40, 40]);
                }
            }
            frame
        };
        let size = (width, height);
        let make = |frame: &[u8], rect| {
            let frame = Frame {
                samples: frame,
                width,
                height,
                step: 3,
                channels: 3,
            };
            up.upscale_rect(&frame, rect, hooks).unwrap()
        };
        let (first, second) = (with_box(40), with_box(52));
        let mut canvas = make(&first, Rect::whole(width, height));
        let rect = changed_rect(&first, &second, size, 3).unwrap();
        assert_ne!(rect, Rect::whole(width, height));
        let part = make(&second, rect);
        let scaled = Rect {
            x: rect.x * 2,
            y: rect.y * 2,
            width: rect.width * 2,
            height: rect.height * 2,
        };
        paste(&mut canvas, width * 2, 3, scaled, &part);
        let whole = make(&second, Rect::whole(width, height));
        let worst = canvas.iter().zip(&whole).map(|(a, b)| a.abs_diff(*b)).max();
        assert!(worst.unwrap() <= 2, "{worst:?}");
    }

    #[test]
    fn the_layers_after_the_last_convolution_do_not_use_16_bits() {
        for text in [
            include_str!("../assets/models/upscale-2x.param"),
            include_str!("../assets/models/upscale-4x.param"),
        ] {
            let layers: Vec<&str> = text.lines().filter(|l| l.contains(' ')).collect();
            let last = layers
                .iter()
                .rposition(|l| l.starts_with("Convolution "))
                .unwrap();
            let after = &layers[last + 1..];
            assert_eq!(after.len(), 9);
            for line in after {
                let masked = line.split(' ').any(|word| word == "31=1");
                assert_eq!(masked, !line.starts_with("Split "), "{line}");
            }
        }
    }

    /// Far from the top left the card must agree with the processor, with each
    /// of the ways that it supports. Stripes appeared there when the last layers
    /// calculated coordinates in 16 bits.
    #[test]
    fn every_way_of_the_card_agrees_with_the_processor_far_from_the_origin() {
        let Some(_turn) = super::testing::take_turn() else {
            return;
        };
        let Some(gpu) = Vulkan::start()
            .ok()
            .and_then(|vulkan| vulkan.usable().into_iter().next())
        else {
            return;
        };
        let mut supported = vec![Way::Ncnn(Settings::SAFE)];
        supported.extend(gpu.half.then_some(Way::Ncnn(Settings::HALF)));
        supported.extend(gpu.matrix.then_some(Way::Ncnn(Settings::MATRIX)));
        supported.extend(gpu.engine.then_some(Way::Engine));
        supported.retain(|way| *way == Way::Engine || ncnn::missing().is_none());
        for way in supported {
            far_from_the_origin(way);
        }
    }

    fn far_from_the_origin(way: Way) {
        let (width, height) = (1920, 1080);
        let mut state = 7_u32;
        let mut samples = Vec::with_capacity(width * height * 3);
        for y in 0..height {
            for x in 0..width {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let noise = i32::from((state >> 28) as u8);
                // Smooth gradients, with hard edges every 97 pixels.
                let edge = if (x / 97 + y / 97) % 2 == 0 { 0 } else { 60 };
                for (channel, span) in [(0, width), (1, height), (2, width + height)] {
                    let position = [x, y, x + y][channel];
                    let value = (position * 150 / span) as i32 + edge + noise + 20;
                    samples.push(value.clamp(0, 255) as u8);
                }
            }
        }
        let frame = Frame {
            samples: &samples,
            width,
            height,
            step: 3,
            channels: 3,
        };
        let hooks = Hooks {
            progress: &|_| {},
            cancelled: &|| false,
        };
        // The engine sees a few more repeated pixels than the processor beyond the
        // right and bottom edge (the blocks of its shaders), which shows within 18
        // pixels of it on this noise: 1.4 in 255 on average at 4x (measured). So
        // for it the region is a little way from the edge, still far from the origin.
        let inset = if way == Way::Engine { 40 } else { 0 };
        let region = Rect {
            x: width - 64 - inset,
            y: height - 64 - inset,
            width: 64,
            height: 64,
        };
        for scale in [Scale::Four, Scale::Two] {
            let factor = scale.factor();
            let card = Upscaler::with_way(scale, way).unwrap();
            assert!(card.on_gpu());
            assert_eq!(card.way(), Some(way));
            let whole = card
                .upscale_rect(&frame, Rect::whole(width, height), hooks)
                .unwrap();
            drop(card);
            let cpu = Upscaler::on_cpu(scale).unwrap();
            let expected = cpu.upscale_rect(&frame, region, hooks).unwrap();
            let (mut sum, mut worst) = (0_u64, 0_u8);
            for y in 0..region.height * factor {
                let start = ((region.y * factor + y) * width * factor + region.x * factor) * 3;
                let row = &whole[start..start + region.width * factor * 3];
                let other = &expected[y * region.width * factor * 3..][..row.len()];
                for (a, b) in row.iter().zip(other) {
                    let diff = a.abs_diff(*b);
                    sum += u64::from(diff);
                    worst = worst.max(diff);
                }
            }
            let count = (region.width * region.height * factor * factor * 3) as f64;
            let mean = sum as f64 / count;
            eprintln!("{way:?} {scale:?}: mean {mean:.3}, max {worst}");
            assert!(
                mean < 0.5 && worst < 6,
                "{way:?} {scale:?}: mean {mean}, max {worst}"
            );
        }
    }

    /// Writes the pictures of `PICTURES` (a list of files) at both scales with
    /// every way of the card, into the folder `OUTPUT`, for `compare.py`.
    #[test]
    #[ignore = "writes pictures"]
    fn write_pictures_with_every_way() {
        use std::path::PathBuf;
        let (Some(list), Some(output)) = (
            std::env::var_os("PICTURES"),
            std::env::var_os("OUTPUT").map(PathBuf::from),
        ) else {
            return;
        };
        let Some(_turn) = super::testing::take_turn() else {
            return;
        };
        let gpu = Vulkan::start().unwrap().usable().remove(0);
        let mut ways = vec![Way::Ncnn(Settings::SAFE), Way::Ncnn(Settings::MATRIX)];
        ways.extend(gpu.engine.then_some(Way::Engine));
        for path in std::env::split_paths(&list) {
            let picture = image::open(&path).unwrap().to_rgb8();
            let (width, height) = picture.dimensions();
            let frame = Frame {
                samples: picture.as_raw(),
                width: width as usize,
                height: height as usize,
                step: 3,
                channels: 3,
            };
            for scale in [Scale::Two, Scale::Four] {
                for way in &ways {
                    let up = Upscaler::with_way(scale, *way).unwrap();
                    let rect = Rect::whole(frame.width, frame.height);
                    let pixels = up.upscale_rect(&frame, rect, hooks()).unwrap();
                    let name = format!(
                        "{}_{}x_{}.png",
                        path.file_stem().unwrap().to_string_lossy(),
                        scale.factor(),
                        way.name()
                    );
                    image::RgbImage::from_raw(
                        width * scale.factor() as u32,
                        height * scale.factor() as u32,
                        pixels,
                    )
                    .unwrap()
                    .save(output.join(name))
                    .unwrap();
                }
            }
        }
    }
}
