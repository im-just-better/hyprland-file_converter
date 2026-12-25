//! A conversion or download running on a worker thread.

use std::io::{self, BufRead, BufReader, ErrorKind, Read};
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, Once, Weak};
use std::time::Instant;

use nix::errno::Errno;
use nix::sys::signal::{Signal, kill, killpg};
use nix::sys::wait::{Id, WaitPidFlag, waitid};
use nix::unistd::Pid;

/// Set only in the upscaling worker. Its programs then stay in the worker's own
/// process group, so that the parent, which leads that group, can stop them all.
static IN_GROUP: AtomicBool = AtomicBool::new(false);

/// Makes programs started from now on share the process group of this process,
/// and makes `cancel` signal them one by one.
pub fn stay_in_group() {
    IN_GROUP.store(true, Ordering::SeqCst);
}

/// Stops `pid`, and its group when it leads one.
fn stop(pid: Pid) {
    if IN_GROUP.load(Ordering::SeqCst) {
        let _ = kill(pid, Signal::SIGKILL);
    } else {
        let _ = killpg(pid, Signal::SIGKILL);
    }
}

/// Shared between the wheel and the worker: progress one way, cancellation the
/// other.
#[derive(Default)]
pub struct Job {
    thousandths: AtomicU32,
    cancelled: AtomicBool,
    /// The running programs, which lead their own process groups. A pid is
    /// here only while its program has not been reaped, so it cannot belong to
    /// another.
    children: Mutex<Vec<Pid>>,
    /// A line for the user about something that is not right, such as a slow
    /// graphics card.
    note: Mutex<Option<String>>,
    /// When the present try began, after `restart`.
    attempt: Mutex<Option<Instant>>,
}

impl Job {
    /// Sets the note, or clears it with `None`.
    pub fn note(&self, note: Option<String>) {
        *self.note.lock().unwrap_or_else(|err| err.into_inner()) = note;
    }

    pub fn noted(&self) -> Option<String> {
        self.note
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }

    /// Never moves backwards: yt-dlp restarts at zero for the audio track.
    pub fn report(&self, fraction: f32) {
        let value = (fraction.clamp(0.0, 1.0) * 1000.0) as u32;
        self.thousandths.fetch_max(value, Ordering::Relaxed);
    }

    pub fn fraction(&self) -> f32 {
        self.thousandths.load(Ordering::Relaxed) as f32 / 1000.0
    }

    /// Starts the progress again from 0, for work that is done again from the
    /// beginning.
    pub fn restart(&self) {
        *self.attempt.lock().unwrap_or_else(|err| err.into_inner()) = Some(Instant::now());
        self.thousandths.store(0, Ordering::Relaxed);
    }

    /// Seconds since `started`, or since the latest `restart` if that was later:
    /// what the time left is estimated from.
    pub fn elapsed_since(&self, started: Instant) -> f32 {
        let attempt = *self.attempt.lock().unwrap_or_else(|err| err.into_inner());
        attempt
            .map_or(started, |at| at.max(started))
            .elapsed()
            .as_secs_f32()
    }

    /// Stops the running program and everything it started at once.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        for pid in self.children.lock().unwrap().iter() {
            stop(*pid);
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    /// Runs a program and reports the progress that `parse` finds in its output
    /// lines. Stops the program when the job is cancelled. The inner error is
    /// what the program wrote to stderr.
    pub fn run(
        &self,
        command: &mut Command,
        parse: impl Fn(&str) -> Option<f32>,
    ) -> io::Result<Result<(), String>> {
        let result = self.stream(command, |output| {
            for line in output.split(b'\n').map_while(Result::ok) {
                if self.is_cancelled() {
                    break;
                }
                if let Some(fraction) = parse(&String::from_utf8_lossy(&line)) {
                    // Finished only when the program has exited.
                    self.report(fraction.min(0.99));
                }
            }
        })?;
        if result.is_ok() {
            self.report(1.0);
        }
        Ok(result)
    }

    /// Runs a program and hands its output to `read`, which should return early
    /// when the job is cancelled. The program is stopped in that case.
    pub fn stream<T>(
        &self,
        command: &mut Command,
        read: impl FnOnce(BufReader<ChildStdout>) -> T,
    ) -> io::Result<Result<T, String>> {
        let mut running = self.spawn(command, Stdio::null(), Stdio::piped())?;
        let value = match running.take_stdout() {
            Some(stdout) => Some(read(BufReader::with_capacity(1 << 16, stdout))),
            None => {
                running.kill();
                None
            }
        };
        if self.is_cancelled() {
            running.kill();
        }
        let result = running.finish()?;
        let value = value.ok_or(ErrorKind::BrokenPipe)?;
        Ok(result.map(|()| value))
    }

    /// Starts a program that leads its own process group, with its error output
    /// read on a thread of its own so that a full pipe cannot block it. Several
    /// can run at once, and `cancel` stops them all.
    pub fn spawn(
        &self,
        command: &mut Command,
        stdin: Stdio,
        stdout: Stdio,
    ) -> io::Result<Running<'_>> {
        self.spawn_in(command, stdin, stdout, !IN_GROUP.load(Ordering::SeqCst))
    }

    fn spawn_in(
        &self,
        command: &mut Command,
        stdin: Stdio,
        stdout: Stdio,
        own_group: bool,
    ) -> io::Result<Running<'_>> {
        command.stdin(stdin).stdout(stdout).stderr(Stdio::piped());
        if own_group {
            command.process_group(0);
        }
        let mut child = command.spawn()?;
        let pid = Pid::from_raw(child.id() as i32);
        self.children.lock().unwrap().push(pid);
        // `cancel` may have run before the pid was stored.
        if self.is_cancelled() {
            stop(pid);
        }
        let stderr = child.stderr.take();
        let errors = std::thread::spawn(move || {
            let mut text = Vec::new();
            if let Some(mut stderr) = stderr {
                let _ = stderr.read_to_end(&mut text);
            }
            String::from_utf8_lossy(&text).into_owned()
        });
        Ok(Running {
            job: self,
            child,
            pid,
            errors,
        })
    }

    /// Waits for the program to exit, forgets its pid, and only then collects
    /// it: a pid that was collected could be reused and `cancel` would kill a
    /// stranger. The lock is never held while waiting. With `sweep` whatever is
    /// left of its group is killed first, while the pid is still ours.
    fn reap(&self, pid: Pid, child: &mut Child, sweep: bool) -> io::Result<ExitStatus> {
        let exited = loop {
            match waitid(Id::Pid(pid), WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT) {
                Err(Errno::EINTR) => {}
                other => break other,
            }
        };
        if sweep && !IN_GROUP.load(Ordering::SeqCst) {
            let _ = killpg(pid, Signal::SIGKILL);
        }
        self.children.lock().unwrap().retain(|other| *other != pid);
        let status = child.wait()?;
        exited.map_err(io::Error::from)?;
        Ok(status)
    }
}

/// A program started by `Job::spawn`.
pub struct Running<'a> {
    job: &'a Job,
    child: Child,
    pid: Pid,
    errors: std::thread::JoinHandle<String>,
}

impl Running<'_> {
    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout.take()
    }

    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.child.stdin.take()
    }

    /// Stops the program and what it started, unless it was collected already.
    /// Can be called from any thread.
    pub fn kill(&self) {
        let children = self.job.children.lock().unwrap();
        if children.contains(&self.pid) {
            stop(self.pid);
        }
    }

    /// Waits for the exit. The inner error is what the program wrote to stderr.
    pub fn finish(self) -> io::Result<Result<(), String>> {
        let (status, errors) = self.finish_status(false)?;
        Ok(if status.success() {
            Ok(())
        } else {
            Err(errors)
        })
    }

    /// Like `finish`, but gives the exit status (a signal says that the program
    /// crashed) and the error output. With `sweep` everything that the program
    /// left running in its group is killed once it has exited.
    pub fn finish_status(mut self, sweep: bool) -> io::Result<(ExitStatus, String)> {
        let status = self.job.reap(self.pid, &mut self.child, sweep);
        let errors = self.errors.join().unwrap_or_default();
        Ok((status?, errors))
    }
}

/// The write ends of the pipes that the signal handlers use, one for each
/// handler. -1 before.
static SIGNAL_PIPE: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);
static URGENT_PIPE: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

extern "C" fn handle_termination(_: i32) {
    poke(&SIGNAL_PIPE);
}

extern "C" fn handle_urgent(_: i32) {
    poke(&URGENT_PIPE);
}

fn poke(pipe: &std::sync::atomic::AtomicI32) {
    use std::os::fd::BorrowedFd;
    let fd = pipe.load(Ordering::Relaxed);
    if fd >= 0 {
        // Writing is one of the few things that a signal handler may do.
        // SAFETY: the pipe is never closed.
        let _ = nix::unistd::write(unsafe { BorrowedFd::borrow_raw(fd) }, b"x");
    }
}

/// Brings everything that is loaded from the AppImage into memory. A logout ends
/// the process that serves the AppImage together with this one, and code that was
/// not read before would then end the cleanup with SIGBUS.
pub fn keep_program_in_memory() {
    let Some(dir) = std::env::var_os("APPDIR").and_then(|dir| dir.into_string().ok()) else {
        return;
    };
    let maps = std::fs::read_to_string("/proc/self/maps").unwrap_or_default();
    for (start, length) in readable_mappings(&maps, &dir) {
        // SAFETY: it only reads pages ahead. A range that is gone by now, or a
        // kernel before 5.14, gives an error and changes nothing.
        unsafe {
            nix::libc::madvise(
                std::ptr::with_exposed_provenance_mut(start),
                length,
                nix::libc::MADV_POPULATE_READ,
            )
        };
    }
}

/// Start and length of the readable parts of `/proc/self/maps` whose file is in
/// `dir`.
fn readable_mappings<'a>(maps: &'a str, dir: &'a str) -> impl Iterator<Item = (usize, usize)> + 'a {
    maps.lines().filter_map(move |line| {
        let path = &line[line.find('/')?..];
        path.strip_prefix(dir)?.strip_prefix('/')?;
        let (range, rest) = line.split_once(' ')?;
        rest.starts_with('r').then_some(())?;
        let (start, end) = range.split_once('-')?;
        let start = usize::from_str_radix(start, 16).ok()?;
        let end = usize::from_str_radix(end, 16).ok()?;
        Some((start, end.checked_sub(start)?))
    })
}

/// Runs `act` on a thread of its own when the program is told to end, at logout
/// or by `kill`. The default action no longer happens, so `act` has to end the
/// program or make it end. Call it only once.
pub fn on_termination(act: impl Fn() + Send + 'static) {
    let signals = [Signal::SIGTERM, Signal::SIGHUP, Signal::SIGINT];
    forward_signals(&SIGNAL_PIPE, handle_termination, &signals, true, act);
}

/// Runs `act` on a thread of its own for every SIGURG, which the Hyprland
/// config sends when the mouse is clicked. Its default action is to do
/// nothing, so a program that never asks for it is not harmed. Call it only once.
pub fn on_urgent(act: impl Fn() + Send + 'static) {
    forward_signals(&URGENT_PIPE, handle_urgent, &[Signal::SIGURG], false, act);
}

/// A handler can do almost nothing, so it writes a byte to a pipe, and a thread
/// that reads the pipe runs `act` for each byte.
fn forward_signals(
    pipe: &'static std::sync::atomic::AtomicI32,
    handler: extern "C" fn(i32),
    signals: &[Signal],
    in_memory: bool,
    act: impl Fn() + Send + 'static,
) {
    use nix::fcntl::OFlag;
    use nix::sys::signal::{SigHandler, signal};
    // Not inherited, so the programs that jobs start do not keep it open.
    let Ok((read, write)) = nix::unistd::pipe2(OFlag::O_CLOEXEC) else {
        return;
    };
    pipe.store(
        std::os::fd::IntoRawFd::into_raw_fd(write),
        Ordering::Relaxed,
    );
    std::thread::spawn(move || {
        if in_memory {
            keep_program_in_memory();
        }
        let mut read = std::fs::File::from(read);
        let mut byte = [0];
        while read.read(&mut byte).is_ok_and(|count| count == 1) {
            act();
        }
    });
    for signal_number in signals {
        // SAFETY: the handler only writes to a pipe.
        let _ = unsafe { signal(*signal_number, SigHandler::Handler(handler)) };
    }
}

/// The job that a termination signal cancels: the latest one started.
static CURRENT: Mutex<Weak<Job>> = Mutex::new(Weak::new());

/// Cancels `job` when the program is told to end, so that the programs it
/// started are stopped and the unfinished file is removed by the usual cleanup,
/// instead of being left behind half written. The program then ends by itself,
/// as the job does. Can be called for every new job.
pub fn cancel_on_termination(job: &Arc<Job>) {
    static INSTALLED: Once = Once::new();
    *CURRENT.lock().unwrap() = Arc::downgrade(job);
    INSTALLED.call_once(|| {
        on_termination(|| {
            // Nothing to clean up without a job.
            if !cancel_latest(&CURRENT) {
                std::process::exit(143);
            }
        })
    });
}

/// Cancels the job in `current`. False when there is none any more.
fn cancel_latest(current: &Mutex<Weak<Job>>) -> bool {
    let job = current.lock().unwrap().upgrade();
    job.inspect(|job| job.cancel()).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        command
    }

    #[test]
    fn sigurg_runs_the_action_and_does_not_end_the_program() {
        let (sender, received) = std::sync::mpsc::channel();
        on_urgent(move || {
            let _ = sender.send(());
        });
        nix::sys::signal::raise(Signal::SIGURG).unwrap();
        received
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the action ran");
    }

    #[test]
    fn a_note_is_kept_until_it_is_replaced_or_cleared() {
        let job = Job::default();
        assert_eq!(job.noted(), None);
        job.note(Some("slow".into()));
        assert_eq!(job.noted().as_deref(), Some("slow"));
        job.note(Some("slower".into()));
        assert_eq!(job.noted().as_deref(), Some("slower"));
        job.note(None);
        assert_eq!(job.noted(), None);
    }

    #[test]
    fn reports_progress_and_errors() {
        let job = Job::default();
        let parse = |line: &str| line.parse().ok();
        let result = job.run(
            &mut shell("echo 0.5; echo 0.2; echo oops >&2; exit 1"),
            parse,
        );
        assert_eq!(result.unwrap(), Err("oops\n".into()));
        assert_eq!(job.fraction(), 0.5);
        assert_eq!(job.run(&mut shell("exit 0"), parse).unwrap(), Ok(()));
        assert_eq!(job.fraction(), 1.0);
    }

    #[test]
    fn cancelling_stops_the_program() {
        let job = Job::default();
        job.cancel();
        let start = std::time::Instant::now();
        let result = job.run(&mut shell("echo 0.1; exec sleep 20"), |_| None);
        assert!(result.unwrap().is_err());
        assert!(start.elapsed().as_secs() < 5);
    }

    #[test]
    fn cancelling_stops_a_silent_program_and_its_children() {
        let pid_file = std::env::temp_dir().join(format!("job-test-{}", std::process::id()));
        let script = format!("sleep 20 & echo $! > {}; sleep 20", pid_file.display());
        let job = std::sync::Arc::new(Job::default());
        let canceller = job.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(100));
            canceller.cancel();
        });
        let start = std::time::Instant::now();
        let result = job.run(&mut shell(&script), |_| None);
        assert!(result.unwrap().is_err());
        assert!(start.elapsed().as_secs() < 2);
        handle.join().unwrap();

        let grandchild = Pid::from_raw(
            std::fs::read_to_string(&pid_file)
                .unwrap()
                .trim()
                .parse()
                .unwrap(),
        );
        let _ = std::fs::remove_file(&pid_file);
        let gone = (0..50).any(|_| {
            let gone = nix::sys::signal::kill(grandchild, None) == Err(Errno::ESRCH);
            if !gone {
                std::thread::sleep(std::time::Duration::from_millis(40));
            }
            gone
        });
        assert!(gone, "the background program survived");
    }

    #[test]
    fn cancelling_stops_every_program_that_runs() {
        let job = std::sync::Arc::new(Job::default());
        let started = std::time::Instant::now();
        let canceller = job.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            canceller.cancel();
        });
        let mut first = job.spawn(&mut shell("exec sleep 20"), Stdio::null(), Stdio::null());
        let second = job.spawn(&mut shell("exec sleep 20"), Stdio::piped(), Stdio::null());
        let (first, second) = (first.as_mut().unwrap(), second.unwrap());
        assert!(second.finish().unwrap().is_err());
        // The second one is collected; the first is still there to collect.
        assert!(started.elapsed().as_secs() < 5);
        first.kill();
        handle.join().unwrap();
    }

    #[test]
    fn progress_can_start_again_and_the_time_counts_from_the_latest_start() {
        let job = Job::default();
        job.report(0.6);
        job.report(0.2);
        assert_eq!(job.fraction(), 0.6);
        let long_ago = Instant::now() - std::time::Duration::from_secs(100);
        assert!(job.elapsed_since(long_ago) >= 100.0);
        job.restart();
        assert_eq!(job.fraction(), 0.0);
        assert!(job.elapsed_since(long_ago) < 50.0);
        job.report(0.3);
        assert_eq!(job.fraction(), 0.3);
        // A start later than the restart is the one that counts.
        assert!(job.elapsed_since(Instant::now() + std::time::Duration::from_secs(5)) == 0.0);
    }

    #[test]
    fn the_exit_status_tells_a_crash_and_a_sweep_kills_what_is_left() {
        use std::os::unix::process::ExitStatusExt;
        let job = Job::default();
        let running = job
            .spawn(&mut shell("kill -KILL $$"), Stdio::null(), Stdio::null())
            .unwrap();
        let (status, _) = running.finish_status(false).unwrap();
        assert_eq!(status.signal(), Some(9));

        // The program is gone, but left a program of its own behind.
        let pid_file = std::env::temp_dir().join(format!("job-sweep-{}", std::process::id()));
        let script = format!("sleep 20 & echo $! > {}; exit 3", pid_file.display());
        let running = job
            .spawn(&mut shell(&script), Stdio::null(), Stdio::null())
            .unwrap();
        let (status, _) = running.finish_status(true).unwrap();
        assert_eq!(status.code(), Some(3));
        let left = Pid::from_raw(
            std::fs::read_to_string(&pid_file)
                .unwrap()
                .trim()
                .parse()
                .unwrap(),
        );
        let _ = std::fs::remove_file(&pid_file);
        let gone = (0..50).any(|_| {
            let gone = kill(left, None) == Err(Errno::ESRCH);
            if !gone {
                std::thread::sleep(std::time::Duration::from_millis(40));
            }
            gone
        });
        assert!(gone, "the program that was left behind survived");
    }

    #[test]
    fn a_program_can_stay_in_the_group_of_its_parent() {
        use nix::unistd::getpgid;
        let job = Job::default();
        let stays = job
            .spawn_in(
                &mut shell("exec sleep 20"),
                Stdio::null(),
                Stdio::null(),
                false,
            )
            .unwrap();
        let leads = job
            .spawn_in(
                &mut shell("exec sleep 20"),
                Stdio::null(),
                Stdio::null(),
                true,
            )
            .unwrap();
        let group = |running: &Running<'_>| getpgid(Some(running.pid)).unwrap();
        assert_eq!(group(&stays), getpgid(None).unwrap());
        assert_eq!(group(&leads), leads.pid);
        // Signalled by pid, as `stop` does in a worker: not the test's own group.
        let _ = kill(stays.pid, Signal::SIGKILL);
        leads.kill();
        assert!(stays.finish().unwrap().is_err());
        assert!(leads.finish().unwrap().is_err());
    }

    #[test]
    fn finds_what_is_loaded_from_the_appimage() {
        let maps = "1000-3000 r-xp 00000000 00:40 2  /tmp/.mount_a/usr/bin/app\n\
                    3000-4000 ---p 00000000 00:40 2  /tmp/.mount_a/usr/bin/app\n\
                    5000-6000 r--p 00000000 00:40 2  /tmp/.mount_ab/usr/bin/app\n\
                    7000-8000 rw-p 00000000 00:00 0  [heap]\n\
                    8000-9000 rw-p 00000000 00:00 0 \n\
                    9000-a000 r--p 00000000 00:40 3  /tmp/.mount_a/usr/lib/b.so\n";
        let found: Vec<_> = readable_mappings(maps, "/tmp/.mount_a").collect();
        assert_eq!(found, [(0x1000, 0x2000), (0x9000, 0x1000)]);
    }

    #[test]
    fn a_termination_cancels_the_current_job() {
        // Neither a signal nor `CURRENT`, which the jobs of other tests share.
        let job = Arc::new(Job::default());
        let current = Mutex::new(Arc::downgrade(&job));
        assert!(cancel_latest(&current));
        assert!(job.is_cancelled());
        drop(job);
        assert!(!cancel_latest(&current));
    }
}
