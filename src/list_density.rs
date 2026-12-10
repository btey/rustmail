//! Mail list row density (Settings > Preferences): the roomy three-line row
//! instead of the compact one-line row on desktop widths.
use super::*;

pub(super) fn register(
    app: &AppWindow,
    state: &Rc<RefCell<InboxState>>,
    runtime: &Rc<tokio::runtime::Runtime>,
) {
    let (state, runtime) = (Rc::clone(state), Rc::clone(runtime));
    app.global::<ListDensityUi>().on_save(move |enabled| {
        let Some(core) = state.borrow().core.clone() else {
            return;
        };
        runtime.spawn(async move {
            let _ = core.set_mail_list_comfortable(enabled).await;
        });
    });
}
