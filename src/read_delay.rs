//! How long a message stays open before it counts as read (Settings >
//! Preferences). 0 marks it at once, as before; a delay is cancelled when
//! another message is opened first.
use super::*;
use std::sync::atomic::{AtomicU32, Ordering};

static SECONDS: AtomicU32 = AtomicU32::new(0);

/// The delay now in force, in seconds.
pub(crate) fn seconds() -> u32 {
    SECONDS.load(Ordering::Relaxed)
}

pub(crate) fn set(seconds: u32) {
    SECONDS.store(seconds.min(60), Ordering::Relaxed);
}

/// The choices of the setting, in seconds.
pub(crate) const CHOICES: [u32; 4] = [0, 2, 5, 10];

pub(super) fn register(
    app: &AppWindow,
    state: &Rc<RefCell<InboxState>>,
    runtime: &Rc<tokio::runtime::Runtime>,
) {
    let (weak, state_for_load, runtime_for_load) =
        (app.as_weak(), Rc::clone(state), Rc::clone(runtime));
    app.global::<ReadDelayUi>().on_load(move || {
        let Some(core) = state_for_load.borrow().core.as_ref().map(|c| c.file_core()) else {
            return;
        };
        let weak = weak.clone();
        runtime_for_load.spawn(async move {
            let Ok(settings) = core.get_settings().await else {
                return;
            };
            set(settings.mark_read_delay_seconds);
            let seconds = settings.mark_read_delay_seconds.min(60);
            let index = CHOICES.iter().position(|c| *c == seconds).unwrap_or(0);
            let _ = weak.upgrade_in_event_loop(move |app| {
                app.global::<ReadDelayUi>().set_index(index as i32);
            });
        });
    });
    let (state_for_save, runtime_for_save) = (Rc::clone(state), Rc::clone(runtime));
    app.global::<ReadDelayUi>().on_save(move |index| {
        let seconds = usize::try_from(index)
            .ok()
            .and_then(|i| CHOICES.get(i).copied())
            .unwrap_or(0);
        set(seconds);
        let Some(core) = state_for_save.borrow().core.clone() else {
            return;
        };
        runtime_for_save.spawn(async move {
            let _ = core.set_mark_read_delay(seconds).await;
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_delay_is_kept_within_a_minute_and_the_choices_start_at_once() {
        set(5);
        assert_eq!(seconds(), 5);
        set(10_000);
        assert_eq!(seconds(), 60);
        set(0);
        assert_eq!(CHOICES[0], 0);
        assert!(CHOICES.windows(2).all(|w| w[0] < w[1]));
    }
}
