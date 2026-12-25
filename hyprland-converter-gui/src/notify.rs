//! Desktop notifications: one-off messages, and the progress of a job that keeps
//! going after its window is closed.

use crate::job::Job;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};
use zbus::blocking::Connection;
use zbus::blocking::connection::Builder;
use zbus::zvariant::Value;

const NAME: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";
/// Notifications are not a progress bar: more often than this is a flicker.
const UPDATE_EVERY: Duration = Duration::from_secs(2);
/// A notification service that hangs must not hold up the job for good. This is
/// what most programs on the bus wait.
const ANSWER_WITHIN: Duration = Duration::from_secs(25);

/// File manager actions have no terminal, so the error also goes to the
/// desktop. Gives up after a second when no notification service answers.
pub fn notify(title: &str, body: &str) {
    let (title, body) = (title.to_owned(), body.to_owned());
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = send(&title, &body);
        let _ = done.send(());
    });
    let _ = finished.recv_timeout(Duration::from_secs(1));
}

fn send(title: &str, body: &str) -> zbus::Result<()> {
    let connection = Connection::session()?;
    call_notify(&connection, 0, title, body, &[], HashMap::new(), -1)?;
    Ok(())
}

fn call_notify(
    connection: &Connection,
    replaces: u32,
    title: &str,
    body: &str,
    actions: &[&str],
    hints: HashMap<&str, Value<'_>>,
    expire: i32,
) -> zbus::Result<u32> {
    let reply = connection.call_method(
        Some(NAME),
        PATH,
        Some(NAME),
        "Notify",
        &(
            "hyprland-converter",
            replaces,
            "hyprland-converter",
            title,
            body,
            actions,
            hints,
            expire,
        ),
    )?;
    reply.body().deserialize()
}

/// A connection on which every call ends `within` this time.
fn connection(bus: zbus::Result<Builder<'_>>, within: Duration) -> Option<Connection> {
    bus.and_then(|bus| bus.method_timeout(within).build()).ok()
}

/// The notification of a job that runs without a window. It shows the progress,
/// has a button that cancels the job, and in the end says how it went. Without
/// a notification service every call does nothing, and the work goes on.
pub struct Notifier {
    connection: Option<Connection>,
    id: Arc<AtomicU32>,
    /// The user swept the notification away: more updates would only bring it
    /// back.
    dismissed: Arc<AtomicBool>,
    shown: Option<(Instant, i32, Option<String>)>,
    interval: Duration,
}

impl Notifier {
    /// Shows the first state, and cancels `job` when the user presses Cancel.
    pub fn start(title: &str, percent: i32, job: Arc<Job>) -> Self {
        let connection = connection(Builder::session(), ANSWER_WITHIN);
        Self::connect(connection, title, percent, job)
    }

    pub(crate) fn connect(
        connection: Option<Connection>,
        title: &str,
        percent: i32,
        job: Arc<Job>,
    ) -> Self {
        let mut notifier = Self {
            connection,
            id: Arc::new(AtomicU32::new(0)),
            dismissed: Arc::new(AtomicBool::new(false)),
            shown: None,
            interval: UPDATE_EVERY,
        };
        notifier.show(title, percent, None);
        if notifier.id.load(Ordering::SeqCst) != 0
            && let Some(connection) = notifier.connection.clone()
        {
            let (id, dismissed) = (notifier.id.clone(), notifier.dismissed.clone());
            std::thread::spawn(move || listen(&connection, &id, &dismissed, &job));
        }
        notifier
    }

    /// The body is the percentage, and under it the note if there is one.
    fn show(&mut self, title: &str, percent: i32, note: Option<&str>) {
        let Some(connection) = &self.connection else {
            return;
        };
        let hints = HashMap::from([
            ("value", Value::I32(percent)),
            ("transient", Value::Bool(false)),
        ]);
        let replaces = self.id.load(Ordering::SeqCst);
        // Never expires, so that a long job keeps its place.
        let sent = call_notify(
            connection,
            replaces,
            title,
            &match note {
                Some(note) => format!("{percent}%\n{note}"),
                None => format!("{percent}%"),
            },
            &["cancel", "Cancel"],
            hints,
            0,
        );
        match sent {
            Ok(id) => {
                self.id.store(id, Ordering::SeqCst);
                self.shown = Some((Instant::now(), percent, note.map(str::to_string)));
            }
            // The service went away: carry on silently.
            Err(_) => self.connection = None,
        }
    }

    /// Updates the progress, at most every two seconds and only when the number
    /// or the note changed. Does nothing once the user dismissed the
    /// notification.
    pub fn progress(&mut self, title: &str, percent: i32, note: Option<&str>) {
        let Some((at, shown, shown_note)) = &self.shown else {
            return;
        };
        if self.dismissed.load(Ordering::SeqCst) {
            return;
        }
        let changed = percent != *shown || note != shown_note.as_deref();
        if changed && at.elapsed() >= self.interval {
            self.show(title, percent, note);
        }
    }

    /// Replaces the progress by the result, which stays like any message. The
    /// body says what the user should know of how it went, such as a result
    /// that the processor made because the card failed.
    pub fn finish(&mut self, text: &str, body: Option<&str>) {
        let Some(connection) = &self.connection else {
            return;
        };
        let replaces = self.id.load(Ordering::SeqCst);
        let _ = call_notify(
            connection,
            replaces,
            text,
            body.unwrap_or_default(),
            &[],
            HashMap::new(),
            -1,
        );
    }

    /// Takes the notification away, as after a cancel.
    pub fn close(&mut self) {
        let Some(connection) = &self.connection else {
            return;
        };
        let id = self.id.load(Ordering::SeqCst);
        let _ = connection.call_method(Some(NAME), PATH, Some(NAME), "CloseNotification", &id);
    }
}

/// The reason `NotificationClosed` gives for a notification that the user
/// dismissed.
const DISMISSED: u32 = 2;

/// Waits for the Cancel button of notification `id` and for the user dismissing
/// it. Ends with the connection.
fn listen(connection: &Connection, id: &AtomicU32, dismissed: &AtomicBool, job: &Job) {
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(NAME)
        .map(|rule| rule.build());
    let Ok(rule) = rule else { return };
    let Ok(messages) = zbus::blocking::MessageIterator::for_match_rule(rule, connection, None)
    else {
        return;
    };
    for message in messages.flatten() {
        let header = message.header();
        let member = header.member().map(|member| member.as_str());
        let ours = |signalled: u32| signalled == id.load(Ordering::SeqCst);
        match member {
            Some("ActionInvoked") => {
                if let Ok((signalled, action)) = message.body().deserialize::<(u32, String)>()
                    && ours(signalled)
                    && action == "cancel"
                {
                    job.cancel();
                }
            }
            Some("NotificationClosed") => {
                if let Ok((closed, reason)) = message.body().deserialize::<(u32, u32)>()
                    && ours(closed)
                    && reason == DISMISSED
                {
                    dismissed.store(true, Ordering::SeqCst);
                }
            }
            _ => {}
        }
    }
}

/// A private bus with a fake notification service, so that nothing reaches the
/// desktop of whoever runs the tests.
#[cfg(test)]
pub mod testing {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};
    use std::sync::Mutex;

    /// What the fake service was asked to do.
    #[derive(Debug, Clone, PartialEq)]
    pub enum Call {
        Notify {
            replaces: u32,
            summary: String,
            body: String,
            actions: Vec<String>,
            value: Option<i32>,
        },
        Close(u32),
    }

    pub struct Fake(pub Arc<Mutex<Vec<Call>>>);

    #[zbus::interface(name = "org.freedesktop.Notifications")]
    impl Fake {
        #[allow(clippy::too_many_arguments)]
        fn notify(
            &self,
            _app: String,
            replaces: u32,
            _icon: String,
            summary: String,
            body: String,
            actions: Vec<String>,
            hints: HashMap<String, zbus::zvariant::OwnedValue>,
            _expire: i32,
        ) -> u32 {
            let value = hints
                .get("value")
                .and_then(|value| i32::try_from(value.clone()).ok());
            self.0.lock().unwrap().push(Call::Notify {
                replaces,
                summary,
                body,
                actions,
                value,
            });
            7
        }

        fn close_notification(&self, id: u32) {
            self.0.lock().unwrap().push(Call::Close(id));
        }
    }

    /// A bus of its own, so that nothing reaches the desktop of the user.
    pub struct PrivateBus(Child, String);

    impl PrivateBus {
        pub fn start() -> Option<Self> {
            // No service directories: the default configuration would start the
            // real notification daemon of the desktop on this bus, which shows
            // what the tests send on the screen of the user.
            let config = std::env::temp_dir().join(format!(
                "hyprland-converter-bus-{}-{:?}.conf",
                std::process::id(),
                std::thread::current().id()
            ));
            std::fs::write(
                &config,
                "<busconfig><type>session</type><listen>unix:tmpdir=/tmp</listen>\
                 <auth>EXTERNAL</auth><policy context=\"default\">\
                 <allow send_destination=\"*\" eavesdrop=\"true\"/>\
                 <allow eavesdrop=\"true\"/><allow own=\"*\"/></policy></busconfig>",
            )
            .ok()?;
            let mut child = Command::new("dbus-daemon")
                .arg(format!("--config-file={}", config.display()))
                .args(["--nofork", "--print-address=1"])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .ok()?;
            let mut address = String::new();
            let read = BufReader::new(child.stdout.take()?).read_line(&mut address);
            let _ = std::fs::remove_file(&config);
            read.ok()?;
            Some(Self(child, address.trim().to_string()))
        }

        pub fn builder(&self) -> zbus::Result<Builder<'_>> {
            Builder::address(self.1.as_str())
        }

        pub fn connect(&self) -> Connection {
            self.builder().unwrap().build().unwrap()
        }
    }

    impl Drop for PrivateBus {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    pub fn calls(log: &Mutex<Vec<Call>>) -> Vec<Call> {
        log.lock().unwrap().clone()
    }

    pub fn wait_for(what: impl Fn() -> bool) -> bool {
        (0..100).any(|_| {
            let found = what();
            if !found {
                std::thread::sleep(Duration::from_millis(50));
            }
            found
        })
    }

    pub type Log = Arc<Mutex<Vec<Call>>>;

    /// Starts the bus and the service on it. `None` without `dbus-daemon`.
    pub fn service() -> Option<(PrivateBus, Connection, Log)> {
        let bus = PrivateBus::start()?;
        let log = Arc::new(Mutex::new(Vec::new()));
        // The builder has the service listen before it takes the name: added to
        // a finished connection, it now and then missed the first call.
        let connection = bus
            .builder()
            .and_then(|builder| builder.serve_at(PATH, Fake(log.clone())))
            .and_then(|builder| builder.name(NAME))
            .and_then(|builder| builder.build())
            .ok()?;
        Some((bus, connection, log))
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;

    #[test]
    fn progress_reuses_the_notification_and_the_button_cancels() {
        let Some((bus, service, log)) = service() else {
            return;
        };

        let job = Arc::new(Job::default());
        let mut notifier =
            Notifier::connect(Some(bus.connect()), "Upscaling clip.mp4", 0, job.clone());
        notifier.interval = Duration::from_millis(100);
        // Too soon, and the same number: both are skipped.
        notifier.progress("Upscaling clip.mp4", 0, None);
        notifier.progress("Upscaling clip.mp4", 5, None);
        std::thread::sleep(Duration::from_millis(150));
        notifier.progress("Upscaling clip.mp4", 5, None);
        notifier.progress("Upscaling clip.mp4", 5, None);
        notifier.finish("Saved clip_upscaled-2x.mp4", None);

        let found = calls(&log);
        let notify = |replaces, summary: &str, body: &str, actions: &[&str], value| Call::Notify {
            replaces,
            summary: summary.into(),
            body: body.into(),
            actions: actions.iter().map(ToString::to_string).collect(),
            value,
        };
        assert_eq!(
            found,
            [
                notify(
                    0,
                    "Upscaling clip.mp4",
                    "0%",
                    &["cancel", "Cancel"],
                    Some(0)
                ),
                notify(
                    7,
                    "Upscaling clip.mp4",
                    "5%",
                    &["cancel", "Cancel"],
                    Some(5)
                ),
                notify(7, "Saved clip_upscaled-2x.mp4", "", &[], None),
            ]
        );

        // The button of another notification does nothing; ours cancels.
        let emit = |id: u32, action: &str| {
            service
                .emit_signal(
                    None::<&str>,
                    PATH,
                    NAME,
                    "ActionInvoked",
                    &(id, action.to_string()),
                )
                .unwrap();
        };
        // The listener may not be subscribed yet.
        std::thread::sleep(Duration::from_millis(300));
        emit(9, "cancel");
        emit(7, "default");
        std::thread::sleep(Duration::from_millis(200));
        assert!(!job.is_cancelled());
        emit(7, "cancel");
        assert!(wait_for(|| job.is_cancelled()));

        // Closed for another reason or by another id, the updates go on; the
        // user dismissing ours stops them, but not the final message.
        let closed = |id: u32, reason: u32| {
            service
                .emit_signal(
                    None::<&str>,
                    PATH,
                    NAME,
                    "NotificationClosed",
                    &(id, reason),
                )
                .unwrap();
        };
        let count = || calls(&log).len();
        let before = count();
        closed(9, 2);
        closed(7, 3);
        std::thread::sleep(Duration::from_millis(300));
        notifier.progress("Upscaling clip.mp4", 60, None);
        assert_eq!(count(), before + 1);
        closed(7, 2);
        std::thread::sleep(Duration::from_millis(300));
        notifier.progress("Upscaling clip.mp4", 70, None);
        assert_eq!(count(), before + 1);
        notifier.finish("Saved clip_upscaled-2x.mp4", None);
        assert_eq!(count(), before + 2);

        notifier.close();
        assert_eq!(calls(&log).last(), Some(&Call::Close(7)));
    }

    #[test]
    fn a_note_is_the_second_line_of_the_body() {
        let Some((bus, _service, log)) = service() else {
            return;
        };
        let mut notifier = Notifier::connect(
            Some(bus.connect()),
            "Upscaling clip.mp4",
            0,
            Arc::new(Job::default()),
        );
        notifier.interval = Duration::ZERO;
        let note = Some("The graphics card failed: this is slow");
        notifier.progress("Upscaling clip.mp4", 0, note);
        // The same again is not sent twice; taking the note away is.
        notifier.progress("Upscaling clip.mp4", 0, note);
        notifier.progress("Upscaling clip.mp4", 0, None);
        let bodies: Vec<String> = calls(&log)
            .into_iter()
            .filter_map(|call| match call {
                Call::Notify { body, .. } => Some(body),
                _ => None,
            })
            .collect();
        assert_eq!(
            bodies,
            ["0%", "0%\nThe graphics card failed: this is slow", "0%"]
        );
    }

    #[test]
    fn the_result_can_say_how_it_went() {
        let Some((bus, _service, log)) = service() else {
            return;
        };
        let mut notifier = Notifier::connect(
            Some(bus.connect()),
            "Upscaling clip.mp4",
            0,
            Arc::new(Job::default()),
        );
        notifier.finish(
            "Saved clip_upscaled-2x.mp4",
            Some("The graphics card failed: using the processor"),
        );
        notifier.finish("Upscaling failed: x", None);
        let bodies: Vec<String> = calls(&log)
            .into_iter()
            .filter_map(|call| match call {
                Call::Notify { body, .. } => Some(body),
                _ => None,
            })
            .collect();
        assert_eq!(
            bodies,
            ["0%", "The graphics card failed: using the processor", ""]
        );
    }

    #[test]
    fn a_service_that_does_not_answer_holds_nothing_up() {
        let Some(bus) = PrivateBus::start() else {
            return;
        };
        // It has the name, but nothing behind it replies.
        let silent = bus.connect();
        silent.request_name(NAME).unwrap();
        let connection = connection(bus.builder(), Duration::from_millis(200));
        assert!(connection.is_some());
        let start = Instant::now();
        let job = Arc::new(Job::default());
        let mut notifier = Notifier::connect(connection, "Upscaling clip.mp4", 0, job);
        notifier.finish("Saved x", None);
        assert!(notifier.connection.is_none());
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn without_a_service_nothing_happens() {
        let Some(bus) = PrivateBus::start() else {
            return;
        };
        // The bus has no notification service.
        let mut notifier = Notifier::connect(
            Some(bus.connect()),
            "Upscaling clip.mp4",
            0,
            Arc::new(Job::default()),
        );
        notifier.progress("Upscaling clip.mp4", 50, None);
        notifier.finish("Saved x", None);
        notifier.close();
        assert!(notifier.connection.is_none());
    }
}
