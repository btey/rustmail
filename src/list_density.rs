//! Mail list row density (Settings > Preferences): the roomy three-line row
//! instead of the compact one-line row on desktop widths. Also the corner
//! style of the shared controls, which is saved the same way.
use super::*;

pub(super) fn register(
    app: &AppWindow,
    state: &Rc<RefCell<InboxState>>,
    runtime: &Rc<tokio::runtime::Runtime>,
) {
    let (state_for_density, runtime_for_density) = (Rc::clone(state), Rc::clone(runtime));
    app.global::<ListDensityUi>().on_save(move |enabled| {
        let Some(core) = state_for_density.borrow().core.clone() else {
            return;
        };
        runtime_for_density.spawn(async move {
            let _ = core.set_mail_list_comfortable(enabled).await;
        });
    });
    let (state_for_receipts, runtime_for_receipts) = (Rc::clone(state), Rc::clone(runtime));
    app.global::<ReceiptUi>().on_save(move |hide| {
        let Some(core) = state_for_receipts.borrow().core.clone() else {
            return;
        };
        runtime_for_receipts.spawn(async move {
            let _ = core.set_hide_read_receipt_requests(hide).await;
        });
    });
    let (state, runtime) = (Rc::clone(state), Rc::clone(runtime));
    app.global::<CornerUi>().on_save(move |index| {
        let Some(core) = state.borrow().core.clone() else {
            return;
        };
        let style = u8::try_from(index).unwrap_or(0).min(2);
        runtime.spawn(async move {
            let _ = core.set_corner_style(style).await;
        });
    });
}
