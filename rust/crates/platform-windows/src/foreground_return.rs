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
//! This is the bookkeeping only. `input::inject` makes the Win32 calls.

/// Window handles are plain integers here, so the tests run on every platform.
#[derive(Debug)]
pub(crate) struct ForegroundReturns {
    begun: u64,
    running: Vec<Running>,
    /// The window the last return was for, until the next activation.
    last_prior: usize,
}

#[derive(Debug)]
struct Running {
    ticket: Ticket,
    prior: usize,
    from_pid: u32,
}

/// One return. It is over once [`ForegroundReturns::is_running`] says so.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Ticket(u64);

impl ForegroundReturns {
    pub(crate) const fn new() -> Self {
        Self {
            begun: 0,
            running: Vec::new(),
            last_prior: 0,
        }
    }

    /// Pincer is about to bring a window of `pid` to the front: the returns
    /// that would take the foreground from it stop. A return from another
    /// process goes on, since it only acts when that one is in front.
    pub(crate) fn activate(&mut self, pid: u32) {
        self.running.retain(|it| it.from_pid != pid);
        self.last_prior = 0;
    }

    /// Start giving the foreground back to `prior` when `from_pid` has it.
    pub(crate) fn begin(&mut self, prior: usize, from_pid: u32) -> Ticket {
        self.begun += 1;
        let ticket = Ticket(self.begun);
        self.last_prior = prior;
        self.running.push(Running {
            ticket,
            prior,
            from_pid,
        });
        ticket
    }

    /// Whether `ticket`'s return may still act.
    pub(crate) fn is_running(&self, ticket: Ticket) -> bool {
        self.running.iter().any(|it| it.ticket == ticket)
    }

    /// `ticket`'s return is done, or gave up.
    pub(crate) fn finish(&mut self, ticket: Ticket) {
        self.running.retain(|it| it.ticket != ticket);
    }

    /// The window the next foreground action has to give the foreground back
    /// to, when `front`, of process `front_pid`, has it now. That is not
    /// `front` when an earlier action put it there and its return is still
    /// running. When no window is in front (`front` is 0), it is the one the
    /// last return was for.
    pub(crate) fn owed(&self, front: usize, front_pid: u32) -> usize {
        if front == 0 {
            return self.last_prior;
        }
        self.running
            .iter()
            .rfind(|it| it.from_pid == front_pid)
            .map_or(front, |it| it.prior)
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

/// How often a return asks Windows for the change.
const RETURN_ATTEMPTS: u32 = 3;

/// What a return does next, after `attempts` attempts. After an action it ends
/// as soon as another app has the foreground, so a user who comes back to the
/// target is not sent away again.
pub(crate) fn next_step(after: ReturnAfter, attempts: u32, front: Front) -> ReturnStep {
    match front {
        Front::Nobody => ReturnStep::Watch,
        Front::Prior if attempts == 0 && after != ReturnAfter::Activation => ReturnStep::Watch,
        Front::Other if after == ReturnAfter::Launch => ReturnStep::Watch,
        Front::Target if attempts < RETURN_ATTEMPTS => ReturnStep::Try,
        Front::Prior | Front::Target | Front::Other => ReturnStep::Done,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const USER: usize = 1;
    const TARGET: usize = 2;
    const TARGET_PID: u32 = 20;
    const OTHER_PID: u32 = 30;

    #[test]
    fn a_later_action_on_the_same_app_stops_the_earlier_return() {
        let mut returns = ForegroundReturns::new();
        returns.activate(TARGET_PID);
        let first = returns.begin(USER, TARGET_PID);
        assert!(returns.is_running(first));
        returns.activate(TARGET_PID);
        assert!(!returns.is_running(first));
        let second = returns.begin(USER, TARGET_PID);
        assert!(returns.is_running(second) && !returns.is_running(first));
    }

    #[test]
    fn an_action_on_another_app_leaves_a_launch_guard_running() {
        let mut returns = ForegroundReturns::new();
        let launch = returns.begin(USER, TARGET_PID);
        returns.activate(OTHER_PID);
        let second = returns.begin(USER, OTHER_PID);
        assert!(returns.is_running(launch) && returns.is_running(second));
    }

    #[test]
    fn the_next_action_takes_over_a_return_that_is_still_running() {
        let mut returns = ForegroundReturns::new();
        assert_eq!(returns.owed(USER, 10), USER);
        returns.activate(TARGET_PID);
        let ticket = returns.begin(USER, TARGET_PID);
        // The target still has the foreground: the user's window is owed it.
        assert_eq!(returns.owed(TARGET, TARGET_PID), USER);
        // The user went to another app meanwhile: that one keeps it.
        assert_eq!(returns.owed(3, OTHER_PID), 3);
        returns.finish(ticket);
        assert_eq!(returns.owed(TARGET, TARGET_PID), TARGET);
    }

    #[test]
    fn with_no_window_in_front_the_last_return_says_who_is_owed() {
        let mut returns = ForegroundReturns::new();
        assert_eq!(returns.owed(0, 0), 0);
        returns.activate(TARGET_PID);
        let ticket = returns.begin(USER, TARGET_PID);
        assert_eq!(returns.owed(0, 0), USER);
        returns.finish(ticket);
        assert_eq!(returns.owed(0, 0), USER);
        returns.activate(TARGET_PID);
        assert_eq!(returns.owed(0, 0), 0);
    }

    #[test]
    fn finishing_an_old_return_keeps_the_newer_one() {
        let mut returns = ForegroundReturns::new();
        let first = returns.begin(USER, TARGET_PID);
        let _second = returns.begin(USER, OTHER_PID);
        returns.finish(first);
        assert_eq!(returns.owed(TARGET, OTHER_PID), USER);
    }

    #[test]
    fn a_return_gives_the_foreground_back_from_its_target_only() {
        for after in [
            ReturnAfter::Launch,
            ReturnAfter::Activation,
            ReturnAfter::BackgroundClick,
        ] {
            assert_eq!(next_step(after, 0, Front::Target), ReturnStep::Try);
            assert_eq!(next_step(after, 2, Front::Target), ReturnStep::Try);
            assert_eq!(next_step(after, 3, Front::Target), ReturnStep::Done);
            assert_eq!(next_step(after, 1, Front::Prior), ReturnStep::Done);
            assert_eq!(next_step(after, 0, Front::Nobody), ReturnStep::Watch);
        }
    }

    #[test]
    fn after_an_action_a_user_who_moved_on_is_left_alone() {
        for after in [ReturnAfter::Activation, ReturnAfter::BackgroundClick] {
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
}
