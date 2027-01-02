//! What is done before the process ends, however it was asked to end.
//!
//! Most ways of quitting return from the event loop. Two do not, or did not:
//! macOS's Quit (⌘Q, the Dock, logging out) ends the process from inside
//! AppKit, and a `SIGTERM` or `SIGINT` killed it outright.

use std::cell::RefCell;

type Steps = Box<dyn FnOnce()>;

thread_local! {
    static STEPS: RefCell<Option<Steps>> = const { RefCell::new(None) };
}

/// Keep `steps` for the next [`run`], on the thread of the event loop.
pub(crate) fn set(steps: impl FnOnce() + 'static) {
    STEPS.with(|slot| *slot.borrow_mut() = Some(Box::new(steps)));
}

/// Run the steps. Only the first call does anything.
pub(crate) fn run() {
    let steps = STEPS.with(|slot| slot.borrow_mut().take());
    if let Some(steps) = steps {
        // A quit can arrive at an awkward moment (a dialog's own run loop); a
        // failed step must not take the process down in the middle of AppKit.
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(steps)).is_err() {
            tracing::error!("the steps before quitting failed");
        }
    }
}

/// End the event loop when the process is asked to stop, so the steps run.
/// A second signal ends it at once, in case a step is stuck.
#[cfg(unix)]
pub(crate) fn on_signals(runtime: &tokio::runtime::Runtime) {
    use tokio::signal::unix::{SignalKind, signal};
    let _inside = runtime.enter();
    let (Ok(mut terminate), Ok(mut interrupt)) = (
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
    ) else {
        tracing::warn!("could not watch for termination signals");
        return;
    };
    runtime.spawn(async move {
        let mut asked = false;
        loop {
            tokio::select! {
                _ = terminate.recv() => {}
                _ = interrupt.recv() => {}
            }
            if asked {
                std::process::exit(130);
            }
            asked = true;
            tracing::info!("asked to stop");
            let _ = slint::quit_event_loop();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;

    #[test]
    fn the_steps_run_once() {
        let runs = Rc::new(Cell::new(0));
        let counted = Rc::clone(&runs);
        set(move || counted.set(counted.get() + 1));
        run();
        run();
        assert_eq!(runs.get(), 1);
    }

    #[test]
    fn a_failing_step_does_not_unwind_into_the_caller() {
        set(|| panic!("a step failed"));
        run();
    }
}
