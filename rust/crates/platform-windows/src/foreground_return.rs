//! Which window gets the foreground back after a foreground action.
//!
//! A foreground action brings its target to the front, sends the input and
//! gives the foreground back to the window the user had there. That last part
//! can go on for up to three seconds after the tool has answered, because an
//! app may take the foreground late. A later action must be able to cancel it:
//! on GitHub's Windows 11 ARM64 machine, 4 of 5 foreground clicks sent 0.5 s
//! after another one lost the foreground 10 to 50 ms after getting it, and
//! none of 3 sent 3.3 s apart did (2026-12-24).
//!
//! A right click is the exception: the menu it opens closes as soon as another
//! window comes to the front, so its target keeps the foreground until then
//! ([`menu_keeps_foreground`]).
//!
//! This is the bookkeeping only. `input::inject` makes the Win32 calls.

use std::time::Duration;

/// Window handles are plain integers here, so the tests run on every platform.
#[derive(Debug)]
pub(crate) struct ForegroundReturns {
    begun: u64,
    running: Vec<Running>,
    /// How many actions have paused all returns (see [`Self::pause`]).
    paused: u32,
    /// The window the last return was for, until the next activation.
    last_prior: usize,
}

#[derive(Debug)]
struct Running {
    ticket: Ticket,
    prior: usize,
    from_pid: u32,
    after: ReturnAfter,
    menu: Option<MenuWatch>,
}

impl Running {
    /// Whether this return takes the foreground from process `pid`. After a
    /// launch that includes the processes the launched one started:
    /// LibreOffice's windows belong to a child of the program Windows starts.
    /// `descends_from(root)` tells whether `pid` is one of `root`'s.
    fn takes_from(&self, pid: u32, descends_from: impl Fn(u32) -> bool) -> bool {
        self.from_pid == pid || (self.after == ReturnAfter::Launch && descends_from(self.from_pid))
    }
}

/// How to tell whether the menu of a right click is open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MenuWatch {
    /// The app's window the menu belongs to.
    pub(crate) window: usize,
    /// The popups that were open over it before the click.
    pub(crate) known: Vec<usize>,
}

/// One return. It is over once [`ForegroundReturns::is_running`] says so.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Ticket(u64);

impl ForegroundReturns {
    pub(crate) const fn new() -> Self {
        Self {
            begun: 0,
            running: Vec::new(),
            paused: 0,
            last_prior: 0,
        }
    }

    /// Pincer is about to bring a window of `pid` to the front: the returns
    /// that would take the foreground from it stop. A return from another
    /// process goes on, since it only acts when that one is in front.
    /// `descends_from` as in [`Running::takes_from`].
    pub(crate) fn activate(&mut self, pid: u32, descends_from: impl Fn(u32) -> bool) {
        self.running
            .retain(|it| !it.takes_from(pid, &descends_from));
        self.last_prior = 0;
    }

    /// Start giving the foreground back to `prior` when `from_pid` has it.
    pub(crate) fn begin(
        &mut self,
        prior: usize,
        from_pid: u32,
        after: ReturnAfter,
        menu: Option<MenuWatch>,
    ) -> Ticket {
        self.begun += 1;
        let ticket = Ticket(self.begun);
        self.last_prior = prior;
        self.running.push(Running {
            ticket,
            prior,
            from_pid,
            after,
            menu,
        });
        ticket
    }

    /// Whether `ticket`'s return goes on.
    pub(crate) fn is_running(&self, ticket: Ticket) -> bool {
        self.running.iter().any(|it| it.ticket == ticket)
    }

    /// No return acts until [`Self::resume`]: a key for an open menu is on its
    /// way, and must not reach another window.
    pub(crate) fn pause(&mut self) {
        self.paused += 1;
    }

    pub(crate) fn resume(&mut self) {
        self.paused -= 1;
    }

    pub(crate) fn is_paused(&self) -> bool {
        self.paused > 0
    }

    /// The user went from the window `ticket`'s return is for to `window`, so
    /// that one gets the foreground back.
    pub(crate) fn follow_user(&mut self, ticket: Ticket, window: usize) {
        if let Some(it) = self.running.iter_mut().find(|it| it.ticket == ticket) {
            it.prior = window;
        }
    }

    /// `ticket`'s return is done, or gave up.
    pub(crate) fn finish(&mut self, ticket: Ticket) {
        self.running.retain(|it| it.ticket != ticket);
    }

    /// The window the next foreground action has to give the foreground back
    /// to, when `front`, of process `front_pid`, has it now. That is not
    /// `front` when an earlier action put it there and its return is still
    /// running. When no window is in front (`front` is 0), it is the one the
    /// last return was for. `descends_from` as in [`Running::takes_from`], for
    /// `front_pid`.
    pub(crate) fn owed(
        &self,
        front: usize,
        front_pid: u32,
        descends_from: impl Fn(u32) -> bool,
    ) -> usize {
        if front == 0 {
            return self.last_prior;
        }
        self.running
            .iter()
            .rfind(|it| it.takes_from(front_pid, &descends_from))
            .map_or(front, |it| it.prior)
    }

    /// The menu a running return from `pid` waits for.
    pub(crate) fn menu_of(&self, pid: u32) -> Option<MenuWatch> {
        self.running
            .iter()
            .rfind(|it| it.from_pid == pid)
            .and_then(|it| it.menu.clone())
    }
}

/// What a foreground return follows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReturnAfter {
    /// A launch. The new app may take the foreground at any time while it
    /// starts.
    Launch,
    /// An action that brought its target to the front itself.
    Activation,
    /// The same for a right click, which usually opens a menu.
    RightClick,
    /// A click that did not, although the target may activate itself for it.
    BackgroundClick,
}

/// Who has the foreground, seen from a return.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Front {
    Nobody,
    /// The window that is owed the foreground.
    Prior,
    /// A window of the app the foreground has to come back from.
    Target,
    /// Another app: the user went there, or the action opened it.
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReturnStep {
    /// Look again later.
    Watch,
    /// Give the foreground to the prior window now.
    Try,
    Done,
}

/// How often a return asks Windows for the change. Three were too few for 2 of
/// about 60 actions on GitHub's Windows 11 ARM64 machine (2026-12-25).
pub(crate) const RETURN_ATTEMPTS: u32 = 5;

/// What a return does next, after `attempts` attempts in a row. After an
/// action it ends as soon as another app has the foreground, so a user who
/// comes back to the target is not sent away again. After a launch it goes on:
/// LibreOffice takes the foreground for its splash screen, its window and the
/// dialog over it, within 0.6 s (GitHub's Windows Server 2025 machine,
/// 2026-12-25).
pub(crate) fn next_step(after: ReturnAfter, attempts: u32, front: Front) -> ReturnStep {
    match front {
        Front::Nobody => ReturnStep::Watch,
        Front::Prior | Front::Other if after == ReturnAfter::Launch => ReturnStep::Watch,
        Front::Prior if attempts == 0 && after == ReturnAfter::BackgroundClick => ReturnStep::Watch,
        Front::Target if attempts < RETURN_ATTEMPTS => ReturnStep::Try,
        Front::Prior | Front::Target | Front::Other => ReturnStep::Done,
    }
}

/// How long a return goes on after it began, or, after a launch, after its
/// last attempt.
pub(crate) const RETURN_WATCH: Duration = Duration::from_secs(3);

/// The most a return after a launch can last.
pub(crate) const LAUNCH_WATCH_MAX: Duration = Duration::from_secs(15);

/// How long a right click's menu may take to open.
pub(crate) const MENU_APPEARS: Duration = Duration::from_millis(500);

/// How long an open menu may keep its app in front: time to read the menu and
/// pick an item, and an end to it when nobody does.
pub(crate) const MENU_HOLD: Duration = Duration::from_secs(15);

/// Whether the target keeps the foreground `elapsed` after the right click
/// that opened its menu.
pub(crate) fn menu_keeps_foreground(open: bool, elapsed: Duration) -> bool {
    open && elapsed < MENU_HOLD
}

/// What the user pressed since the last look.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Pressed {
    pub(crate) alt: bool,
    pub(crate) tab: bool,
    pub(crate) escape: bool,
    pub(crate) windows_key: bool,
    pub(crate) mouse_button: bool,
    /// Whether the pointer is over a window of the app that is owed the
    /// foreground.
    pub(crate) over_own_app: bool,
}

impl Pressed {
    /// Whether that can bring another app to the front: a switch with Alt+Tab
    /// or Alt+Escape, a Windows key, or a click outside the user's own app.
    pub(crate) fn switches_apps(self) -> bool {
        self.alt && (self.tab || self.escape)
            || self.windows_key
            || self.mouse_button && !self.over_own_app
    }
}

/// How long after such a key or click a change of the foreground still counts
/// as the user's.
const USER_SWITCH: Duration = Duration::from_secs(1);

/// Whether the user went to the app that has the foreground now, when they
/// last did something that can switch windows `since` ago.
pub(crate) fn user_switched(since: Option<Duration>) -> bool {
    since.is_some_and(|since| since < USER_SWITCH)
}

#[cfg(test)]
mod tests {
    use super::*;

    const USER: usize = 1;
    const TARGET: usize = 2;
    const TARGET_PID: u32 = 20;
    const OTHER_PID: u32 = 30;

    fn begin(returns: &mut ForegroundReturns, from_pid: u32) -> Ticket {
        returns.begin(USER, from_pid, ReturnAfter::Activation, None)
    }

    #[test]
    fn a_later_action_on_the_same_app_stops_the_earlier_return() {
        let mut returns = ForegroundReturns::new();
        returns.activate(TARGET_PID, |_| false);
        let first = begin(&mut returns, TARGET_PID);
        assert!(returns.is_running(first));
        returns.activate(TARGET_PID, |_| false);
        assert!(!returns.is_running(first));
        let second = begin(&mut returns, TARGET_PID);
        assert!(returns.is_running(second) && !returns.is_running(first));
    }

    #[test]
    fn an_action_on_another_app_leaves_a_launch_guard_running() {
        let mut returns = ForegroundReturns::new();
        let launch = returns.begin(USER, TARGET_PID, ReturnAfter::Launch, None);
        returns.activate(OTHER_PID, |_| false);
        let second = begin(&mut returns, OTHER_PID);
        assert!(returns.is_running(launch) && returns.is_running(second));
    }

    #[test]
    fn the_next_action_takes_over_a_return_that_is_still_running() {
        let mut returns = ForegroundReturns::new();
        assert_eq!(returns.owed(USER, 10, |_| false), USER);
        returns.activate(TARGET_PID, |_| false);
        let ticket = begin(&mut returns, TARGET_PID);
        // The target still has the foreground: the user's window is owed it.
        assert_eq!(returns.owed(TARGET, TARGET_PID, |_| false), USER);
        // The user went to another app meanwhile: that one keeps it.
        assert_eq!(returns.owed(3, OTHER_PID, |_| false), 3);
        returns.finish(ticket);
        assert_eq!(returns.owed(TARGET, TARGET_PID, |_| false), TARGET);
    }

    #[test]
    fn with_no_window_in_front_the_last_return_says_who_is_owed() {
        let mut returns = ForegroundReturns::new();
        assert_eq!(returns.owed(0, 0, |_| false), 0);
        returns.activate(TARGET_PID, |_| false);
        let ticket = begin(&mut returns, TARGET_PID);
        assert_eq!(returns.owed(0, 0, |_| false), USER);
        returns.finish(ticket);
        assert_eq!(returns.owed(0, 0, |_| false), USER);
        returns.activate(TARGET_PID, |_| false);
        assert_eq!(returns.owed(0, 0, |_| false), 0);
    }

    #[test]
    fn finishing_an_old_return_keeps_the_newer_one() {
        let mut returns = ForegroundReturns::new();
        let first = begin(&mut returns, TARGET_PID);
        let _second = begin(&mut returns, OTHER_PID);
        returns.finish(first);
        assert_eq!(returns.owed(TARGET, OTHER_PID, |_| false), USER);
    }

    #[test]
    fn a_return_gives_the_foreground_back_from_its_target_only() {
        for after in [
            ReturnAfter::Launch,
            ReturnAfter::Activation,
            ReturnAfter::RightClick,
            ReturnAfter::BackgroundClick,
        ] {
            assert_eq!(next_step(after, 0, Front::Target), ReturnStep::Try);
            assert_eq!(next_step(after, 4, Front::Target), ReturnStep::Try);
            assert_eq!(next_step(after, 5, Front::Target), ReturnStep::Done);
            let after_a_return = if after == ReturnAfter::Launch {
                ReturnStep::Watch
            } else {
                ReturnStep::Done
            };
            assert_eq!(next_step(after, 1, Front::Prior), after_a_return);
            assert_eq!(next_step(after, 0, Front::Nobody), ReturnStep::Watch);
        }
    }

    #[test]
    fn after_an_action_a_user_who_moved_on_is_left_alone() {
        for after in [
            ReturnAfter::Activation,
            ReturnAfter::RightClick,
            ReturnAfter::BackgroundClick,
        ] {
            assert_eq!(next_step(after, 0, Front::Other), ReturnStep::Done);
        }
        // A refused action, or one whose user is back in the prior window: a
        // later switch to the target is the user's own.
        assert_eq!(
            next_step(ReturnAfter::Activation, 0, Front::Prior),
            ReturnStep::Done
        );
    }

    #[test]
    fn an_app_that_may_still_take_the_foreground_is_watched() {
        for (after, front) in [
            (ReturnAfter::Launch, Front::Prior),
            (ReturnAfter::Launch, Front::Other),
            (ReturnAfter::BackgroundClick, Front::Prior),
        ] {
            assert_eq!(next_step(after, 0, front), ReturnStep::Watch);
        }
    }

    #[test]
    fn a_launch_covers_the_processes_the_launched_one_started() {
        const CHILD_PID: u32 = 21;
        let child_of_target = |root| root == TARGET_PID;
        let mut returns = ForegroundReturns::new();
        let launch = returns.begin(USER, TARGET_PID, ReturnAfter::Launch, None);
        assert_eq!(returns.owed(TARGET, CHILD_PID, child_of_target), USER);
        returns.activate(CHILD_PID, child_of_target);
        assert!(!returns.is_running(launch));
        // An action's return is about its target's process only.
        let action = begin(&mut returns, TARGET_PID);
        assert_eq!(returns.owed(TARGET, CHILD_PID, child_of_target), TARGET);
        returns.activate(CHILD_PID, child_of_target);
        assert!(returns.is_running(action));
    }

    #[test]
    fn the_menu_of_a_right_click_is_known_while_its_return_runs() {
        let menu = MenuWatch {
            window: TARGET,
            known: vec![7],
        };
        let mut returns = ForegroundReturns::new();
        let ticket = returns.begin(
            USER,
            TARGET_PID,
            ReturnAfter::RightClick,
            Some(menu.clone()),
        );
        assert_eq!(returns.menu_of(TARGET_PID), Some(menu));
        assert_eq!(returns.menu_of(OTHER_PID), None);
        returns.finish(ticket);
        assert_eq!(returns.menu_of(TARGET_PID), None);
    }

    #[test]
    fn an_open_menu_keeps_the_foreground_until_it_closes() {
        let ms = Duration::from_millis;
        assert!(menu_keeps_foreground(true, ms(100)));
        assert!(menu_keeps_foreground(true, ms(14_900)));
        assert!(!menu_keeps_foreground(true, ms(15_000)));
        assert!(!menu_keeps_foreground(false, ms(100)));
    }

    #[test]
    fn only_keys_and_clicks_that_switch_apps_count() {
        let nothing = Pressed::default();
        let switches = |pressed: Pressed| pressed.switches_apps();
        assert!(!switches(nothing));
        // Alt opens the user's own menu, and AltGr types a character.
        assert!(!switches(Pressed {
            alt: true,
            ..nothing
        }));
        assert!(!switches(Pressed {
            tab: true,
            escape: true,
            ..nothing
        }));
        assert!(switches(Pressed {
            alt: true,
            tab: true,
            ..nothing
        }));
        assert!(switches(Pressed {
            alt: true,
            escape: true,
            ..nothing
        }));
        assert!(switches(Pressed {
            windows_key: true,
            ..nothing
        }));
        assert!(switches(Pressed {
            mouse_button: true,
            ..nothing
        }));
        assert!(!switches(Pressed {
            mouse_button: true,
            over_own_app: true,
            ..nothing
        }));
    }

    #[test]
    fn the_foreground_goes_back_to_where_the_user_went() {
        const SECOND: usize = 3;
        let mut returns = ForegroundReturns::new();
        let first = begin(&mut returns, TARGET_PID);
        let other = begin(&mut returns, OTHER_PID);
        returns.follow_user(first, SECOND);
        assert_eq!(returns.owed(TARGET, TARGET_PID, |_| false), SECOND);
        returns.finish(first);
        returns.follow_user(first, TARGET);
        assert!(returns.is_running(other));
        assert_eq!(returns.owed(TARGET, OTHER_PID, |_| false), USER);
    }

    #[test]
    fn returns_wait_until_every_pause_has_ended() {
        let mut returns = ForegroundReturns::new();
        returns.pause();
        returns.pause();
        returns.resume();
        assert!(returns.is_paused());
        returns.resume();
        assert!(!returns.is_paused());
    }

    #[test]
    fn a_user_switch_is_remembered_until_the_window_comes_up() {
        assert!(user_switched(Some(Duration::from_millis(300))));
        assert!(!user_switched(Some(Duration::from_millis(1_500))));
        assert!(!user_switched(None));
    }
}
