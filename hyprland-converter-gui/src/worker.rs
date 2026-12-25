//! Upscaling in a process of its own, so that a crash in a graphics driver ends
//! only that process, and the work goes on.
//!
//! The program starts itself as `--upscale-worker`. The worker speaks one line
//! at a time on its standard output:
//!
//! ```text
//! progress 0.1234         how far it is
//! note <text> | note      something for the user (a tab begins a new line), or
//!                         nothing any more
//! card <setting> <key>    real work has started on a card
//! card                    ... and is not on a card any more
//! testing <setting> <key> a setting of a card is being tested
//! tested                  ... and the test is over
//! error <message>         before exit code 1
//! text <line>             a line of the report (`--graphics-worker`)
//! ```
//!
//! Where the worker dies (a signal, or an exit without `error`) tells the
//! parent what to blame, and it starts a new worker with a safer plan.

use crate::job::{self, Job};
use crate::tuning::Way;
use crate::upscale::Scale;
use anyhow::{Context, Result, bail};
use std::ffi::{OsStr, OsString};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Workers that may be started for one file: two for the engine to crash in, one
/// more for a crash in a test, two for ncnn, and the processor, which is the last.
const MAX_STARTS: usize = 6;
/// Tries of `--graphics` that a crash in a test may cost.
const MAX_GRAPHICS_STARTS: usize = 6;

// ---------------------------------------------------------------------------
// The worker's side
// ---------------------------------------------------------------------------

/// Set in a worker: the lines are spoken, and the watchdog and the ways of
/// breaking it on purpose are on.
static ACTIVE: AtomicBool = AtomicBool::new(false);
static OUT: Mutex<()> = Mutex::new(());

/// Says one line to the parent. Does nothing outside a worker.
fn say(line: &str) {
    if !ACTIVE.load(Ordering::SeqCst) {
        return;
    }
    let _turn = OUT.lock().unwrap_or_else(|err| err.into_inner());
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

/// Whether this process is a worker.
pub fn is_worker() -> bool {
    ACTIVE.load(Ordering::SeqCst)
}

/// Real work has started on a card with these settings, or has left it.
pub fn on_card(setting: Option<(&str, &str)>) {
    match setting {
        Some((setting, key)) => say(&format!("card {setting} {key}")),
        None => say("card"),
    }
}

pub fn testing(setting: &str, key: &str) {
    say(&format!("testing {setting} {key}"));
}

pub fn tested() {
    say("tested");
}

/// How long a step on the graphics card may take before the worker is ended: a
/// hung driver cannot be interrupted. Time that passes while the computer
/// sleeps does not count.
#[derive(Clone, Copy)]
pub enum Limit {
    /// Making the instance and listing the cards, or opening a card.
    CardStart,
    /// Loading a network.
    Load,
    /// One run on the card.
    Run,
}

impl Limit {
    fn seconds(self) -> u64 {
        #[cfg(any(test, debug_assertions))]
        if let Some(seconds) = std::env::var("HYPRLAND_CONVERTER_WATCHDOG")
            .ok()
            .and_then(|text| text.parse().ok())
        {
            return seconds;
        }
        match self {
            Limit::CardStart => 30,
            Limit::Load => 120,
            Limit::Run => 60,
        }
    }
}

static DEADLINES: Mutex<Vec<(u64, Instant)>> = Mutex::new(Vec::new());
static NEXT_DEADLINE: AtomicU64 = AtomicU64::new(1);

/// A deadline that is withdrawn when it is dropped.
pub struct Watch(Option<u64>);

/// Ends the worker if the step that this lives for takes longer than `limit`.
/// Does nothing outside a worker.
pub fn watch(limit: Limit) -> Watch {
    if !ACTIVE.load(Ordering::SeqCst) {
        return Watch(None);
    }
    let id = NEXT_DEADLINE.fetch_add(1, Ordering::SeqCst);
    let end = Instant::now() + Duration::from_secs(limit.seconds());
    DEADLINES
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .push((id, end));
    Watch(Some(id))
}

impl Drop for Watch {
    fn drop(&mut self) {
        if let Some(id) = self.0 {
            DEADLINES
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .retain(|(other, _)| *other != id);
        }
    }
}

fn start_watchdog() {
    std::thread::spawn(|| {
        loop {
            std::thread::sleep(Duration::from_millis(100));
            let late = DEADLINES
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .iter()
                .any(|(_, end)| *end <= Instant::now());
            if late {
                eprintln!("hyprland-converter worker: the graphics driver does not answer");
                std::process::abort();
            }
        }
    });
}

thread_local! {
    /// Above zero while the settings of a card are tested on this thread.
    static TESTING: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Marks the runs of this thread as tests until it is dropped.
pub struct TuningScope;

pub fn tuning_scope() -> TuningScope {
    TESTING.with(|depth| depth.set(depth.get() + 1));
    TuningScope
}

impl Drop for TuningScope {
    fn drop(&mut self) {
        TESTING.with(|depth| depth.set(depth.get() - 1));
    }
}

/// Where the worker dies on purpose, from `HYPRLAND_CONVERTER_BREAK`, in builds
/// for development only.
#[cfg(any(test, debug_assertions))]
fn breaking() -> Option<String> {
    ACTIVE
        .load(Ordering::SeqCst)
        .then(|| std::env::var("HYPRLAND_CONVERTER_BREAK").ok())
        .flatten()
}

/// Dies here if the environment asks for `point` (`start`, `test-matrix`...).
pub fn break_at(point: &str) {
    #[cfg(any(test, debug_assertions))]
    if breaking().as_deref() == Some(point) {
        std::process::abort();
    }
    let _ = point;
}

/// Called before every run on a card. Breaks it as the environment asks, for
/// real work only: `run:N` and `once:run:N` die in the Nth run, `lost:N` fails
/// from the Nth on, `hang` never ends.
pub fn on_run() -> Result<()> {
    #[cfg(any(test, debug_assertions))]
    if let Some(way) = breaking()
        && TESTING.with(|depth| depth.get()) == 0
    {
        static RUNS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let count = RUNS.fetch_add(1, Ordering::SeqCst) + 1;
        let at = |text: &str| text.parse::<usize>().ok();
        match way.split(':').collect::<Vec<_>>()[..] {
            ["run", n] if at(n) == Some(count) => std::process::abort(),
            ["once", "run", n] if at(n) == Some(count) && first_time() => std::process::abort(),
            ["lost", n] if at(n).is_some_and(|n| count >= n) => {
                bail!("The upscaler failed (-4).")
            }
            ["hang"] => loop {
                std::thread::sleep(Duration::from_secs(3600));
            },
            _ => {}
        }
    }
    Ok(())
}

/// True once for the file that `HYPRLAND_CONVERTER_BREAK_ONCE` names, so that
/// only the first process breaks.
#[cfg(any(test, debug_assertions))]
fn first_time() -> bool {
    std::env::var_os("HYPRLAND_CONVERTER_BREAK_ONCE").is_some_and(|path| {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .is_ok()
    })
}

/// What every worker does first. False when the parent is gone already.
fn begin() -> bool {
    job::stay_in_group();
    let parent = nix::unistd::getppid();
    // The parent is waiting for us on a thread of its own: when it dies, so do
    // we. A parent that died before this line is noticed by its pid.
    // SAFETY: only sets what signal this process gets when its parent dies.
    unsafe {
        nix::libc::prctl(
            nix::libc::PR_SET_PDEATHSIG,
            nix::libc::SIGTERM as nix::libc::c_ulong,
        )
    };
    if parent.as_raw() == 1 || nix::unistd::getppid() != parent {
        return false;
    }
    ACTIVE.store(true, Ordering::SeqCst);
    start_watchdog();
    true
}

/// `--upscale-worker <auto|processor> <2|4> <input> <output>`. Returns the exit
/// code.
pub fn run_upscale(args: &[OsString]) -> i32 {
    let [mode, scale, input, output] = args else {
        eprintln!("hyprland-converter: wrong arguments for the upscaling worker");
        return 2;
    };
    let scale = match scale.to_str() {
        Some("2") => Scale::Two,
        Some("4") => Scale::Four,
        _ => return 2,
    };
    if !begin() {
        return 0;
    }
    if mode == "processor" {
        crate::upscale::use_processor_only();
    }
    let job = Arc::new(Job::default());
    job::cancel_on_termination(&job);
    let (input, output) = (Path::new(input), Path::new(output));
    let result = with_progress(&job, || {
        crate::convert::upscale_in_process(input, output, scale, &job)
    });
    match result {
        Ok(()) => 0,
        Err(err) => {
            // Killed by the parent's death: nobody else removes the file.
            if job.is_cancelled() {
                let _ = std::fs::remove_file(output);
            }
            say(&format!("error {}", one_line(&format!("{err:#}"))));
            1
        }
    }
}

/// Ends the process at once. The exit handlers of a graphics driver are not
/// run: one that crashes there would spoil work that is done.
pub fn leave(code: i32) -> ! {
    // SAFETY: ends the process; everything that was said is flushed already.
    unsafe { nix::libc::_exit(code) }
}

/// `--graphics-worker`: prints the report as `text` lines. Returns the exit
/// code.
pub fn run_graphics() -> i32 {
    if !begin() {
        return 0;
    }
    let job = Arc::new(Job::default());
    job::cancel_on_termination(&job);
    for line in crate::graphics::report(&job).lines() {
        say(&format!("text {line}"));
    }
    0
}

fn one_line(text: &str) -> String {
    text.replace(['\n', '\r'], " ")
}

/// Runs `work`, and tells the parent about progress and notes meanwhile, at
/// most ten times a second.
fn with_progress<T>(job: &Arc<Job>, work: impl FnOnce() -> T) -> T {
    pump_progress(job, Duration::from_millis(100), work)
}

/// `with_progress` with the time between two looks as an argument.
fn pump_progress<T>(job: &Arc<Job>, tick: Duration, work: impl FnOnce() -> T) -> T {
    let done = Arc::new(AtomicBool::new(false));
    let pump = {
        let (job, done) = (job.clone(), done.clone());
        std::thread::spawn(move || {
            let (mut fraction, mut note) = (None, None);
            loop {
                let finished = done.load(Ordering::SeqCst);
                let now = job.fraction();
                if fraction != Some(now) {
                    fraction = Some(now);
                    say(&format!("progress {now:.4}"));
                }
                let now = job.noted();
                if note.as_ref() != Some(&now) {
                    say(&match &now {
                        Some(text) => format!("note {}", one_line(&text.replace('\n', "\t"))),
                        None => "note".to_string(),
                    });
                    note = Some(now);
                }
                if finished {
                    break;
                }
                // Woken when the work is done, so the end does not wait for a tick.
                std::thread::park_timeout(tick);
            }
        })
    };
    let result = work();
    done.store(true, Ordering::SeqCst);
    pump.thread().unpark();
    let _ = pump.join();
    result
}

// ---------------------------------------------------------------------------
// The parent's side
// ---------------------------------------------------------------------------

/// What the worker said last about where it was.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum State {
    /// Starting, or between a test and the work.
    #[default]
    Start,
    Card {
        setting: String,
        key: String,
    },
    Testing {
        setting: String,
        key: String,
    },
}

/// One line of the worker.
#[derive(Debug, PartialEq)]
enum Line {
    Progress(f32),
    Note(Option<String>),
    State(State),
    Error(String),
    Text(String),
}

/// `None` for what is not a line of the protocol.
fn parse(line: &str) -> Option<Line> {
    let (word, rest) = line.split_once(' ').unwrap_or((line, ""));
    let named = |rest: &str| {
        let (setting, key) = rest.split_once(' ')?;
        Some((setting.to_string(), key.to_string()))
    };
    Some(match word {
        "progress" => Line::Progress(rest.parse().ok().filter(|value: &f32| value.is_finite())?),
        "note" if rest.is_empty() => Line::Note(None),
        "note" => Line::Note(Some(rest.replace('\t', "\n"))),
        "card" if rest.is_empty() => Line::State(State::Start),
        "card" => {
            let (setting, key) = named(rest)?;
            Line::State(State::Card { setting, key })
        }
        "testing" => {
            let (setting, key) = named(rest)?;
            Line::State(State::Testing { setting, key })
        }
        "tested" => Line::State(State::Start),
        "error" => Line::Error(rest.to_string()),
        "text" => Line::Text(rest.to_string()),
        _ => return None,
    })
}

/// A program that is started as the worker: `/proc/self/exe` with nothing in
/// front of the worker's own arguments. Tests put a script behind `sh`.
pub struct Program {
    path: PathBuf,
    args: Vec<OsString>,
}

impl Program {
    /// This program. `/proc/self/exe` also works after the file was replaced
    /// by a new build.
    pub fn this() -> Self {
        Self {
            path: "/proc/self/exe".into(),
            args: Vec::new(),
        }
    }

    #[cfg(test)]
    fn script(script: &Path) -> Self {
        Self {
            path: "sh".into(),
            args: vec![script.into()],
        }
    }

    fn command(&self, args: &[&OsStr]) -> Command {
        let set = |name: &str| std::env::var_os(name).is_some();
        let cache_set = set("__GL_SHADER_DISK_CACHE");
        // The file is only read when it matters.
        let engine = !cache_set && crate::tuning::engine_in_use();
        self.command_with(args, set("VK_LOADER_LAYERS_DISABLE"), cache_set, engine)
    }

    /// `layers_set`, `cache_set`: the user has said which Vulkan layers to load,
    /// or what the driver's disk cache does. `engine`: our own engine is what
    /// the card is used with.
    fn command_with(
        &self,
        args: &[&OsStr],
        layers_set: bool,
        cache_set: bool,
        engine: bool,
    ) -> Command {
        let mut command = Command::new(&self.path);
        command.args(&self.args).args(args);
        // Overlays, recorders and Mesa's reordering of the cards have no place in
        // a worker, which chooses its card itself.
        if !layers_set {
            command.env("VK_LOADER_LAYERS_DISABLE", "~implicit~");
        }
        // NVIDIA's driver analyses a shader that it has in its disk cache in the
        // background, and for five runs our layers run with its counters in
        // them, up to 29 times as slow: 4.5 s lost in the middle of a 1080p job
        // (328 frames at 2x: 24.9 s, 20.4 s without). Our engine has a pipeline
        // cache of its own, so its start costs the same. ncnn has no such stall and
        // needs the driver's cache: it starts in 0.9 s with it, in 1.5 s without.
        if engine && !cache_set {
            command.env("__GL_SHADER_DISK_CACHE", "0");
        }
        command
    }
}

/// How one worker ended.
struct Ended {
    status: ExitStatus,
    state: State,
    error: Option<String>,
}

impl Ended {
    fn crashed(&self) -> bool {
        self.status.signal().is_some() || (!self.status.success() && self.error.is_none())
    }
}

/// Runs `command` as a worker, handing every line that is part of the protocol
/// to `on_line`. When it is over, nothing of its group is left.
fn run_child(job: &Job, mut command: Command, mut on_line: impl FnMut(&Line)) -> Result<Ended> {
    let mut running = job
        .spawn(&mut command, Stdio::null(), Stdio::piped())
        .context("Could not start the upscaler")?;
    let mut state = State::Start;
    let mut error = None;
    if let Some(stdout) = running.take_stdout() {
        for line in BufReader::new(stdout).split(b'\n').map_while(Result::ok) {
            // What was said before the end is still read: where the worker was
            // matters.
            if job.is_cancelled() {
                running.kill();
            }
            let Some(line) = parse(&String::from_utf8_lossy(&line)) else {
                continue;
            };
            match &line {
                Line::State(now) => state = now.clone(),
                Line::Error(message) => error = Some(message.clone()),
                _ => {}
            }
            if !job.is_cancelled() {
                on_line(&line);
            }
        }
    }
    // Whatever the worker started must not outlive it.
    let (status, _) = running
        .finish_status(true)
        .context("Could not wait for the upscaler")?;
    Ok(Ended {
        status,
        state,
        error,
    })
}

/// What the user is told, in two parts: the worker's is newer, and wins over the
/// parent's.
#[derive(Default)]
struct Notes {
    parent: Option<String>,
    worker: Option<String>,
}

impl Notes {
    fn show(&self, job: &Job) {
        job.note(self.worker.clone().or_else(|| self.parent.clone()));
    }
}

/// The vendor of the card that `key` (from `tuning::key`) names, as the notes
/// call its driver: "NVIDIA", or "Graphics" where it is not known.
fn driver_name(key: Option<&str>) -> String {
    key.and_then(|key| u32::from_str_radix(key.get(..4)?, 16).ok())
        .map_or("Graphics", crate::graphics::vendor_name)
        .to_string()
}

/// Makes `input` `scale` times larger in a worker, and again in a new one
/// where the driver crashes, in the end on the processor.
pub fn upscale(input: &Path, output: &Path, scale: Scale, job: &Job) -> Result<()> {
    upscale_with(
        &Program::this(),
        input,
        output,
        scale,
        job,
        &crate::tuning::crashed,
    )
}

/// What records a crash of a way on a card (key, way, whether it is certain) and
/// says whether the way is given up from now on.
type Record<'a> = &'a dyn Fn(&str, &str, bool) -> bool;

fn upscale_with(
    program: &Program,
    input: &Path,
    output: &Path,
    scale: Scale,
    job: &Job,
    record: Record<'_>,
) -> Result<()> {
    let factor = scale.factor().to_string();
    let mut notes = Notes::default();
    let (mut processor, mut card_crashes) = (false, 0);
    for start in 1..=MAX_STARTS {
        // The last start is always the safe one.
        processor |= start == MAX_STARTS;
        if start > 1 {
            job.restart();
        }
        let mode = if processor { "processor" } else { "auto" };
        let command = program.command(&[
            "--upscale-worker".as_ref(),
            mode.as_ref(),
            factor.as_ref(),
            input.as_os_str(),
            output.as_os_str(),
        ]);
        let ended = run_child(job, command, |line| match line {
            Line::Progress(fraction) => job.report(*fraction),
            Line::Note(text) => {
                notes.worker = text.clone();
                notes.show(job);
            }
            _ => {}
        })?;
        if job.is_cancelled() {
            forget_test(&ended.state);
            bail!("Cancelled");
        }
        if ended.status.success() {
            job.report(1.0);
            return Ok(());
        }
        if !ended.crashed() {
            bail!("{}", ended.error.unwrap_or_default());
        }
        // A half written file must not stay, but the name stays reserved.
        let _ = std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(output);
        if processor {
            bail!("The upscaler stopped unexpectedly.");
        }
        let blame = match &ended.state {
            State::Testing { setting, key } => {
                record(key, setting, true);
                Some(key)
            }
            State::Card { setting, key } => {
                // SIGKILL comes from outside, mostly from a system without
                // memory: that says nothing about the setting.
                let given_up = ended.status.signal() != Some(nix::libc::SIGKILL)
                    && record(key, setting, false);
                card_crashes += 1;
                // The engine is our own and the newest code, so it is the likelier
                // culprit: when it is given up, ncnn gets its chances on the card
                // in this job, not the processor, which is 20 times slower.
                if given_up && setting == Way::Engine.name() {
                    card_crashes = 0;
                }
                Some(key)
            }
            State::Start => None,
        };
        let driver = driver_name(blame.map(String::as_str));
        let again =
            blame.is_some() && (card_crashes < 2 || matches!(ended.state, State::Testing { .. }));
        processor = !again;
        notes.worker = None;
        notes.parent = Some(if again {
            format!("{driver} driver crashed: trying again")
        } else {
            crate::upscale::slow_on_processor(&format!("{driver} driver crashed"))
        });
        notes.show(job);
    }
    bail!("The upscaler stopped unexpectedly.")
}

/// A worker that was killed in a test by a cancel leaves the mark of the test
/// behind, which would count as a crash of the driver.
fn forget_test(state: &State) {
    if let State::Testing { key, .. } = state {
        crate::tuning::cancelled(key);
    }
}

/// What `--graphics` prints, made in a worker that may crash in a driver. A
/// crash during a test is recorded, and the test goes on with the next setting.
pub fn graphics(job: &Job) -> String {
    graphics_with(&Program::this(), job)
}

fn graphics_with(program: &Program, job: &Job) -> String {
    let mut announced = false;
    for _ in 0..MAX_GRAPHICS_STARTS {
        let mut text = String::new();
        let command = program.command(&["--graphics-worker".as_ref()]);
        let ended = run_child(job, command, |line| match line {
            Line::State(State::Testing { .. }) if !announced => {
                announced = true;
                eprintln!("Testing the graphics card…");
            }
            Line::Text(line) => {
                text.push_str(line);
                text.push('\n');
            }
            _ => {}
        });
        let Ok(ended) = ended else {
            break;
        };
        if job.is_cancelled() {
            forget_test(&ended.state);
            return text;
        }
        if ended.status.success() {
            return text;
        }
        match ended.state {
            State::Testing { setting, key } => {
                crate::tuning::crashed(&key, &setting, true);
            }
            _ => break,
        }
    }
    crate::graphics::report_after_crash()
}

/// `--upscale 2|4 <file>`, to try all of it by hand: makes the file like the
/// wheel does, with the notes and the progress on stderr and the new file on
/// stdout.
#[cfg(debug_assertions)]
pub fn try_upscale(scale: Scale, file: &Path) -> Result<()> {
    let job = Arc::new(Job::default());
    job::cancel_on_termination(&job);
    let extension = crate::convert::upscaled_extension(file);
    let output = crate::convert::reserve_output(file, &extension, Some(scale.suffix()))?;
    let done = Arc::new(AtomicBool::new(false));
    let printer = {
        let (job, done) = (job.clone(), done.clone());
        std::thread::spawn(move || {
            let (mut fraction, mut note) = (-1.0, None);
            while !done.load(Ordering::SeqCst) {
                let (now, noted) = (job.fraction(), job.noted());
                if now != fraction {
                    eprintln!("progress {now:.3}");
                    fraction = now;
                }
                if noted != note {
                    eprintln!("note {}", noted.as_deref().unwrap_or("(none)"));
                    note = noted;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        })
    };
    let result = crate::convert::upscale_file(file, &output, scale, &job);
    done.store(true, Ordering::SeqCst);
    let _ = printer.join();
    result.map_err(|err| anyhow::anyhow!("{err:#}"))?;
    println!("{}", output.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tuning::Store;
    use serde_json::json;
    use std::fs;

    #[test]
    fn lines_are_parsed_and_odd_ones_are_ignored() {
        assert_eq!(parse("progress 0.25"), Some(Line::Progress(0.25)));
        assert_eq!(parse("progress nan"), None);
        assert_eq!(parse("progress"), None);
        assert_eq!(parse("note"), Some(Line::Note(None)));
        assert_eq!(parse("note a b"), Some(Line::Note(Some("a b".into()))));
        assert_eq!(parse("note a\tb"), Some(Line::Note(Some("a\nb".into()))));
        let card = |setting: &str, key: &str| State::Card {
            setting: setting.into(),
            key: key.into(),
        };
        // The key has spaces and bars in it.
        assert_eq!(
            parse("card half 10de:2504|NVIDIA GeForce|x"),
            Some(Line::State(card("half", "10de:2504|NVIDIA GeForce|x")))
        );
        assert_eq!(parse("card"), Some(Line::State(State::Start)));
        assert_eq!(parse("card half"), None);
        assert_eq!(
            parse("testing safe k 1"),
            Some(Line::State(State::Testing {
                setting: "safe".into(),
                key: "k 1".into()
            }))
        );
        assert_eq!(parse("tested"), Some(Line::State(State::Start)));
        assert_eq!(parse("error no room"), Some(Line::Error("no room".into())));
        assert_eq!(
            parse("text  indented"),
            Some(Line::Text(" indented".into()))
        );
        for odd in ["", "hello", "Progress 1", "[ncnn] warning"] {
            assert_eq!(parse(odd), None, "{odd}");
        }
    }

    #[test]
    fn the_driver_is_named_by_the_vendor_of_the_key() {
        assert_eq!(driver_name(Some("10de:2504|x")), "NVIDIA");
        assert_eq!(driver_name(Some("1002:744c|x")), "AMD");
        assert_eq!(driver_name(Some("8086:46a6|x")), "Intel");
        assert_eq!(driver_name(Some("1234:0001|x")), "Graphics");
        assert_eq!(driver_name(Some("zz")), "Graphics");
        assert_eq!(driver_name(None), "Graphics");
    }

    /// A scratch folder with a script that plays the worker. `body` is shell
    /// code; `$1` is `--upscale-worker`, `$2` the mode, `$5` the output and
    /// `$count` how many workers were started before, counted in a file.
    struct Fake {
        dir: PathBuf,
        program: Program,
    }

    impl Fake {
        fn new(name: &str, body: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("worker-test-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            let script = dir.join("worker.sh");
            let text = format!(
                "count=$(cat '{dir}/count' 2>/dev/null || echo 0); count=$((count+1)); \
                 echo $count > '{dir}/count'; echo \"$2\" >> '{dir}/modes'\n{body}\n",
                dir = dir.display()
            );
            fs::write(&script, text).unwrap();
            Self {
                program: Program::script(&script),
                dir,
            }
        }

        fn modes(&self) -> Vec<String> {
            fs::read_to_string(self.dir.join("modes"))
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect()
        }

        /// Runs the parent side with a job, and returns what the job showed.
        fn upscale(&self, job: &Job) -> Result<()> {
            self.upscale_recording(job, &crate::tuning::crashed)
        }

        fn upscale_recording(&self, job: &Job, record: Record<'_>) -> Result<()> {
            let output = self.dir.join("out.png");
            fs::write(&output, b"").unwrap();
            upscale_with(
                &self.program,
                &self.dir.join("in.png"),
                &output,
                Scale::Two,
                job,
                record,
            )
        }
    }

    impl Drop for Fake {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn a_worker_that_is_done_reports_progress_and_notes() {
        let fake = Fake::new(
            "done",
            "echo 'progress 0.5'; echo 'note First time'; echo garbage; echo 'progress 0.7'; exit 0",
        );
        let job = Job::default();
        fake.upscale(&job).unwrap();
        assert_eq!(job.fraction(), 1.0);
        assert_eq!(job.noted().as_deref(), Some("First time"));
        assert_eq!(fake.modes(), ["auto"]);
    }

    #[test]
    fn a_plain_error_is_not_tried_again() {
        let fake = Fake::new("error", "echo 'error The disk is full.'; exit 1");
        let err = fake.upscale(&Job::default()).unwrap_err();
        assert_eq!(err.to_string(), "The disk is full.");
        assert_eq!(fake.modes(), ["auto"]);
    }

    #[test]
    fn a_crash_while_working_on_a_card_is_tried_again_and_then_on_the_processor() {
        let fake = Fake::new(
            "card",
            r#"if [ "$2" = processor ]; then echo 'progress 0.3'; exit 0; fi
echo 'card half 10de:2504|NVIDIA'; echo 'progress 0.6'; echo 'note worker note'
echo partial > "$5"; kill -KILL $$"#,
        );
        let job = Job::default();
        fake.upscale(&job).unwrap();
        // Crash, again, crash, and then the processor.
        assert_eq!(fake.modes(), ["auto", "auto", "processor"]);
        assert_eq!(
            job.noted().as_deref(),
            Some("This will be slow: using the processor\nNVIDIA driver crashed")
        );
        // The progress started again from 0 and the processor finished.
        assert_eq!(job.fraction(), 1.0);
        // What the crashed worker wrote is gone.
        assert_eq!(fs::read(fake.dir.join("out.png")).unwrap(), b"");
    }

    #[test]
    fn the_newer_note_of_the_worker_wins_over_the_parent() {
        let fake = Fake::new(
            "notes",
            r#"if [ "$2" = processor ]; then echo 'note worker note'; sleep 0.3; exit 0; fi
echo 'card half 10de:2504|NVIDIA'; kill -KILL $$"#,
        );
        let job = Job::default();
        fake.upscale(&job).unwrap();
        assert_eq!(job.noted().as_deref(), Some("worker note"));
    }

    #[test]
    fn a_crash_while_testing_tries_the_next_setting_in_auto_mode() {
        let fake = Fake::new(
            "testing",
            r#"if [ "$count" -lt 3 ]; then echo 'testing matrix 1002:744c|AMD'; kill -KILL $$; fi
exit 0"#,
        );
        let job = Job::default();
        fake.upscale(&job).unwrap();
        assert_eq!(fake.modes(), ["auto", "auto", "auto"]);
        assert_eq!(
            job.noted().as_deref(),
            Some("AMD driver crashed: trying again")
        );
    }

    #[test]
    fn a_crash_before_the_card_is_used_goes_to_the_processor_at_once() {
        let fake = Fake::new(
            "start",
            r#"if [ "$2" = processor ]; then exit 0; fi; kill -KILL $$"#,
        );
        let job = Job::default();
        fake.upscale(&job).unwrap();
        assert_eq!(fake.modes(), ["auto", "processor"]);
        assert_eq!(
            job.noted().as_deref(),
            Some("This will be slow: using the processor\nGraphics driver crashed")
        );
    }

    #[test]
    fn an_exit_without_a_message_is_a_crash_and_the_processor_may_fail_too() {
        let fake = Fake::new("silent", "exit 3");
        let err = fake.upscale(&Job::default()).unwrap_err();
        assert_eq!(err.to_string(), "The upscaler stopped unexpectedly.");
        assert_eq!(fake.modes(), ["auto", "processor"]);
    }

    #[test]
    fn at_most_six_workers_are_started_and_the_last_is_on_the_processor() {
        // Always tested, so that the next try is on the card again.
        let fake = Fake::new(
            "limit",
            r#"if [ "$2" = processor ]; then kill -KILL $$; fi
echo 'testing safe 10de:2504|x'; kill -KILL $$"#,
        );
        let err = fake.upscale(&Job::default()).unwrap_err();
        assert_eq!(err.to_string(), "The upscaler stopped unexpectedly.");
        assert_eq!(
            fake.modes(),
            ["auto", "auto", "auto", "auto", "auto", "processor"]
        );
    }

    #[test]
    fn a_cancel_stops_the_worker_and_what_it_started_and_leaves_no_file() {
        let fake = Fake::new(
            "cancel",
            r#"sleep 30 & echo $! > "$(dirname "$0")/child"; echo 'progress 0.2'; wait"#,
        );
        let job = Arc::new(Job::default());
        let canceller = job.clone();
        let dir = fake.dir.clone();
        let handle = std::thread::spawn(move || {
            // Until the worker has started its child.
            while !dir.join("child").exists() {
                std::thread::sleep(Duration::from_millis(20));
            }
            std::thread::sleep(Duration::from_millis(100));
            canceller.cancel();
        });
        let start = Instant::now();
        // Through `with_output`, which removes the file.
        let output = fake.dir.join("out.png");
        fs::write(&output, b"").unwrap();
        let result = crate::convert::with_output(
            &fake.dir.join("in.png"),
            &output,
            &job,
            |input, output| {
                upscale_with(
                    &fake.program,
                    input,
                    output,
                    Scale::Two,
                    &job,
                    &crate::tuning::crashed,
                )
            },
        );
        handle.join().unwrap();
        assert_eq!(result.unwrap_err().to_string(), "Cancelled");
        assert!(start.elapsed().as_secs() < 10);
        assert!(!output.exists());
        let child: i32 = fs::read_to_string(fake.dir.join("child"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let gone = (0..100).any(|_| {
            let gone = nix::sys::signal::kill(nix::unistd::Pid::from_raw(child), None)
                == Err(nix::errno::Errno::ESRCH);
            if !gone {
                std::thread::sleep(Duration::from_millis(40));
            }
            gone
        });
        assert!(gone, "the program of the worker survived");
        assert_eq!(fake.modes(), ["auto"]);
    }

    #[test]
    fn paths_that_are_not_utf8_reach_the_worker() {
        use std::os::unix::ffi::OsStringExt;
        let fake = Fake::new("bytes", r#"test -f "$4" && test -f "$5""#);
        let name = OsString::from_vec(b"in-\xff\xfe.png".to_vec());
        let input = fake.dir.join(name);
        fs::write(&input, b"x").unwrap();
        let output = fake.dir.join(OsString::from_vec(b"out-\xff.png".to_vec()));
        fs::write(&output, b"").unwrap();
        upscale_with(
            &fake.program,
            &input,
            &output,
            Scale::Four,
            &Job::default(),
            &crate::tuning::crashed,
        )
        .unwrap();
        assert_eq!(fake.modes(), ["auto"]);
    }

    #[test]
    fn a_worker_that_cannot_start_is_an_error() {
        let program = Program {
            path: "/nonexistent/worker".into(),
            args: Vec::new(),
        };
        let err = upscale_with(
            &program,
            Path::new("/x/in.png"),
            Path::new("/x/out.png"),
            Scale::Two,
            &Job::default(),
            &crate::tuning::crashed,
        )
        .unwrap_err();
        assert!(err.to_string().contains("Could not start"), "{err}");
    }

    #[test]
    fn the_graphics_report_survives_a_crash_in_a_test() {
        let fake = Fake::new(
            "graphics",
            r#"if [ "$count" -lt 2 ]; then echo 'testing half 10de:2504|x'; kill -KILL $$; fi
echo 'text Graphics cards'; echo 'text  none found'"#,
        );
        let text = graphics_with(&fake.program, &Job::default());
        assert_eq!(text, "Graphics cards\n none found\n");
        assert_eq!(fake.modes().len(), 2);
    }

    #[test]
    fn a_crash_while_starting_gives_a_report_without_vulkan() {
        let fake = Fake::new("graphics-start", "kill -KILL $$");
        let text = graphics_with(&fake.program, &Job::default());
        assert!(text.contains("crashed while starting"), "{text}");
        assert_eq!(fake.modes().len(), 1);
    }

    #[test]
    fn a_report_that_keeps_crashing_in_tests_ends_after_six_starts() {
        let fake = Fake::new(
            "graphics-loop",
            "echo 'testing half 10de:2504|x'; kill -KILL $$",
        );
        let text = graphics_with(&fake.program, &Job::default());
        assert!(text.contains("crashed while starting"), "{text}");
        assert_eq!(fake.modes().len(), MAX_GRAPHICS_STARTS);
    }

    #[test]
    fn a_watch_is_withdrawn_when_it_is_dropped() {
        // Not in a worker: nothing is watched, so nothing can abort a test.
        let watch = watch(Limit::Run);
        assert!(watch.0.is_none());
        let before = DEADLINES.lock().unwrap().len();
        drop(watch);
        assert_eq!(DEADLINES.lock().unwrap().len(), before);
    }

    #[test]
    fn a_thread_that_tunes_has_a_scope() {
        assert_eq!(TESTING.with(|depth| depth.get()), 0);
        let scope = tuning_scope();
        assert_eq!(TESTING.with(|depth| depth.get()), 1);
        drop(scope);
        assert_eq!(TESTING.with(|depth| depth.get()), 0);
    }

    #[test]
    fn the_end_of_the_work_does_not_wait_for_the_next_tick() {
        // With an hour between two looks, only the wake-up can end this.
        let job = Arc::new(Job::default());
        let result = pump_progress(&job, Duration::from_secs(3600), || 7);
        assert_eq!(result, 7);
    }

    /// What a command sets in the environment of its child.
    fn env_of(command: &Command, name: &str) -> Option<Option<OsString>> {
        command
            .get_envs()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| value.map(OsStr::to_owned))
    }

    #[test]
    fn a_worker_loads_no_implicit_vulkan_layers_unless_the_user_says_so() {
        let program = Program::this();
        let layers = |set, engine| {
            let command = program.command_with(&[], set, false, engine);
            env_of(&command, "VK_LOADER_LAYERS_DISABLE")
        };
        assert_eq!(layers(false, false), Some(Some("~implicit~".into())));
        // The user's own setting reaches it as it is, from the environment.
        assert_eq!(layers(true, false), None);
        // Independent of the other variable.
        assert_eq!(layers(false, true), Some(Some("~implicit~".into())));
    }

    #[test]
    fn the_drivers_disk_cache_is_off_while_the_engine_works() {
        let program = Program::this();
        let cache = |layers_set, cache_set, engine| {
            let command = program.command_with(&[], layers_set, cache_set, engine);
            env_of(&command, "__GL_SHADER_DISK_CACHE")
        };
        // The engine is in use and the user has said nothing.
        assert_eq!(cache(false, false, true), Some(Some("0".into())));
        // The user has set it, to anything: not touched.
        assert_eq!(cache(false, true, true), None);
        // The engine is not in use (the first use, or ncnn's way): not touched.
        assert_eq!(cache(false, false, false), None);
        // Independent of the layers.
        assert_eq!(cache(true, false, true), Some(Some("0".into())));
        assert_eq!(cache(true, true, false), None);
    }

    /// The engine crashes twice at work: `crashes` says how often the file knows
    /// of it already, and what the script does then.
    fn engine_crashes(name: &str, after: &str, killed: bool) -> (Fake, Store, Result<()>, Job) {
        // SIGTERM counts as a crash as well, and leaves no core dump.
        let kill = if killed { "-KILL" } else { "-TERM" };
        let fake = Fake::new(
            name,
            &format!(
                r#"if [ "$2" = processor ]; then exit 0; fi
if [ "$count" -le 2 ]; then echo 'card engine 10de:2504|NVIDIA'; kill {kill} $$; fi
{after}"#
            ),
        );
        let store = Store::at(fake.dir.join("graphics.json"));
        let job = Job::default();
        let result = fake.upscale_recording(&job, &|key, name, certain| {
            crate::tuning::crashed_in(&store, key, name, certain)
        });
        (fake, store, result, job)
    }

    #[test]
    fn when_the_engine_is_given_up_ncnn_gets_its_chances_in_the_same_job() {
        // (a) Two crashes, then a way of ncnn that works.
        let (fake, _, result, job) = engine_crashes(
            "engine-a",
            "echo 'card matrix 10de:2504|NVIDIA'; echo 'progress 1'; exit 0",
            false,
        );
        result.unwrap();
        assert_eq!(fake.modes(), ["auto", "auto", "auto"]);
        assert!(!job.noted().unwrap_or_default().contains("slow"));
        // (b) The way of ncnn crashes twice as well: then the processor.
        let (fake, _, result, job) = engine_crashes(
            "engine-b",
            "echo 'card matrix 10de:2504|NVIDIA'; kill -TERM $$",
            false,
        );
        result.unwrap();
        assert_eq!(fake.modes(), ["auto", "auto", "auto", "auto", "processor"]);
        assert!(job.noted().unwrap().contains("slow"));
    }

    #[test]
    fn a_kill_from_outside_gives_nothing_up_and_neither_does_a_file_that_cannot_be_written() {
        // (c) SIGKILL: the processor after two, as before.
        let (fake, store, result, _) = engine_crashes("engine-c", "exit 0", true);
        result.unwrap();
        assert_eq!(fake.modes(), ["auto", "auto", "processor"]);
        assert_eq!(store.crash_count("10de:2504|NVIDIA", "engine"), 0);
        // (d) Nothing can be recorded: the same.
        let fake = Fake::new(
            "engine-d",
            r#"if [ "$2" = processor ]; then exit 0; fi
echo 'card engine 10de:2504|NVIDIA'; kill -TERM $$"#,
        );
        let nowhere = Store::none();
        fake.upscale_recording(&Job::default(), &|key, name, certain| {
            crate::tuning::crashed_in(&nowhere, key, name, certain)
        })
        .unwrap();
        assert_eq!(fake.modes(), ["auto", "auto", "processor"]);
    }

    #[test]
    fn a_crash_of_the_engine_in_an_earlier_job_counts_and_ncnn_comes_at_once() {
        // (e) Once before (in the file), once now.
        let fake = Fake::new(
            "engine-e",
            r#"if [ "$count" -le 1 ]; then echo 'card engine 10de:2504|NVIDIA'; kill -TERM $$; fi
echo 'card matrix 10de:2504|NVIDIA'; exit 0"#,
        );
        let store = Store::at(fake.dir.join("graphics.json"));
        fs::write(
            fake.dir.join("graphics.json"),
            json!({"10de:2504|NVIDIA": {"crashes": {"engine": 1}}}).to_string(),
        )
        .unwrap();
        fake.upscale_recording(&Job::default(), &|key, name, certain| {
            crate::tuning::crashed_in(&store, key, name, certain)
        })
        .unwrap();
        assert_eq!(fake.modes(), ["auto", "auto"]);
        assert_eq!(store.crash_count("10de:2504|NVIDIA", "engine"), 2);
    }
}
