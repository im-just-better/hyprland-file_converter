//! Closing a wheel when the user clicks outside it.
//!
//! Nothing here touches a window, a clock or the desktop: times come in as
//! arguments, so that every case can be tried in a test. `window.rs` feeds it
//! the events and acts on what it says.
//!
//! There are two ways to notice a click outside, because desktops differ in
//! what they tell a window that is not clicked:
//! * Where the focus moves only with clicks, losing it means a click outside.
//! * Where the focus also follows the mouse (Hyprland, Sway, niri), it means
//!   nothing. There the click comes from outside the window (the mice, or a
//!   signal that the compositor's config sends), and it counts when the window
//!   itself did not get that press.

use crate::desktop::Focus;
use crate::filemanager::is_file_manager;
use crate::ring::{OUTER_RADIUS, WHEEL_SIZE};
use std::time::{Duration, Instant};

/// How long the focus must be gone to count as a click elsewhere.
const FOCUS_GONE: Duration = Duration::from_millis(100);
/// A press of the window itself this long before the outside one is the same click.
const PRESS_BEFORE: Duration = Duration::from_millis(50);
/// And this long after it: the window may be told later than the mice.
const PRESS_AFTER: Duration = Duration::from_millis(150);
/// How often to look at the focus while a file may be dragged.
const LOOK_AGAIN: Duration = Duration::from_secs(1);
/// How long to wait where the focus is not told, for a file to arrive.
const UNKNOWN_FOCUS: Duration = Duration::from_secs(2);

/// What a click outside does to a wheel right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reaction {
    /// Nothing: a job runs, a file is on its way, or it is closing already.
    Ignore,
    Close,
    /// The link wheel takes files that are dragged from a file manager, and
    /// pressing on the file is a click outside: close it unless that is what
    /// happened.
    Ask,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Way {
    /// The focus moves only when a window is clicked.
    Focus,
    /// The focus moves with the mouse too: look at the clicks themselves.
    Click,
}

/// Finds out that a click outside happened.
pub struct Outside {
    way: Way,
    ever_focused: bool,
    /// Since when the window has no focus.
    lost: Option<Instant>,
    /// The latest press that the window got itself.
    own: Option<Instant>,
    /// A press from outside, waiting to see whether the window gets it too.
    pending: Option<Instant>,
}

impl Outside {
    pub fn new(way: Way) -> Self {
        Self {
            way,
            ever_focused: false,
            lost: None,
            own: None,
            pending: None,
        }
    }

    pub fn focused(&mut self, focused: bool, now: Instant) {
        if focused {
            self.ever_focused = true;
            self.lost = None;
        } else if self.ever_focused && self.lost.is_none() {
            self.lost = Some(now);
        }
    }

    /// The window got a press of a mouse button.
    pub fn own_press(&mut self, now: Instant) {
        self.own = Some(now);
        // It was this one that the outside source told about.
        if self
            .pending
            .is_some_and(|press| now.saturating_duration_since(press) <= PRESS_AFTER)
        {
            self.pending = None;
        }
    }

    /// A press of a mouse button was seen, whoever got it.
    pub fn outside_press(&mut self, now: Instant) {
        let ours = self
            .own
            .is_some_and(|own| now.saturating_duration_since(own) <= PRESS_BEFORE);
        if self.way == Way::Click && !ours {
            self.pending = Some(now);
        }
    }

    /// When `tick` has something to say.
    pub fn due(&self) -> Option<Instant> {
        match self.way {
            Way::Focus => self.lost.map(|lost| lost + FOCUS_GONE),
            Way::Click => self.pending.map(|press| press + PRESS_AFTER),
        }
    }

    /// True once for every click outside, when it is certain.
    pub fn tick(&mut self, now: Instant) -> bool {
        if self.due().is_none_or(|due| due > now) {
            return false;
        }
        self.lost = None;
        self.pending = None;
        true
    }
}

/// What the focus at the moment of a click says about it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    FileManager,
    /// Any other window, or none.
    Other,
    /// The desktop does not tell.
    Unknown,
}

pub fn classify(focus: &Focus) -> Answer {
    match focus {
        Focus::Window { classes, .. } if is_file_manager(classes) => Answer::FileManager,
        Focus::Window { .. } | Focus::Nothing => Answer::Other,
        Focus::Unknown => Answer::Unknown,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Nothing,
    /// Find out which window has the focus, and call `answer`.
    Ask,
    Close,
}

enum State {
    Idle,
    /// Waiting for the answer.
    Asking,
    /// A file manager has the focus: look again at this moment, for as long as
    /// the wheel has no focus and no file hovers over it.
    Looking(Instant),
    /// Nobody knows the focus: close at this moment unless a file came.
    Waiting(Instant),
}

/// The exception for the link wheel, which takes files that are dragged onto it.
pub struct Guard {
    state: State,
}

impl Default for Guard {
    fn default() -> Self {
        Self { state: State::Idle }
    }
}

impl Guard {
    /// A click outside.
    pub fn start(&mut self) -> Step {
        if matches!(self.state, State::Asking) {
            return Step::Nothing;
        }
        self.state = State::Asking;
        Step::Ask
    }

    pub fn answer(&mut self, answer: Answer, now: Instant) -> Step {
        match answer {
            Answer::Other => {
                self.state = State::Idle;
                Step::Close
            }
            Answer::FileManager => {
                self.state = State::Looking(now + LOOK_AGAIN);
                Step::Nothing
            }
            Answer::Unknown => {
                self.state = State::Waiting(now + UNKNOWN_FOCUS);
                Step::Nothing
            }
        }
    }

    /// The focus came back, or a file hovers: nothing is left to do.
    pub fn stop(&mut self) {
        self.state = State::Idle;
    }

    pub fn due(&self) -> Option<Instant> {
        match self.state {
            State::Looking(at) | State::Waiting(at) => Some(at),
            State::Idle | State::Asking => None,
        }
    }

    /// `blocked`: the wheel has the focus again, or a file hovers over it.
    pub fn tick(&mut self, now: Instant, blocked: bool) -> Step {
        if self.due().is_none_or(|at| at > now) {
            return Step::Nothing;
        }
        let waiting = matches!(self.state, State::Waiting(_));
        if blocked {
            self.state = State::Idle;
            Step::Nothing
        } else if waiting {
            self.state = State::Idle;
            Step::Close
        } else {
            self.state = State::Asking;
            Step::Ask
        }
    }
}

/// Whether a point of the window (in pixels, when the scale is `scale`) is
/// outside the ring: the transparent corners.
pub fn outside_ring(x: f64, y: f64, scale: f64) -> bool {
    let middle = f64::from(WHEEL_SIZE) / 2.0;
    let (x, y) = (x / scale - middle, y / scale - middle);
    x.hypot(y) > f64::from(OUTER_RADIUS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(start: Instant, millis: u64) -> Instant {
        start + Duration::from_millis(millis)
    }

    #[test]
    fn a_focus_that_stays_away_is_a_click_elsewhere() {
        let t = Instant::now();
        let mut outside = Outside::new(Way::Focus);
        outside.focused(true, t);
        assert_eq!(outside.due(), None);
        outside.focused(false, ms(t, 1000));
        assert_eq!(outside.due(), Some(ms(t, 1100)));
        assert!(!outside.tick(ms(t, 1099)));
        assert!(outside.tick(ms(t, 1100)));
        // Once per click.
        assert!(!outside.tick(ms(t, 1500)));
        assert_eq!(outside.due(), None);
    }

    #[test]
    fn a_focus_that_comes_back_at_once_is_no_click() {
        let t = Instant::now();
        let mut outside = Outside::new(Way::Focus);
        outside.focused(true, t);
        outside.focused(false, ms(t, 1000));
        outside.focused(true, ms(t, 1060));
        assert!(!outside.tick(ms(t, 1500)));
        // And it can go away again.
        outside.focused(false, ms(t, 2000));
        assert!(outside.tick(ms(t, 2100)));
    }

    #[test]
    fn a_window_that_never_had_the_focus_is_not_closed_by_it() {
        let t = Instant::now();
        let mut outside = Outside::new(Way::Focus);
        outside.focused(false, t);
        assert!(!outside.tick(ms(t, 5000)));
        // Presses from outside mean nothing where the focus tells.
        outside.outside_press(ms(t, 6000));
        assert!(!outside.tick(ms(t, 7000)));
    }

    #[test]
    fn a_press_that_the_window_did_not_get_is_outside() {
        let t = Instant::now();
        let mut outside = Outside::new(Way::Click);
        assert_eq!(outside.due(), None);
        outside.outside_press(ms(t, 1000));
        assert_eq!(outside.due(), Some(ms(t, 1150)));
        assert!(!outside.tick(ms(t, 1149)));
        assert!(outside.tick(ms(t, 1150)));
        assert!(!outside.tick(ms(t, 2000)));
    }

    #[test]
    fn a_press_that_the_window_got_is_not() {
        let t = Instant::now();
        // The window was told first.
        let mut outside = Outside::new(Way::Click);
        outside.own_press(ms(t, 1000));
        outside.outside_press(ms(t, 1040));
        assert!(!outside.tick(ms(t, 2000)));

        // The window was told within 150 ms after.
        let mut outside = Outside::new(Way::Click);
        outside.outside_press(ms(t, 1000));
        outside.own_press(ms(t, 1140));
        assert!(!outside.tick(ms(t, 2000)));

        // Too long before, or too long after: another click.
        let mut outside = Outside::new(Way::Click);
        outside.own_press(ms(t, 1000));
        outside.outside_press(ms(t, 1060));
        assert!(outside.tick(ms(t, 1300)));

        let mut outside = Outside::new(Way::Click);
        outside.outside_press(ms(t, 1000));
        assert!(outside.tick(ms(t, 1150)));
        outside.own_press(ms(t, 1200));
        assert!(!outside.tick(ms(t, 2000)));
    }

    #[test]
    fn the_window_only_closes_when_a_file_manager_does_not_have_the_focus() {
        let manager = Focus::Window {
            classes: vec!["org.kde.dolphin".into(), "dolphin".into()],
            title: String::new(),
        };
        let other = Focus::Window {
            classes: vec!["kitty".into()],
            title: String::new(),
        };
        assert_eq!(classify(&manager), Answer::FileManager);
        assert_eq!(classify(&other), Answer::Other);
        assert_eq!(classify(&Focus::Nothing), Answer::Other);
        assert_eq!(classify(&Focus::Unknown), Answer::Unknown);
    }

    #[test]
    fn another_window_closes_the_link_wheel_at_once() {
        let t = Instant::now();
        let mut guard = Guard::default();
        assert_eq!(guard.start(), Step::Ask);
        // The answer is not here yet: no second question.
        assert_eq!(guard.start(), Step::Nothing);
        assert_eq!(guard.answer(Answer::Other, t), Step::Close);
        assert_eq!(guard.due(), None);
        assert_eq!(guard.start(), Step::Ask);
    }

    #[test]
    fn a_file_manager_keeps_it_open_and_is_looked_at_again() {
        let t = Instant::now();
        let mut guard = Guard::default();
        guard.start();
        assert_eq!(guard.answer(Answer::FileManager, t), Step::Nothing);
        assert_eq!(guard.due(), Some(ms(t, 1000)));
        assert_eq!(guard.tick(ms(t, 999), false), Step::Nothing);
        assert_eq!(guard.tick(ms(t, 1000), false), Step::Ask);
        // Now another window has the focus: the question was the last one.
        assert_eq!(guard.answer(Answer::Other, ms(t, 1010)), Step::Close);

        // Again a file manager: looked at every second.
        guard.start();
        guard.answer(Answer::FileManager, t);
        assert_eq!(guard.tick(ms(t, 1000), false), Step::Ask);
        assert_eq!(
            guard.answer(Answer::FileManager, ms(t, 1010)),
            Step::Nothing
        );
        assert_eq!(guard.due(), Some(ms(t, 2010)));
        // The file came: the wheel has the focus, or the file hovers.
        assert_eq!(guard.tick(ms(t, 2010), true), Step::Nothing);
        assert_eq!(guard.due(), None);
    }

    #[test]
    fn where_the_focus_is_not_told_it_closes_after_two_seconds() {
        let t = Instant::now();
        let mut guard = Guard::default();
        guard.start();
        assert_eq!(guard.answer(Answer::Unknown, t), Step::Nothing);
        assert_eq!(guard.due(), Some(ms(t, 2000)));
        assert_eq!(guard.tick(ms(t, 1999), false), Step::Nothing);
        assert_eq!(guard.tick(ms(t, 2000), false), Step::Close);
        assert_eq!(guard.due(), None);

        // A file hovers over the wheel by then.
        guard.start();
        guard.answer(Answer::Unknown, t);
        assert_eq!(guard.tick(ms(t, 2000), true), Step::Nothing);
        assert_eq!(guard.tick(ms(t, 9000), false), Step::Nothing);

        // The focus comes back before.
        guard.start();
        guard.answer(Answer::Unknown, t);
        guard.stop();
        assert_eq!(guard.tick(ms(t, 9000), false), Step::Nothing);
    }

    #[test]
    fn the_corners_of_the_window_are_outside_the_ring() {
        let middle = f64::from(WHEEL_SIZE) / 2.0;
        let radius = f64::from(OUTER_RADIUS);
        assert!(!outside_ring(middle, middle, 1.0));
        assert!(!outside_ring(middle + radius - 1.0, middle, 1.0));
        assert!(outside_ring(middle + radius + 1.0, middle, 1.0));
        assert!(outside_ring(1.0, 1.0, 1.0));
        assert!(outside_ring(f64::from(WHEEL_SIZE) - 1.0, 1.0, 1.0));
        // Pixels are scaled: the same spot at twice the scale.
        assert!(!outside_ring(
            2.0 * (middle + radius - 1.0),
            2.0 * middle,
            2.0
        ));
        assert!(outside_ring(
            2.0 * (middle + radius + 1.0),
            2.0 * middle,
            2.0
        ));
    }
}
