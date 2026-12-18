//! A conversion or download running on a worker thread.

use std::io::{self, BufRead, BufReader, ErrorKind, Read};
use std::process::{ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

/// Shared between the wheel and the worker: progress one way, cancellation the
/// other.
#[derive(Default)]
pub struct Job {
    thousandths: AtomicU32,
    cancelled: AtomicBool,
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

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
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
            .spawn()?;

        // Read both pipes at once, or a full one would block the program.
        let stderr = child.stderr.take();
        let errors = std::thread::spawn(move || {
            let mut text = Vec::new();
            if let Some(mut stderr) = stderr {
                let _ = stderr.read_to_end(&mut text);
            }
            String::from_utf8_lossy(&text).into_owned()
        });
        let stdout = child.stdout.take().ok_or(ErrorKind::BrokenPipe)?;
        let value = read(BufReader::with_capacity(1 << 16, stdout));
        if self.is_cancelled() {
            let _ = child.kill();
        }

        let status = child.wait()?;
        let errors = errors.join().unwrap_or_default();
        Ok(if status.success() {
            Ok(value)
        } else {
            Err(errors)
        })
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
}
