//! The size the composer window and the message windows were left at, kept in
//! the settings. Only the size: Wayland does not let an application place its
//! windows.

use super::*;
use rustmail_core::models::Settings;

#[derive(Clone, Copy, Debug)]
pub(crate) enum Which {
    Composer,
    Message,
}

pub(crate) type Context = (Rc<RefCell<InboxState>>, Rc<tokio::runtime::Runtime>);

thread_local! {
    static CONTEXT: RefCell<Option<Context>> = const { RefCell::new(None) };
}

pub(super) fn register(state: &Rc<RefCell<InboxState>>, runtime: &Rc<tokio::runtime::Runtime>) {
    CONTEXT.with(|context| {
        *context.borrow_mut() = Some((Rc::clone(state), Rc::clone(runtime)));
    });
}

/// The state and runtime, for work that arrives on the UI thread later.
pub(crate) fn context() -> Option<Context> {
    CONTEXT.with(|context| context.borrow().clone())
}

/// A size worth keeping: anything a person could have meant.
fn usable((width, height): (u32, u32)) -> Option<(u32, u32)> {
    ((200..=10_000).contains(&width) && (200..=10_000).contains(&height))
        .then_some((width, height))
}

fn slot(settings: &mut Settings, which: Which) -> &mut Option<(u32, u32)> {
    match which {
        Which::Composer => &mut settings.composer_window_size,
        Which::Message => &mut settings.message_window_size,
    }
}

fn with_settings(run: impl FnOnce(&rustmail_core::Core, &tokio::runtime::Runtime)) {
    let Some((state, runtime)) = context() else {
        return;
    };
    let core = state
        .try_borrow()
        .ok()
        .and_then(|state| state.core.as_ref().map(|core| core.file_core()));
    if let Some(core) = core {
        run(&core, &runtime);
    }
}

/// Give a window that is about to be shown its last size.
pub(crate) fn restore(window: &slint::Window, which: Which) {
    with_settings(|core, runtime| {
        let size = runtime
            .block_on(core.get_settings())
            .ok()
            .and_then(|mut settings| *slot(&mut settings, which))
            .and_then(usable);
        if let Some((width, height)) = size {
            window.set_size(slint::LogicalSize::new(width as f32, height as f32));
        }
    });
}

/// Keep the size of a window that is about to be closed.
pub(crate) fn remember(window: &slint::Window, which: Which) {
    // A maximised size is not the one to come back to.
    if window.is_maximized() || window.is_fullscreen() {
        return;
    }
    let size = window.size().to_logical(window.scale_factor());
    let Some(size) = usable((size.width.round() as u32, size.height.round() as u32)) else {
        return;
    };
    with_settings(|core, runtime| {
        let saved = runtime.block_on(async {
            let mut settings = core.get_settings().await?;
            if *slot(&mut settings, which) == Some(size) {
                return Ok(());
            }
            *slot(&mut settings, which) = Some(size);
            core.set_settings(settings).await.map(|_| ())
        });
        if let Err(error) = saved {
            tracing::debug!(%error, "window size not kept");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plausible_sizes_are_used_and_each_window_has_its_own() {
        assert_eq!(usable((820, 700)), Some((820, 700)));
        assert_eq!(usable((0, 700)), None);
        assert_eq!(usable((820, 100_000)), None);
        let mut settings = Settings::default();
        *slot(&mut settings, Which::Message) = Some((500, 400));
        assert_eq!(*slot(&mut settings, Which::Composer), None);
        assert_eq!(settings.message_window_size, Some((500, 400)));
    }
}
