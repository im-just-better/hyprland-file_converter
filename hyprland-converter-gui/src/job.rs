//! A conversion or download running on a worker thread.

use std::io::{self, BufRead, BufReader, ErrorKind, Read};
use std::os::unix::process::CommandExt;
use std::process::{ChildStdout, Command, ExitStatus, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use nix::errno::Errno;
use nix::sys::signal::{Signal, killpg};
use nix::sys::wait::{Id, WaitPidFlag, waitid};
use nix::unistd::Pid;

/// Shared between the wheel and the worker: progress one way, cancellation the
/// other.
#[derive(Default)]
pub struct Job {
    thousandths: AtomicU32,
    cancelled: AtomicBool,
    /// The running program, which leads its own process group. Set only while
    /// the program has not been reaped, so the pid cannot belong to another.
    child: Mutex<Option<Pid>>,
}

impl Job {
    /// Never moves backwards: yt-dlp restarts at zero for the audio track.
    pub fn report(&self, fraction: f32) {
        let value = (fraction.clamp(0.0, 1.0) * 1000.0) as u32;
        self.thousandths.fetch_max(value, Ordering::Relaxed);
    }

    pub fn fraction(&self) -> f32 {
        self.thousandths.load(Ordering::Relaxed) as f32 / 1000.0
    }

    /// Stops the running program and everything it started at once.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        if let Some(pid) = *self.child.lock().unwrap() {
            let _ = killpg(pid, Signal::SIGKILL);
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
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()?;
        let pid = Pid::from_raw(child.id() as i32);
        *self.child.lock().unwrap() = Some(pid);
        // `cancel` may have run before the pid was stored.
        if self.is_cancelled() {
            let _ = killpg(pid, Signal::SIGKILL);
        }

        // Read both pipes at once, or a full one would block the program.
        let stderr = child.stderr.take();
        let errors = std::thread::spawn(move || {
            let mut text = Vec::new();
            if let Some(mut stderr) = stderr {
                let _ = stderr.read_to_end(&mut text);
            }
            String::from_utf8_lossy(&text).into_owned()
        });
        let value = match child.stdout.take() {
            Some(stdout) => Some(read(BufReader::with_capacity(1 << 16, stdout))),
            None => {
                let _ = killpg(pid, Signal::SIGKILL);
                None
            }
        };
        if self.is_cancelled() {
            let _ = killpg(pid, Signal::SIGKILL);
        }

        let status = self.reap(pid, &mut child);
        let errors = errors.join().unwrap_or_default();
        let value = value.ok_or(ErrorKind::BrokenPipe)?;
        Ok(if status?.success() {
            Ok(value)
        } else {
            Err(errors)
        })
    }

    /// Waits for the program to exit, forgets its pid, and only then collects
    /// it: a pid that was collected could be reused and `cancel` would kill a
    /// stranger. The lock is never held while waiting.
    fn reap(&self, pid: Pid, child: &mut std::process::Child) -> io::Result<ExitStatus> {
        let exited = loop {
            match waitid(Id::Pid(pid), WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT) {
                Err(Errno::EINTR) => {}
                other => break other,
            }
        };
        *self.child.lock().unwrap() = None;
        let status = child.wait()?;
        exited.map_err(io::Error::from)?;
        Ok(status)
    }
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
}
