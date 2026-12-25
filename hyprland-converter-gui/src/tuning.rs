//! How the network should run on this card (our own engine, or ncnn with some
//! settings), found by trying the ways on it.
//!
//! Cards and drivers differ: matrix cores, 16-bit arithmetic and Winograd are
//! fast on some and slow or wrong on others. So each way that the card claims to
//! support is tried on a detailed test picture, its pixels are compared with
//! those of our own kernel on the processor (`upscale_cpu`), and the fastest
//! correct one is kept, in memory and in a file, until the driver or the program
//! changes.

use crate::gpu::{Driver, Gpu};
use crate::ncnn::{self, Net, Settings};
use crate::upscale::{Frame, Rect, Sample, Scale};
use crate::upscale_cpu;
use crate::vulkan::{self, Vulkan};
use anyhow::{Result, bail};
use nix::errno::Errno;
use nix::fcntl::{Flock, FlockArg};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Changes when the test or the file changes, so that old results are not used.
/// 4: our own engine is one of the ways, and the key has its version.
const TEST: u32 = 4;
/// A way that gave an error in the test this many times in a row is no longer
/// given another chance: its error counts as an answer.
const ERRORS_ALLOWED: u32 = 2;
/// The test of the engine runs at least this many times and this long.
const ENGINE_RUNS: usize = 3;
const ENGINE_TIME: Duration = Duration::from_millis(150);
/// Ways that were being tried when the process died this many times (the
/// driver crashed) are not tried again.
const CRASHES_ALLOWED: u32 = 2;
/// A less safe setting has to be this much faster than the best so far.
const FASTER: f64 = 0.95;
/// A first run that takes longer than this is not repeated.
const WARM_UP_LIMIT: Duration = Duration::from_millis(400);
const PICTURE_HEIGHT: usize = 256;
/// One run of the test may take this long at most, as for real work.
const TEST_RUN_LIMIT: f64 = 0.4;
/// The probe that comes first: it warms the card up and tells how fast it is.
const PROBE: (usize, usize) = (256, 96);
/// The widest the test picture is made smaller for a slow card.
const NARROWEST: usize = 512;
/// A card slower than this (nanoseconds per pixel) is compared with the
/// processor, and the processor is taken when it is this many times faster. The
/// processor needs about 600 to 1300 for a pixel, and timing it takes 0.1 s.
const SLOW_CARD: f64 = 400.0;
const PROCESSOR_FASTER: f64 = 1.3;
/// The processor enlarges only this much of the picture's bottom right corner.
const CROP: usize = 96;
/// Result pixels (times the scale) at the left and top of the crop that are not
/// compared, because the processor saw less of the surroundings there.
const SKIP: usize = 20;
const MEAN_LIMIT: f64 = 1.0 / 255.0;
const MAX_LIMIT: f64 = 24.0 / 255.0;

/// Why the processor was chosen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// Nothing that the card does is right.
    Wrong,
    /// The card is slower than the processor.
    Slow,
}

/// A way to run the network on a card. Which one is right and fastest is found
/// by trying.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Way {
    /// Our own engine (`vulkan`).
    Engine,
    /// ncnn with these settings.
    Ncnn(Settings),
}

impl Way {
    /// How it is written in the file and in the worker's lines.
    pub fn name(self) -> &'static str {
        match self {
            Way::Engine => "engine",
            Way::Ncnn(settings) => settings.name(),
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "engine" => Some(Way::Engine),
            _ => Settings::from_name(name).map(Way::Ncnn),
        }
    }
}

/// The ways that a card may be tried with, in the order of the test. With
/// NVIDIA's own driver the engine is the first: nothing of ncnn comes near it
/// there (3 to 4 times as fast). With any other driver it is the last, as the
/// least known, and has to be faster than the others (`pick`).
fn ways(gpu: &Gpu) -> Vec<Way> {
    let mut ways = vec![Way::Ncnn(Settings::SAFE)];
    ways.extend(gpu.half.then_some(Way::Ncnn(Settings::HALF)));
    ways.extend(gpu.matrix.then_some(Way::Ncnn(Settings::MATRIX)));
    if gpu.engine {
        if gpu.driver == Driver::Nvidia {
            ways.insert(0, Way::Engine);
        } else {
            ways.push(Way::Engine);
        }
    }
    ways
}

/// What to use on the card, and how fast it is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Choice {
    /// `None` when the processor is better, or the only one that is right.
    pub way: Option<Way>,
    /// Per input pixel, 0 if unknown.
    pub nanoseconds: f64,
    /// For the processor: the reason.
    pub why: Why,
}

impl Choice {
    const PROCESSOR: Self = Self {
        way: None,
        nanoseconds: 0.0,
        why: Why::Wrong,
    };

    pub fn on_card(way: Way, nanoseconds: f64) -> Self {
        Self {
            way: Some(way),
            nanoseconds,
            why: Why::Wrong,
        }
    }

    /// The card would be right but the processor is faster.
    pub fn slow(&self) -> bool {
        self.way.is_none() && self.why == Why::Slow
    }
}

/// What one try of one way came to.
#[derive(Clone, Copy, Debug)]
pub struct Measured {
    pub nanoseconds: f64,
    pub correct: bool,
}

/// The way for `gpu` at this `scale`. `tile` is the size of what the program
/// gives the card at once; the test picture is as wide. `testing` is called
/// once, when a test that takes a while really starts.
pub fn choose(
    scale: Scale,
    vulkan: &Arc<Vulkan>,
    gpu: &Gpu,
    tile: (usize, usize),
    cancelled: &(dyn Fn() -> bool + Sync),
    testing: &dyn Fn(),
) -> Result<Choice> {
    static MEMO: Mutex<Option<HashMap<String, Choice>>> = Mutex::new(None);
    let key = key(scale, gpu);
    let remembered = |memo: &Mutex<Option<HashMap<String, Choice>>>| {
        let memo = memo.lock().unwrap_or_else(|err| err.into_inner());
        memo.as_ref().and_then(|memo| memo.get(&key).copied())
    };
    if let Some(choice) = remembered(&MEMO) {
        return Ok(choice);
    }
    // Without the library of ncnn only the engine can be tried.
    let mut ways = ways(gpu);
    if ncnn::missing().is_some() {
        ways.retain(|way| *way == Way::Engine);
    }
    let mut tester = Tester::new(scale, tile, vulkan.clone(), gpu.clone());
    let _scope = crate::worker::tuning_scope();
    let (choice, certain) = resolve(
        &Store::standard(),
        &key,
        &ways,
        cancelled,
        testing,
        &mut |way| {
            // The parent learns which way a crash happened in.
            crate::worker::testing(way.name(), &key);
            crate::worker::break_at(&format!("test-{}", way.name()));
            let measured = tester.measure(way, cancelled);
            crate::worker::tested();
            measured
        },
        &mut || tester_processor(scale),
    )?;
    if certain {
        MEMO.lock()
            .unwrap_or_else(|err| err.into_inner())
            .get_or_insert_with(HashMap::new)
            .insert(key, choice);
    }
    Ok(choice)
}

/// The nanoseconds per pixel of the processor on a small picture, best of two.
fn tester_processor(scale: Scale) -> Result<f64> {
    let net = upscale_cpu::load(scale)?;
    let (width, height) = (PICTURE_HEIGHT, PICTURE_HEIGHT);
    let input = picture(width, height).concat();
    let mut best = Duration::MAX;
    for _ in 0..2 {
        let start = Instant::now();
        if net.run(&input, (width, height), &|_| true).is_none() {
            bail!("The processor stopped.");
        }
        best = best.min(start.elapsed());
    }
    Ok(best.as_secs_f64() * 1e9 / (width * height) as f64)
}

/// Everything that makes an earlier result invalid when it differs. Also how
/// the parent of a worker names the card that crashed.
pub fn key(scale: Scale, gpu: &Gpu) -> String {
    format!(
        "{:04x}:{:04x}|{}|{}|{}|ncnn {}|engine {}|{}x|test {TEST}",
        gpu.vendor,
        gpu.device,
        gpu.name,
        gpu.driver,
        gpu.version_text(),
        ncnn::version(),
        vulkan::version(),
        scale.factor(),
    )
}

/// The fastest way that was right, as `choose` wants it. The second value is
/// false when the result is not certain and must not be remembered.
fn resolve(
    store: &Store,
    key: &str,
    ways: &[Way],
    cancelled: &(dyn Fn() -> bool + Sync),
    testing: &dyn Fn(),
    run: &mut dyn FnMut(Way) -> Result<Measured>,
    processor: &mut dyn FnMut() -> Result<f64>,
) -> Result<(Choice, bool)> {
    if let Some(choice) = store.entry(key).choice {
        return Ok((choice, true));
    }
    // Another wheel may be testing the same card: wait, and look again.
    let _lock = store.lock(cancelled)?;
    let mut entry = store.entry(key);
    if let Some(choice) = entry.choice {
        return Ok((choice, true));
    }
    // A leftover mark means the process died while trying: a driver crash.
    if let Some(name) = entry.trying.take() {
        *entry.crashes.entry(name).or_default() += 1;
        store.save(key, &entry);
    }

    let (mut results, mut failed, mut announced) = (Vec::new(), Vec::new(), false);
    for &way in ways {
        if cancelled() {
            bail!("Cancelled");
        }
        let name = way.name().to_string();
        if entry
            .crashes
            .get(&name)
            .is_some_and(|n| *n >= CRASHES_ALLOWED)
        {
            continue;
        }
        entry.trying = Some(name.clone());
        store.save(key, &entry);
        if !std::mem::replace(&mut announced, true) {
            testing();
        }
        let outcome = run(way);
        entry.trying = None;
        store.save(key, &entry);
        // Nothing is kept of a test that was cancelled.
        if cancelled() {
            bail!("Cancelled");
        }
        match outcome {
            Ok(measured) => {
                entry.errors.remove(&name);
                let right = measured.correct;
                results.push((way, measured));
                // Nothing of ncnn is as fast as the engine, so what it is first
                // for (NVIDIA) is no use to try when it is right.
                if way == Way::Engine && right {
                    break;
                }
            }
            Err(_) => {
                *entry.errors.entry(name.clone()).or_default() += 1;
                failed.push(name);
            }
        }
    }
    // An error (no memory because a game runs, a card that is lost) must not
    // decide for good: the engine is 3 to 4 times as fast. A choice is only
    // remembered when every way that failed now has failed twice in a row.
    let steady = failed
        .iter()
        .all(|name| entry.errors.get(name).is_some_and(|n| *n >= ERRORS_ALLOWED));

    let (choice, certain) = match pick(&results) {
        Some((way, nanoseconds)) => {
            let choice = Choice::on_card(way, nanoseconds);
            if nanoseconds > SLOW_CARD
                && !cancelled()
                && faster_on_processor(nanoseconds, processor)
            {
                (
                    Choice {
                        way: None,
                        nanoseconds: 0.0,
                        why: Why::Slow,
                    },
                    steady,
                )
            } else {
                (choice, steady)
            }
        }
        // Errors say nothing about the pixels: try again another time.
        None => (Choice::PROCESSOR, failed.is_empty()),
    };
    if certain {
        entry.choice = Some(choice);
    }
    store.save(key, &entry);
    Ok((choice, certain))
}

/// Whether the processor is clearly faster than a card that needs
/// `nanoseconds` a pixel. A processor that cannot be timed changes nothing.
fn faster_on_processor(nanoseconds: f64, processor: &mut dyn FnMut() -> Result<f64>) -> bool {
    processor().is_ok_and(|cpu| cpu > 0.0 && cpu * PROCESSOR_FASTER <= nanoseconds)
}

/// The fastest of the correct ones. Later ones are less safe, and must be at
/// least 5% faster than the best before them.
fn pick(results: &[(Way, Measured)]) -> Option<(Way, f64)> {
    let mut best: Option<(Way, f64)> = None;
    for (way, measured) in results.iter().filter(|(_, measured)| measured.correct) {
        let better = best.is_none_or(|(_, so_far)| measured.nanoseconds <= so_far * FASTER);
        if better {
            best = Some((*way, measured.nanoseconds));
        }
    }
    best
}

// ---------------------------------------------------------------------------
// The file
// ---------------------------------------------------------------------------

/// Records that the program died while `name` was in use on the card `key`
/// (a driver crash). When it is `certain` that this way did it (it was
/// being tested), it is skipped at once; else it takes two. A choice that has
/// crashed too often is dropped, so that the next start tests again without it.
/// Says whether the way is given up on this card from now on. Where the file
/// cannot be read or written it never is, or a job would never reach the
/// processor.
pub fn crashed(key: &str, name: &str, certain: bool) -> bool {
    crashed_in(&Store::standard(), key, name, certain)
}

/// Whether the file has a choice of our own engine, for any card and scale, made
/// with this version of it.
pub fn engine_in_use() -> bool {
    engine_in_use_in(&Store::standard(), &vulkan::version())
}

fn engine_in_use_in(store: &Store, version: &str) -> bool {
    let marked = format!("|engine {version}|");
    store
        .read()
        .iter()
        .any(|(key, value)| key.contains(&marked) && value["choice"] == "engine")
}

pub(crate) fn crashed_in(store: &Store, key: &str, name: &str, certain: bool) -> bool {
    // The same lock as for testing, so that two wheels do not overwrite each other.
    let _lock = store.lock(&|| false);
    let mut entry = store.entry(key);
    let count = entry.crashes.entry(name.to_string()).or_default();
    *count += if certain { CRASHES_ALLOWED } else { 1 };
    let count = *count;
    // The test is over, so the leftover mark must not count again.
    entry.trying = None;
    let chosen = entry.choice.and_then(|choice| choice.way).map(Way::name);
    if count >= CRASHES_ALLOWED && chosen == Some(name) {
        entry.choice = None;
    }
    store.save(key, &entry);
    // What was written is what counts: with no file nothing is given up.
    store
        .entry(key)
        .crashes
        .get(name)
        .is_some_and(|written| *written >= CRASHES_ALLOWED)
}

/// Takes back the mark of a test that was ended on purpose.
pub fn cancelled(key: &str) {
    cancelled_in(&Store::standard(), key);
}

fn cancelled_in(store: &Store, key: &str) {
    // One try: whoever holds the lock now has seen the mark already, and may
    // be testing for long.
    let asked = std::sync::atomic::AtomicBool::new(false);
    let Ok(_lock) = store.lock(&|| asked.swap(true, std::sync::atomic::Ordering::SeqCst)) else {
        return;
    };
    let mut entry = store.entry(key);
    if entry.trying.take().is_some() {
        store.save(key, &entry);
    }
}

/// The names of the ways that crashed the driver of `key` so often that
/// they are skipped.
pub fn skipped(key: &str) -> Vec<String> {
    Store::standard()
        .entry(key)
        .crashes
        .into_iter()
        .filter(|(_, count)| *count >= CRASHES_ALLOWED)
        .map(|(name, _)| name)
        .collect()
}

/// What is known of one card, in the file.
#[derive(Clone, Debug, Default, PartialEq)]
struct Entry {
    choice: Option<Choice>,
    /// Set while a way is being tried.
    trying: Option<String>,
    crashes: BTreeMap<String, u32>,
    /// How often in a row a way failed in the test.
    errors: BTreeMap<String, u32>,
}

impl Entry {
    fn from_value(value: &Value) -> Self {
        let nanoseconds = value["nanoseconds"]
            .as_f64()
            .filter(|ns| ns.is_finite() && *ns >= 0.0)
            .unwrap_or(0.0);
        let choice = match value["choice"].as_str() {
            Some("processor") => Some(Choice {
                why: match value["why"].as_str() {
                    Some("slow") => Why::Slow,
                    _ => Why::Wrong,
                },
                ..Choice::PROCESSOR
            }),
            Some(name) => Way::from_name(name).map(|way| Choice::on_card(way, nanoseconds)),
            None => None,
        };
        let counts = |field: &str| -> BTreeMap<String, u32> {
            value[field].as_object().map_or_else(BTreeMap::new, |map| {
                map.iter()
                    .filter_map(|(name, count)| {
                        Some((name.clone(), u32::try_from(count.as_u64()?).ok()?))
                    })
                    .collect()
            })
        };
        Self {
            choice,
            trying: value["trying"].as_str().map(str::to_string),
            crashes: counts("crashes"),
            errors: counts("errors"),
        }
    }

    fn to_value(&self) -> Value {
        let mut map = Map::new();
        if let Some(choice) = self.choice {
            let name = choice.way.map_or("processor", Way::name);
            map.insert("choice".into(), json!(name));
            if choice.way.is_none() {
                let why = if choice.why == Why::Slow {
                    "slow"
                } else {
                    "wrong"
                };
                map.insert("why".into(), json!(why));
            }
            let rounded = (choice.nanoseconds * 10.0).round() / 10.0;
            map.insert("nanoseconds".into(), json!(rounded));
        }
        if let Some(name) = &self.trying {
            map.insert("trying".into(), json!(name));
        }
        if !self.crashes.is_empty() {
            map.insert("crashes".into(), json!(self.crashes));
        }
        if !self.errors.is_empty() {
            map.insert("errors".into(), json!(self.errors));
        }
        Value::Object(map)
    }
}

/// `graphics.json` in the cache folder, which holds an entry for every card
/// and scale. Everything that goes wrong with it means that there is no cache.
pub(crate) struct Store {
    /// `None`: nothing is read or written.
    path: Option<PathBuf>,
}

impl Store {
    /// A file of its own, for the tests of the worker.
    #[cfg(test)]
    pub(crate) fn at(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    /// Nothing is read or written.
    #[cfg(test)]
    pub(crate) fn none() -> Self {
        Self { path: None }
    }

    /// How often `name` crashed on `key`, as the file says.
    #[cfg(test)]
    pub(crate) fn crash_count(&self, key: &str, name: &str) -> u32 {
        self.entry(key).crashes.get(name).copied().unwrap_or(0)
    }

    fn standard() -> Self {
        // The tests must not touch the user's folders.
        let path = if cfg!(test) {
            None
        } else {
            cache_file(std::env::var_os("XDG_CACHE_HOME"), std::env::var_os("HOME"))
        };
        Self { path }
    }

    fn read(&self) -> Map<String, Value> {
        let Some(path) = &self.path else {
            return Map::new();
        };
        let text = fs::read_to_string(path).unwrap_or_default();
        match serde_json::from_str(&text) {
            Ok(Value::Object(map)) => map,
            _ => Map::new(),
        }
    }

    fn entry(&self, key: &str) -> Entry {
        self.read()
            .get(key)
            .map_or_else(Entry::default, Entry::from_value)
    }

    /// Replaces the entry and keeps the others. Written to a file of its own
    /// first, so that a reader never sees half of it.
    fn save(&self, key: &str, entry: &Entry) {
        let Some(path) = &self.path else {
            return;
        };
        let mut all = self.read();
        all.insert(key.to_string(), entry.to_value());
        let text = serde_json::to_string_pretty(&Value::Object(all)).unwrap_or_default();
        let write = || -> std::io::Result<()> {
            fs::create_dir_all(path.parent().unwrap_or(Path::new(".")))?;
            let temporary = path.with_extension(format!("json.{}.tmp", std::process::id()));
            let result = fs::write(&temporary, text).and_then(|()| fs::rename(&temporary, path));
            if result.is_err() {
                let _ = fs::remove_file(&temporary);
            }
            result
        };
        let _ = write();
    }

    /// Only one wheel at a time tests the card. Polls, so that a cancel is
    /// noticed. Without a lock file the test goes on without one.
    fn lock(&self, cancelled: &(dyn Fn() -> bool + Sync)) -> Result<Option<Flock<File>>> {
        let Some(path) = &self.path else {
            return Ok(None);
        };
        let opened = fs::create_dir_all(path.parent().unwrap_or(Path::new(".")))
            .and_then(|()| {
                OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(false)
                    .open(path.with_file_name("graphics.lock"))
            })
            .ok();
        let Some(mut file) = opened else {
            return Ok(None);
        };
        loop {
            if cancelled() {
                bail!("Cancelled");
            }
            match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
                Ok(lock) => return Ok(Some(lock)),
                Err((back, Errno::EWOULDBLOCK)) => {
                    file = back;
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(_) => return Ok(None),
            }
        }
    }
}

/// Where the file is: in `$XDG_CACHE_HOME` if that is set and absolute, else in
/// `~/.cache`.
fn cache_file(
    xdg: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    let base = xdg
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            home.map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map(|home| home.join(".cache"))
        })?;
    Some(base.join("hyprland-converter").join("graphics.json"))
}

// ---------------------------------------------------------------------------
// The test on the card
// ---------------------------------------------------------------------------

/// Runs the test picture on the card and compares it with the processor.
struct Tester {
    scale: Scale,
    vulkan: Arc<Vulkan>,
    gpu: Gpu,
    /// The most that the card is given at once, which the test picture follows.
    tile: (usize, usize),
    /// Chosen by the first probe, and the same for every way, so that the
    /// processor's result can be reused.
    size: Option<(usize, usize)>,
    picture: Option<[Vec<f32>; 3]>,
    /// What the processor made of the bottom right corner of the picture.
    reference: Option<[Vec<f32>; 3]>,
    /// What the processor made of the whole picture, as 8-bit samples, with the
    /// borders that the engine gives the tile.
    engine_reference: Option<Vec<u8>>,
}

/// The size of the test picture for a card that needs `nanoseconds` a pixel
/// (as the probe showed), for a `tile` that it is to work on. Normally as wide
/// as the tile and 256 high; where one run would take longer than the limit
/// first lower (not below the corner that is compared), then narrower (not
/// below 512, nor wider than the tile).
fn test_size(tile: (usize, usize), nanoseconds: f64) -> (usize, usize) {
    let width = tile.0.max(CROP);
    let height = tile.1.clamp(CROP, PICTURE_HEIGHT);
    if !nanoseconds.is_finite() || nanoseconds <= 0.0 {
        return (width, height);
    }
    let room = (TEST_RUN_LIMIT * 1e9 / nanoseconds) as usize;
    if width * height <= room {
        return (width, height);
    }
    let lower = (room / width).clamp(CROP, height);
    if width * lower <= room {
        return (width, lower);
    }
    let narrower = (room / lower).clamp(NARROWEST.min(width), width);
    (narrower, lower)
}

impl Tester {
    fn new(scale: Scale, tile: (usize, usize), vulkan: Arc<Vulkan>, gpu: Gpu) -> Self {
        Self {
            scale,
            vulkan,
            gpu,
            tile,
            size: None,
            picture: None,
            reference: None,
            engine_reference: None,
        }
    }

    fn measure(&mut self, way: Way, cancelled: &(dyn Fn() -> bool + Sync)) -> Result<Measured> {
        match way {
            Way::Engine => self.measure_engine(cancelled),
            Way::Ncnn(settings) => self.measure_ncnn(settings, cancelled),
        }
    }

    /// A run on a small picture, which warms the card up. Its time decides how
    /// large the test picture can be.
    fn probe(net: &Net, cancelled: &(dyn Fn() -> bool + Sync)) -> Result<f64> {
        let (width, height) = PROBE;
        let mut input = net.input(width, height)?;
        for (plane, data) in input.planes().into_iter().zip(picture(width, height)) {
            plane.copy_from_slice(&data);
        }
        if cancelled() {
            bail!("Cancelled");
        }
        let (_, time) = net.run_timed(&input)?;
        Ok(time.as_secs_f64() * 1e9 / (width * height) as f64)
    }

    fn measure_ncnn(
        &mut self,
        settings: Settings,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Measured> {
        let scale = self.scale;
        let net = Net::load(scale, self.gpu.clone(), settings)?;
        let probed = Self::probe(&net, cancelled)?;
        let size = *self
            .size
            .get_or_insert_with(|| test_size(self.tile, probed));
        let (width, height) = size;
        let picture = self.picture.get_or_insert_with(|| picture(width, height));
        let mut input = net.input(width, height)?;
        for (plane, data) in input.planes().into_iter().zip(picture.iter()) {
            plane.copy_from_slice(data);
        }
        let per_pixel = |time: Duration| time.as_secs_f64() * 1e9 / (width * height) as f64;
        let timed_run = || -> Result<(ncnn::Output, Duration)> {
            if cancelled() {
                bail!("Cancelled");
            }
            net.run_timed(&input)
        };

        let (output, warm_up) = timed_run()?;
        let planes = [output.plane(0), output.plane(1), output.plane(2)];
        let outcome = (output.width, output.height);
        let reference = match &self.reference {
            Some(reference) => reference,
            None => self
                .reference
                .insert(processor_result(scale, picture, size)?),
        };
        let correct = agrees(
            planes,
            outcome,
            [&reference[0], &reference[1], &reference[2]],
            scale.factor(),
        );
        drop(output);
        let mut best = warm_up;
        if correct && warm_up < WARM_UP_LIMIT {
            for _ in 0..2 {
                best = best.min(timed_run()?.1);
            }
        }
        Ok(Measured {
            nanoseconds: per_pixel(best),
            correct,
        })
    }

    /// The engine takes and gives packed samples. A small picture with 16 bits
    /// first: it warms the card up, tells the speed for `test_size`, and runs the
    /// shaders for 16 bits. Then the test picture with 8 bits, several times: it
    /// is right when the whole result is the processor's (with the borders that
    /// the engine gives it) and every run gave the same bytes. A driver that is
    /// right most of the time is as wrong as one that never is.
    fn measure_engine(&mut self, cancelled: &(dyn Fn() -> bool + Sync)) -> Result<Measured> {
        let scale = self.scale;
        let engine = vulkan::Engine::load(&self.vulkan, &self.gpu, scale)?;
        let (width, height) = PROBE;
        let small: Vec<u16> = samples(&picture(width, height));
        let frame = Frame {
            samples: &small,
            width,
            height,
            step: 3,
            channels: 3,
        };
        if cancelled() {
            bail!("Cancelled");
        }
        let (_, time) = engine.run_timed(&frame, Rect::whole(width, height))?;
        let probed = time.as_secs_f64() * 1e9 / (width * height) as f64;

        let size = *self
            .size
            .get_or_insert_with(|| test_size(self.tile, probed));
        let (width, height) = size;
        let picture = self.picture.get_or_insert_with(|| picture(width, height));
        let pixels: Vec<u8> = samples(picture);
        let frame = Frame {
            samples: &pixels,
            width,
            height,
            step: 3,
            channels: 3,
        };
        let tile = Rect::whole(width, height);
        let reference = match &self.engine_reference {
            Some(reference) => reference,
            None => {
                let net = upscale_cpu::load(scale)?;
                self.engine_reference
                    .insert(vulkan::judge(&net, &frame, tile, scale)?)
            }
        };
        let (mut best, mut first, mut correct) = (Duration::MAX, None::<Vec<u8>>, true);
        let (start, mut runs) = (Instant::now(), 0);
        while correct && (runs < ENGINE_RUNS || start.elapsed() < ENGINE_TIME) {
            if cancelled() {
                bail!("Cancelled");
            }
            let (result, time) = engine.run_timed(&frame, tile)?;
            runs += 1;
            best = best.min(time);
            correct = match &first {
                Some(first) => *first == result,
                None => agrees_bytes(&result, reference),
            };
            first.get_or_insert(result);
            // A first run that takes long is not repeated.
            if time > WARM_UP_LIMIT {
                break;
            }
        }
        Ok(Measured {
            nanoseconds: best.as_secs_f64() * 1e9 / (width * height) as f64,
            correct,
        })
    }
}

/// The test picture as interleaved samples of 8 or 16 bits.
fn samples<T: Sample>(planes: &[Vec<f32>; 3]) -> Vec<T> {
    (0..planes[0].len())
        .flat_map(|i| planes.each_ref().map(|plane| T::from_unit(plane[i])))
        .collect()
}

/// A detailed picture that is the same every time: gradients, hard edges and
/// noise, as three planes from 0 to 1.
fn picture(width: usize, height: usize) -> [Vec<f32>; 3] {
    let mut state = 7_u32;
    let mut planes = [(); 3].map(|()| Vec::with_capacity(width * height));
    for y in 0..height {
        for x in 0..width {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let noise = (state >> 28) as i32;
            let edge = if (x / 97 + y / 97) % 2 == 0 { 0 } else { 60 };
            for (channel, (position, span)) in [(x, width), (y, height), (x + y, width + height)]
                .into_iter()
                .enumerate()
            {
                let value = (position * 150 / span) as i32 + edge + noise + 20;
                planes[channel].push(value.clamp(0, 255) as f32 / 255.0);
            }
        }
    }
    planes
}

/// What the processor makes of the bottom right `CROP` square of the picture.
fn processor_result(
    scale: Scale,
    picture: &[Vec<f32>; 3],
    (width, height): (usize, usize),
) -> Result<[Vec<f32>; 3]> {
    let net = upscale_cpu::load(scale)?;
    let mut input = Vec::with_capacity(3 * CROP * CROP);
    for data in picture {
        for row in 0..CROP {
            let from = (height - CROP + row) * width + width - CROP;
            input.extend_from_slice(&data[from..from + CROP]);
        }
    }
    let Some(output) = net.run(&input, (CROP, CROP), &|_| true) else {
        bail!("The processor stopped.");
    };
    let side = output.len() / 3;
    Ok([0, 1, 2].map(|plane| output[plane * side..(plane + 1) * side].to_vec()))
}

/// Whether the card's result is the processor's, in the bottom right corner,
/// where errors of 16-bit coordinates show. `card` is the whole result of
/// `size`, `cpu` only the corner. The left and top of the corner are left out.
fn agrees(card: [&[f32]; 3], size: (usize, usize), cpu: [&[f32]; 3], scale: usize) -> bool {
    let side = CROP * scale;
    if size.0 < side || size.1 < side || cpu.iter().any(|plane| plane.len() < side * side) {
        return false;
    }
    let (mut sum, mut worst, mut count) = (0.0_f64, 0.0_f64, 0_u64);
    for (card, cpu) in card.into_iter().zip(cpu) {
        for y in SKIP * scale..side {
            for x in SKIP * scale..side {
                let ours = card[(size.1 - side + y) * size.0 + size.0 - side + x];
                let theirs = cpu[y * side + x];
                let diff = f64::from((ours - theirs).abs());
                if !ours.is_finite() || !theirs.is_finite() || diff.is_nan() {
                    return false;
                }
                sum += diff;
                worst = worst.max(diff);
                count += 1;
            }
        }
    }
    (sum / count as f64) < MEAN_LIMIT && worst < MAX_LIMIT
}

/// Whether the engine's whole result is the processor's: the same limits as for
/// ncnn, for samples of 8 bits.
fn agrees_bytes(got: &[u8], want: &[u8]) -> bool {
    if got.len() != want.len() || got.is_empty() {
        return false;
    }
    let (mut sum, mut worst) = (0.0_f64, 0.0_f64);
    for (a, b) in got.iter().zip(want) {
        let diff = f64::from(a.abs_diff(*b)) / 255.0;
        sum += diff;
        worst = worst.max(diff);
    }
    (sum / got.len() as f64) < MEAN_LIMIT && worst < MAX_LIMIT
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    fn temp_store(name: &str) -> (PathBuf, Store) {
        let dir = std::env::temp_dir().join(format!("tuning-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let store = Store {
            path: Some(dir.join("graphics.json")),
        };
        (dir, store)
    }

    fn right(nanoseconds: f64) -> Result<Measured> {
        Ok(Measured {
            nanoseconds,
            correct: true,
        })
    }

    fn wrong(nanoseconds: f64) -> Result<Measured> {
        Ok(Measured {
            nanoseconds,
            correct: false,
        })
    }

    /// The ways of a card of ncnn's: safe, and half and matrix as it says.
    fn ncnn_ways((half, matrix): (bool, bool)) -> Vec<Way> {
        let mut ways = vec![Way::Ncnn(Settings::SAFE)];
        ways.extend(half.then_some(Way::Ncnn(Settings::HALF)));
        ways.extend(matrix.then_some(Way::Ncnn(Settings::MATRIX)));
        ways
    }

    /// Runs `resolve` with a fake card. `results` answers for each way by
    /// name; those that are not named fail. Returns what ran.
    fn run(
        store: &Store,
        key: &str,
        caps: (bool, bool),
        results: &[(&str, Result<Measured>)],
    ) -> (Result<(Choice, bool)>, Vec<&'static str>) {
        run_ways(store, key, &ncnn_ways(caps), results)
    }

    fn run_ways(
        store: &Store,
        key: &str,
        ways: &[Way],
        results: &[(&str, Result<Measured>)],
    ) -> (Result<(Choice, bool)>, Vec<&'static str>) {
        let ran = RefCell::new(Vec::new());
        let outcome = resolve(
            store,
            key,
            ways,
            &|| false,
            &|| {},
            &mut |way| {
                ran.borrow_mut().push(way.name());
                match results.iter().find(|(name, _)| *name == way.name()) {
                    Some((_, Ok(measured))) => Ok(*measured),
                    _ => bail!("fails"),
                }
            },
            &mut || bail!("no processor"),
        );
        (outcome, ran.into_inner())
    }

    fn picked(outcome: &Result<(Choice, bool)>) -> (Option<&'static str>, bool) {
        let (choice, certain) = outcome.as_ref().unwrap();
        (choice.way.map(Way::name), *certain)
    }

    #[test]
    fn the_settings_are_tried_in_order_as_far_as_the_card_claims() {
        let (dir, store) = temp_store("order");
        let all = [
            ("safe", right(100.0)),
            ("half", right(100.0)),
            ("matrix", right(100.0)),
        ];
        let (_, ran) = run(&store, "a", (false, false), &all);
        assert_eq!(ran, ["safe"]);
        let (_, ran) = run(&store, "b", (true, false), &all);
        assert_eq!(ran, ["safe", "half"]);
        let (outcome, ran) = run(&store, "c", (true, true), &all);
        assert_eq!(ran, ["safe", "half", "matrix"]);
        // Equal speed: the safest.
        assert_eq!(picked(&outcome), (Some("safe"), true));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_less_safe_setting_has_to_be_five_percent_faster() {
        let (dir, store) = temp_store("faster");
        let times = |safe, half, matrix| {
            [
                ("safe", right(safe)),
                ("half", right(half)),
                ("matrix", right(matrix)),
            ]
        };
        let outcome = run(&store, "a", (true, true), &times(100.0, 96.0, 97.0)).0;
        assert_eq!(picked(&outcome), (Some("safe"), true));
        let outcome = run(&store, "b", (true, true), &times(100.0, 96.0, 90.0)).0;
        assert_eq!(picked(&outcome), (Some("matrix"), true));
        // The fastest need not be the last: it is compared with the best so far.
        let outcome = run(&store, "c", (true, true), &times(100.0, 60.0, 58.0)).0;
        assert_eq!(picked(&outcome), (Some("half"), true));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wrong_pixels_are_never_chosen_and_errors_are_skipped() {
        let (dir, store) = temp_store("wrong");
        let outcome = run(
            &store,
            "a",
            (true, true),
            &[
                ("safe", right(100.0)),
                ("half", wrong(10.0)),
                ("matrix", right(50.0)),
            ],
        )
        .0;
        assert_eq!(picked(&outcome), (Some("matrix"), true));
        // The safe one is wrong, so the next is taken without being faster.
        let outcome = run(
            &store,
            "b",
            (true, false),
            &[("safe", wrong(10.0)), ("half", right(300.0))],
        )
        .0;
        assert_eq!(picked(&outcome), (Some("half"), true));
        // One that fails to run does not spoil the others, but nothing is
        // remembered until it has failed twice.
        let outcome = run(&store, "c", (true, false), &[("safe", right(100.0))]).0;
        assert_eq!(picked(&outcome), (Some("safe"), false));
        assert!(store.entry("c").choice.is_none());
        let outcome = run(&store, "c", (true, false), &[("safe", right(100.0))]).0;
        assert_eq!(picked(&outcome), (Some("safe"), true));
        assert!(store.entry("c").choice.is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn nothing_right_means_the_processor_and_only_errors_are_not_remembered() {
        let (dir, store) = temp_store("processor");
        let outcome = run(
            &store,
            "wrong",
            (true, false),
            &[("safe", wrong(10.0)), ("half", wrong(10.0))],
        )
        .0;
        assert_eq!(picked(&outcome), (None, true));
        assert_eq!(store.entry("wrong").choice, Some(Choice::PROCESSOR));

        // Errors: nothing is certain, so nothing is stored.
        let (outcome, _) = run(&store, "errors", (true, false), &[("safe", wrong(10.0))]);
        assert_eq!(picked(&outcome), (None, false));
        assert_eq!(store.entry("errors").choice, None);
        let (_, ran) = run(&store, "errors", (true, false), &[("safe", right(1.0))]);
        assert_eq!(ran, ["safe", "half"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_second_call_uses_the_file_and_a_new_driver_tests_again() {
        let (dir, store) = temp_store("cache");
        let testing = Cell::new(0);
        let calls = Cell::new(0);
        let go = |key: &str| {
            resolve(
                &store,
                key,
                &ncnn_ways((true, true)),
                &|| false,
                &|| testing.set(testing.get() + 1),
                &mut |_| {
                    calls.set(calls.get() + 1);
                    right(100.0)
                },
                &mut || bail!("no processor"),
            )
            .unwrap()
        };
        let first = go("driver 1");
        assert_eq!((calls.get(), testing.get()), (3, 1));
        let second = go("driver 1");
        assert_eq!((calls.get(), testing.get()), (3, 1));
        assert_eq!(first, second);
        // A key with another driver version is another card.
        go("driver 2");
        assert_eq!((calls.get(), testing.get()), (6, 2));
        // The result is in the file in the documented shape.
        let text = fs::read_to_string(dir.join("graphics.json")).unwrap();
        let file: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(file["driver 1"]["choice"], "safe");
        assert_eq!(file["driver 1"]["nanoseconds"], 100.0);
        assert!(file["driver 1"].get("trying").is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_leftover_mark_counts_as_a_crash_and_two_skip_the_setting_for_good() {
        let (dir, store) = temp_store("crash");
        let all = [
            ("safe", right(100.0)),
            ("half", right(50.0)),
            ("matrix", right(20.0)),
        ];
        let file = |crashes: u32| {
            fs::write(
                dir.join("graphics.json"),
                json!({"k": {"trying": "matrix", "crashes": {"matrix": crashes}}}).to_string(),
            )
            .unwrap();
        };
        // First crash: counted, and tried again.
        file(0);
        let (outcome, ran) = run(&store, "k", (true, true), &all);
        assert_eq!(ran, ["safe", "half", "matrix"]);
        assert_eq!(picked(&outcome), (Some("matrix"), true));
        assert_eq!(store.entry("k").crashes["matrix"], 1);
        assert_eq!(store.entry("k").trying, None);
        // The second one: skipped.
        file(1);
        let (outcome, ran) = run(&store, "k", (true, true), &all);
        assert_eq!(ran, ["safe", "half"]);
        assert_eq!(picked(&outcome), (Some("half"), true));
        assert_eq!(store.entry("k").crashes["matrix"], 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_card_whose_every_setting_crashed_is_the_processor_for_good() {
        let (dir, store) = temp_store("allcrashed");
        fs::write(
            dir.join("graphics.json"),
            json!({"k": {"crashes": {"safe": 2}}}).to_string(),
        )
        .unwrap();
        let (outcome, ran) = run(&store, "k", (false, false), &[("safe", right(1.0))]);
        assert!(ran.is_empty());
        assert_eq!(picked(&outcome), (None, true));
        assert_eq!(store.entry("k").choice, Some(Choice::PROCESSOR));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_damaged_file_is_no_cache() {
        let (dir, store) = temp_store("damaged");
        for text in [
            "",
            "{\"k\": ",
            "[1, 2]",
            "{\"k\": 5}",
            "{\"k\": {\"choice\": \"nonsense\"}}",
        ] {
            fs::write(dir.join("graphics.json"), text).unwrap();
            let (outcome, ran) = run(&store, "k", (false, false), &[("safe", right(7.0))]);
            assert_eq!(ran, ["safe"], "{text}");
            assert_eq!(picked(&outcome), (Some("safe"), true));
            // And the file is good again.
            assert_eq!(
                store.entry("k").choice.unwrap().way,
                Some(Way::Ncnn(Settings::SAFE))
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancelling_stores_no_choice_and_leaves_no_mark() {
        let (dir, store) = temp_store("cancel");
        let stop = AtomicBool::new(false);
        let outcome = resolve(
            &store,
            "k",
            &ncnn_ways((true, true)),
            &|| stop.load(Ordering::SeqCst),
            &|| {},
            &mut |_| {
                stop.store(true, Ordering::SeqCst);
                right(100.0)
            },
            &mut || bail!("no processor"),
        );
        assert_eq!(outcome.unwrap_err().to_string(), "Cancelled");
        let entry = store.entry("k");
        assert_eq!((entry.choice, entry.trying), (None, None));

        // Cancelled before anything started.
        let outcome = resolve(
            &store,
            "k",
            &ncnn_ways((true, true)),
            &|| true,
            &|| {},
            &mut |_| panic!("must not run"),
            &mut || panic!("must not run"),
        );
        assert!(outcome.is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_test_that_waits_for_the_lock_can_be_cancelled() {
        let (dir, store) = temp_store("lock");
        // Another holder of the lock, as another wheel would be.
        let holder = Store {
            path: store.path.clone(),
        }
        .lock(&|| false)
        .unwrap();
        assert!(holder.is_some());
        let asked = AtomicUsize::new(0);
        let outcome = resolve(
            &store,
            "k",
            &ncnn_ways((false, false)),
            &|| asked.fetch_add(1, Ordering::SeqCst) >= 3,
            &|| {},
            &mut |_| panic!("must not run"),
            &mut || panic!("must not run"),
        );
        assert!(outcome.is_err());
        assert!(asked.load(Ordering::SeqCst) >= 4);
        drop(holder);
        // Free again.
        let (outcome, _) = run(&store, "k", (false, false), &[("safe", right(1.0))]);
        assert!(outcome.is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_test_that_was_killed_by_a_cancel_is_no_crash() {
        let (dir, store) = temp_store("killed");
        let marked = Entry {
            trying: Some("safe".into()),
            crashes: BTreeMap::from([("safe".to_string(), 1)]),
            ..Entry::default()
        };
        store.save("k", &marked);
        // Held by another: left alone, without waiting.
        let holder = store.lock(&|| false).unwrap();
        cancelled_in(&store, "k");
        assert_eq!(store.entry("k"), marked);
        drop(holder);
        cancelled_in(&store, "k");
        let entry = store.entry("k");
        assert_eq!((entry.trying, entry.crashes["safe"]), (None, 1));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn other_entries_of_the_file_are_kept() {
        let (dir, store) = temp_store("others");
        let other = json!({"choice": "matrix", "nanoseconds": 12.5, "future": [1, 2]});
        fs::write(
            dir.join("graphics.json"),
            json!({"other card": other}).to_string(),
        )
        .unwrap();
        let _ = run(&store, "k", (false, false), &[("safe", right(5.0))]);
        let file: Value =
            serde_json::from_str(&fs::read_to_string(dir.join("graphics.json")).unwrap()).unwrap();
        assert_eq!(file["other card"], other);
        assert_eq!(file["k"]["choice"], "safe");
        // No temporary files are left behind.
        let names: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|file| file.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            names.iter().all(|name| !name.ends_with(".tmp")),
            "{names:?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn entries_survive_a_round_trip() {
        let entry = Entry {
            choice: Some(Choice::on_card(Way::Ncnn(Settings::HALF), 131.2)),
            trying: Some("matrix".into()),
            crashes: BTreeMap::from([("matrix".to_string(), 1)]),
            errors: BTreeMap::from([("engine".to_string(), 2)]),
        };
        let value = entry.to_value();
        assert_eq!(
            value,
            json!({"choice": "half", "nanoseconds": 131.2, "trying": "matrix", "crashes": {"matrix": 1}, "errors": {"engine": 2}})
        );
        // The engine is a choice of its own, and no errors are no word.
        let engine = Entry {
            choice: Some(Choice::on_card(Way::Engine, 27.0)),
            ..Entry::default()
        };
        assert_eq!(
            engine.to_value(),
            json!({"choice": "engine", "nanoseconds": 27.0})
        );
        assert_eq!(Entry::from_value(&engine.to_value()), engine);
        assert_eq!(Entry::from_value(&value), entry);
        assert_eq!(Entry::from_value(&json!(null)), Entry::default());
    }

    #[test]
    fn the_file_is_in_the_cache_folder() {
        let os = |text: &str| Some(std::ffi::OsString::from(text));
        let file = |base: &str| PathBuf::from(base).join("hyprland-converter/graphics.json");
        assert_eq!(
            cache_file(os("/x/cache"), os("/home/me")),
            Some(file("/x/cache"))
        );
        assert_eq!(
            cache_file(os(""), os("/home/me")),
            Some(file("/home/me/.cache"))
        );
        assert_eq!(
            cache_file(os("relative"), os("/home/me")),
            Some(file("/home/me/.cache"))
        );
        assert_eq!(
            cache_file(None, os("/home/me")),
            Some(file("/home/me/.cache"))
        );
        assert_eq!(cache_file(None, None), None);
        // The tests never use it.
        assert!(Store::standard().path.is_none());
    }

    #[test]
    fn the_test_picture_is_the_same_every_time_and_in_range() {
        let first = picture(200, 120);
        assert_eq!(first, picture(200, 120));
        for plane in &first {
            assert_eq!(plane.len(), 200 * 120);
            assert!(plane.iter().all(|value| (0.0..=1.0).contains(value)));
            let (low, high) = plane
                .iter()
                .fold((1.0_f32, 0.0_f32), |(l, h), v| (l.min(*v), h.max(*v)));
            assert!(high - low > 0.3);
        }
    }

    #[test]
    fn pixels_are_compared_in_the_corner_without_its_left_and_top() {
        let scale = 2;
        let side = CROP * scale;
        let (width, height) = (side + 40, side + 10);
        let cpu: Vec<f32> = (0..side * side).map(|i| (i % 97) as f32 / 97.0).collect();
        let mut card = vec![0.5_f32; width * height];
        for y in 0..side {
            for x in 0..side {
                card[(height - side + y) * width + width - side + x] = cpu[y * side + x];
            }
        }
        let test = |card: &Vec<f32>| {
            agrees(
                [card, card, card],
                (width, height),
                [&cpu, &cpu, &cpu],
                scale,
            )
        };
        assert!(test(&card));
        let at = |x: usize, y: usize| (height - side + y) * width + width - side + x;

        // A little noise is fine.
        let mut noisy = card.clone();
        for (i, value) in noisy.iter_mut().enumerate() {
            *value += if i % 2 == 0 { 0.002 } else { -0.002 };
        }
        assert!(test(&noisy));
        // One pixel far off, or all a little off, or not a number: wrong.
        let mut far = card.clone();
        far[at(side - 1, side - 1)] += 30.0 / 255.0;
        assert!(!test(&far));
        let shifted: Vec<f32> = card.iter().map(|value| value + 2.0 / 255.0).collect();
        assert!(!test(&shifted));
        for bad in [f32::NAN, f32::INFINITY] {
            let mut broken = card.clone();
            broken[at(side - 3, side - 3)] = bad;
            assert!(!test(&broken));
        }
        // The margin at the left and top is not looked at.
        let mut margin = card.clone();
        margin[at(5, 5)] = 100.0;
        margin[at(SKIP * scale - 1, side - 1)] = 100.0;
        margin[at(side - 1, SKIP * scale - 1)] = 100.0;
        assert!(test(&margin));
        let mut inside = card;
        inside[at(SKIP * scale, SKIP * scale)] += 0.5;
        assert!(!test(&inside));
    }

    #[test]
    fn a_crash_is_recorded_and_a_certain_one_skips_the_setting_at_once() {
        let (dir, store) = temp_store("crashed");
        // The stored choice crashed in real work: once is not enough.
        let chosen = Entry {
            choice: Some(Choice::on_card(Way::Ncnn(Settings::HALF), 50.0)),
            ..Entry::default()
        };
        store.save("k", &chosen);
        crashed_in(&store, "k", "half", false);
        let entry = store.entry("k");
        assert_eq!(entry.crashes["half"], 1);
        assert!(entry.choice.is_some());
        // The second one drops the choice, so that the next start tests again.
        crashed_in(&store, "k", "half", false);
        let entry = store.entry("k");
        assert_eq!(entry.crashes["half"], 2);
        assert_eq!(entry.choice, None);
        let (outcome, ran) = run(
            &store,
            "k",
            (true, true),
            &[("safe", right(100.0)), ("matrix", right(80.0))],
        );
        assert_eq!(ran, ["safe", "matrix"]);
        assert_eq!(picked(&outcome), (Some("matrix"), true));

        // While testing it is certain, and the leftover mark goes, so that it
        // does not count again when the test starts next time.
        let testing = Entry {
            trying: Some("matrix".into()),
            ..Entry::default()
        };
        store.save("t", &testing);
        crashed_in(&store, "t", "matrix", true);
        let entry = store.entry("t");
        assert_eq!((entry.crashes["matrix"], entry.trying), (2, None));
        let (outcome, ran) = run(
            &store,
            "t",
            (true, true),
            &[
                ("safe", right(100.0)),
                ("half", right(90.0)),
                ("matrix", right(1.0)),
            ],
        );
        assert_eq!(ran, ["safe", "half"]);
        assert_eq!(picked(&outcome), (Some("half"), true));
        assert_eq!(store.entry("t").crashes["matrix"], 2);

        // Another setting's crash leaves the choice alone, and files are kept.
        let other = Entry {
            choice: Some(Choice::on_card(Way::Ncnn(Settings::SAFE), 10.0)),
            ..Entry::default()
        };
        store.save("o", &other);
        crashed_in(&store, "o", "matrix", true);
        assert!(store.entry("o").choice.is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_slow_card_loses_to_a_processor_that_is_clearly_faster() {
        let (dir, store) = temp_store("slow");
        let go = |key: &str, card: f64, cpu: Option<f64>| {
            let asked = Cell::new(0);
            let outcome = resolve(
                &store,
                key,
                &ncnn_ways((false, false)),
                &|| false,
                &|| {},
                &mut |_| right(card),
                &mut || {
                    asked.set(asked.get() + 1);
                    cpu.ok_or_else(|| anyhow::anyhow!("fails"))
                },
            )
            .unwrap();
            (outcome.0, asked.get())
        };
        // A card that is not slow is not compared at all.
        let (choice, asked) = go("fast", 300.0, Some(10.0));
        assert_eq!((choice.way, asked), (Some(Way::Ncnn(Settings::SAFE)), 0));
        // Above 400 it is: the processor does 600 to 1300 now.
        let (choice, asked) = go("above", 500.0, Some(10.0));
        assert_eq!((choice.way, asked), (None, 1));
        // Slow, and the processor needs 1.3 times less: the processor, for good.
        let (choice, asked) = go("slow", 2600.0, Some(2000.0));
        assert_eq!((choice.way, choice.why, asked), (None, Why::Slow, 1));
        assert!(choice.slow());
        assert_eq!(store.entry("slow").choice, Some(choice));
        // Not clearly faster, or not measurable: the card.
        assert!(go("close", 2600.0, Some(2100.0)).0.way.is_some());
        assert!(go("unknown", 2600.0, None).0.way.is_some());
        // The file says why, and the reason survives a round trip.
        let text = fs::read_to_string(dir.join("graphics.json")).unwrap();
        let file: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(file["slow"]["choice"], "processor");
        assert_eq!(file["slow"]["why"], "slow");
        assert_eq!(store.entry("slow").choice.unwrap().why, Why::Slow);
        // Nothing right is a processor of the other kind.
        let (outcome, _) = run(&store, "wrong", (false, false), &[("safe", wrong(1.0))]);
        let (choice, _) = outcome.unwrap();
        assert_eq!((choice.way, choice.why), (None, Why::Wrong));
        assert!(!choice.slow());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_test_picture_is_made_smaller_for_a_slow_card() {
        let tile = (1920, 1088);
        let time = |size: (usize, usize), ns: f64| (size.0 * size.1) as f64 * ns * 1e-9;
        // Fast enough, or not known: the full width and 256 high.
        assert_eq!(test_size(tile, 130.0), (1920, 256));
        assert_eq!(test_size(tile, 0.0), (1920, 256));
        assert_eq!(test_size(tile, f64::NAN), (1920, 256));
        // Slower: lower first, and in time.
        let lower = test_size(tile, 1000.0);
        assert_eq!(lower.0, 1920);
        assert!(lower.1 < 256 && lower.1 >= CROP, "{lower:?}");
        assert!(time(lower, 1000.0) <= TEST_RUN_LIMIT);
        // Even slower: not below 96 high, and then narrower, not below 512.
        let narrow = test_size(tile, 5000.0);
        assert_eq!(narrow.1, CROP);
        assert!(narrow.0 < 1920 && narrow.0 >= NARROWEST, "{narrow:?}");
        assert!(time(narrow, 5000.0) <= TEST_RUN_LIMIT);
        assert_eq!(test_size(tile, 1e9), (NARROWEST, CROP));
        // A smaller tile is never made wider, nor is the height raised.
        assert_eq!(test_size((300, 100), 1e9), (300, CROP));
        assert_eq!(test_size((300, 1000), 1.0), (300, 256));
        assert_eq!(test_size((64, 64), 1.0), (CROP, CROP));
    }

    #[test]
    fn the_test_was_changed() {
        // Results from before the engine was one of the ways are not used.
        assert_eq!(TEST, 4);
    }

    /// The real thing, on whatever card there is: it must pick something and
    /// agree with the processor.
    #[test]
    fn the_real_card_gets_a_choice() {
        let Some(_turn) = crate::upscale::testing::take_turn() else {
            return;
        };
        let Ok(vulkan) = Vulkan::start() else {
            return;
        };
        let Some(gpu) = vulkan.usable().first().map(|gpu| vulkan.with_memory(gpu)) else {
            return;
        };
        let testing = AtomicUsize::new(0);
        let go = || {
            choose(Scale::Two, &vulkan, &gpu, (512, 512), &|| false, &|| {
                testing.fetch_add(1, Ordering::SeqCst);
            })
            .unwrap()
        };
        let choice = go();
        eprintln!("{} -> {choice:?}", gpu.name);
        let again = go();
        assert_eq!(choice, again);
        assert!(testing.load(Ordering::SeqCst) <= 1);
        if let Some(way) = choice.way {
            assert!(
                way == Way::Ncnn(Settings::SAFE) || gpu.half || gpu.engine,
                "{way:?}"
            );
            assert!(choice.nanoseconds > 0.0);
        }
    }

    fn card(driver: Driver, half: bool, matrix: bool, engine: bool) -> Gpu {
        Gpu {
            index: 0,
            kind: crate::gpu::GpuKind::Discrete,
            memory: 0,
            vendor: 0x10de,
            device: 1,
            name: "card".into(),
            driver,
            driver_version: 0,
            half,
            matrix,
            engine,
        }
    }

    fn names(ways: Vec<Way>) -> Vec<&'static str> {
        ways.into_iter().map(Way::name).collect()
    }

    #[test]
    fn the_ways_of_a_card_follow_what_it_says_and_its_driver() {
        // NVIDIA's own driver: the engine first, nothing of ncnn comes near it.
        let rtx = card(Driver::Nvidia, true, true, true);
        assert_eq!(names(ways(&rtx)), ["engine", "safe", "half", "matrix"]);
        // Any other driver: the engine last, as the least known.
        let radv = card(Driver::Radv, true, true, true);
        assert_eq!(names(ways(&radv)), ["safe", "half", "matrix", "engine"]);
        // No matrix cores, so no engine: ncnn as before.
        let old = card(Driver::Nvidia, true, false, false);
        assert_eq!(names(ways(&old)), ["safe", "half"]);
        // Not even 16 bits.
        let plain = card(Driver::IntelMesa, false, false, false);
        assert_eq!(names(ways(&plain)), ["safe"]);
    }

    #[test]
    fn the_names_of_the_ways_are_the_words_of_the_file() {
        for way in [
            Way::Engine,
            Way::Ncnn(Settings::SAFE),
            Way::Ncnn(Settings::HALF),
            Way::Ncnn(Settings::MATRIX),
        ] {
            assert_eq!(Way::from_name(way.name()), Some(way));
        }
        assert_eq!(Way::from_name("nonsense"), None);
    }

    #[test]
    fn the_key_has_both_versions() {
        let key = key(Scale::Two, &card(Driver::Nvidia, true, true, true));
        assert!(
            key.contains(&format!("engine {}", vulkan::version())),
            "{key}"
        );
        assert!(key.contains("ncnn "), "{key}");
        assert!(key.ends_with(&format!("test {TEST}")), "{key}");
    }

    const ALL: [Way; 4] = [
        Way::Engine,
        Way::Ncnn(Settings::SAFE),
        Way::Ncnn(Settings::HALF),
        Way::Ncnn(Settings::MATRIX),
    ];

    #[test]
    fn an_engine_that_is_right_ends_the_test() {
        let (dir, store) = temp_store("engine-first");
        let all = [
            ("engine", right(27.0)),
            ("safe", right(100.0)),
            ("matrix", right(80.0)),
        ];
        let (outcome, ran) = run_ways(&store, "a", &ALL, &all);
        assert_eq!(ran, ["engine"]);
        assert_eq!(picked(&outcome), (Some("engine"), true));
        assert_eq!(store.entry("a").choice.unwrap().way, Some(Way::Engine));
        // Wrong, failing or crashed twice: the ones of ncnn follow, and the best
        // is taken.
        let (outcome, ran) = run_ways(
            &store,
            "b",
            &ALL,
            &[
                ("engine", wrong(20.0)),
                ("safe", right(100.0)),
                ("half", right(120.0)),
                ("matrix", right(80.0)),
            ],
        );
        assert_eq!(ran, ["engine", "safe", "half", "matrix"]);
        assert_eq!(picked(&outcome), (Some("matrix"), true));
        let (outcome, ran) = run_ways(&store, "c", &ALL, &[("safe", right(100.0))]);
        assert_eq!(ran, ["engine", "safe", "half", "matrix"]);
        assert_eq!(picked(&outcome), (Some("safe"), false));
        fs::write(
            dir.join("graphics.json"),
            json!({"d": {"crashes": {"engine": 2}}}).to_string(),
        )
        .unwrap();
        let (outcome, ran) = run_ways(
            &store,
            "d",
            &ALL,
            &[
                ("engine", right(1.0)),
                ("safe", right(100.0)),
                ("half", right(120.0)),
                ("matrix", right(130.0)),
            ],
        );
        assert_eq!(ran, ["safe", "half", "matrix"]);
        assert_eq!(picked(&outcome), (Some("safe"), true));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn on_another_driver_the_engine_has_to_be_five_percent_faster() {
        let (dir, store) = temp_store("engine-last");
        let ways = [
            Way::Ncnn(Settings::SAFE),
            Way::Ncnn(Settings::MATRIX),
            Way::Engine,
        ];
        let times = |engine| {
            [
                ("safe", right(100.0)),
                ("matrix", right(60.0)),
                ("engine", right(engine)),
            ]
        };
        let (outcome, ran) = run_ways(&store, "close", &ways, &times(58.0));
        assert_eq!(ran, ["safe", "matrix", "engine"]);
        assert_eq!(picked(&outcome), (Some("matrix"), true));
        let (outcome, _) = run_ways(&store, "faster", &ways, &times(50.0));
        assert_eq!(picked(&outcome), (Some("engine"), true));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_error_decides_for_good_only_when_it_comes_twice() {
        let (dir, store) = temp_store("errors");
        let others = [
            ("matrix", right(80.0)),
            ("half", right(120.0)),
            ("safe", right(100.0)),
        ];
        // The engine fails once (no memory because a game runs): the matrix
        // cores are used now, and nothing is remembered.
        let (outcome, _) = run_ways(&store, "k", &ALL, &others);
        assert_eq!(picked(&outcome), (Some("matrix"), false));
        let entry = store.entry("k");
        assert_eq!((entry.choice, entry.errors["engine"]), (None, 1));
        // The next time the engine works: it is used, and remembered.
        let works = [("engine", right(27.0))];
        let (outcome, _) = run_ways(&store, "k", &ALL, &works);
        assert_eq!(picked(&outcome), (Some("engine"), true));
        assert!(store.entry("k").errors.is_empty());
        // Another card: it fails again the next time, so it is for good.
        let (_, _) = run_ways(&store, "j", &ALL, &others);
        let (outcome, _) = run_ways(&store, "j", &ALL, &others);
        assert_eq!(picked(&outcome), (Some("matrix"), true));
        let entry = store.entry("j");
        assert_eq!(entry.errors["engine"], 2);
        assert_eq!(entry.choice.unwrap().way, Some(Way::Ncnn(Settings::MATRIX)));
        // It is in the file, and only when there are errors.
        let file: Value =
            serde_json::from_str(&fs::read_to_string(dir.join("graphics.json")).unwrap()).unwrap();
        assert_eq!(file["j"]["errors"]["engine"], 2);
        assert!(file["k"].get("errors").is_none());
        // Nothing right and an error stays never remembered.
        let (outcome, _) = run_ways(&store, "n", &ALL, &[("safe", wrong(10.0))]);
        assert_eq!(picked(&outcome), (None, false));
        let _ = fs::remove_dir_all(&dir);
    }

    /// A picture of stripes and a square: a pixel off by one shows.
    fn bytes(width: usize, height: usize) -> Vec<u8> {
        (0..width * height * 3)
            .map(|i| {
                let (x, y) = ((i / 3) % width, (i / 3) / width);
                ((x * 7 + y * 3 + i % 3 * 40) % 251) as u8
            })
            .collect()
    }

    #[test]
    fn the_bytes_of_the_engine_are_compared_with_the_processors() {
        let (width, height) = (200, 120);
        let want = bytes(width, height);
        assert!(agrees_bytes(&want, &want));
        // A little off everywhere: right.
        let off: Vec<u8> = want
            .iter()
            .enumerate()
            .map(|(i, b)| if i % 2 == 0 { b.saturating_add(1) } else { *b })
            .collect();
        assert!(agrees_bytes(&off, &want));
        // More than a code off on the whole: wrong.
        let more: Vec<u8> = want.iter().map(|b| b.saturating_add(3)).collect();
        assert!(!agrees_bytes(&more, &want));
        // Shifted by a pixel.
        let mut shifted = want.clone();
        shifted.rotate_right(3);
        assert!(!agrees_bytes(&shifted, &want));
        // One wrong tile of 16 x 16 pixels.
        let mut tile = want.clone();
        for y in 40..56 {
            for x in 80..96 {
                tile[(y * width + x) * 3] = tile[(y * width + x) * 3].wrapping_add(100);
            }
        }
        assert!(!agrees_bytes(&tile, &want));
        // Not the same size, or nothing.
        assert!(!agrees_bytes(&want[1..], &want));
        assert!(!agrees_bytes(&[], &[]));
    }

    #[test]
    fn a_way_is_given_up_when_the_file_says_so() {
        let (dir, store) = temp_store("given-up");
        assert!(!crashed_in(&store, "k", "engine", false));
        assert!(crashed_in(&store, "k", "engine", false));
        assert!(crashed_in(&store, "t", "engine", true));
        // Another way of the same card is not.
        assert!(!crashed_in(&store, "k", "matrix", false));
        // Where nothing can be written, nothing is given up, however sure.
        let nowhere = Store { path: None };
        assert!(!crashed_in(&nowhere, "k", "engine", true));
        assert!(!crashed("k", "engine", true));
        let blocked = Store {
            path: Some(dir.join("file").join("graphics.json")),
        };
        fs::write(dir.join("file"), b"not a folder").unwrap();
        assert!(!crashed_in(&blocked, "k", "engine", true));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_engine_is_in_use_when_the_file_has_a_choice_of_this_version() {
        let (dir, store) = temp_store("in-use");
        let key =
            |version: &str| format!("10de:2487|card|NVIDIA|1|ncnn 2|engine {version}|2x|test 4");
        let file =
            |entries: Value| fs::write(dir.join("graphics.json"), entries.to_string()).unwrap();
        // No file.
        assert!(!engine_in_use_in(&store, "v1"));
        file(json!({ key("v1"): {"choice": "engine", "nanoseconds": 27.0} }));
        assert!(engine_in_use_in(&store, "v1"));
        // Another version of the engine, or ncnn's or the processor's choices.
        assert!(!engine_in_use_in(&store, "v2"));
        file(json!({ key("v1"): {"choice": "matrix"} }));
        assert!(!engine_in_use_in(&store, "v1"));
        file(json!({ key("v1"): {"choice": "processor", "why": "slow"} }));
        assert!(!engine_in_use_in(&store, "v1"));
        // The engine in the name of another card only counts as a choice.
        file(json!({ key("v1"): {"crashes": {"engine": 1}} }));
        assert!(!engine_in_use_in(&store, "v1"));
        // Any card and scale.
        file(
            json!({ key("v1"): {"choice": "matrix"}, "other|engine v1|4x": {"choice": "engine"} }),
        );
        assert!(engine_in_use_in(&store, "v1"));
        // A damaged file.
        fs::write(dir.join("graphics.json"), "{\"k\": ").unwrap();
        assert!(!engine_in_use_in(&store, "v1"));
        assert!(!engine_in_use());
        let _ = fs::remove_dir_all(&dir);
    }
}
