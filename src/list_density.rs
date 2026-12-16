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
    let (weak, state_for_order, runtime_for_order) =
        (app.as_weak(), Rc::clone(state), Rc::clone(runtime));
    app.global::<ListDensityUi>().on_save_order(move |oldest_first| {
        let Some(core) = state_for_order.borrow().core.clone() else {
            return;
        };
        // The list is read again with the new order as soon as it is saved.
        if runtime_for_order
            .block_on(core.set_mail_oldest_first(oldest_first))
            .is_ok()
            && let Some(app) = weak.upgrade()
        {
            refresh_rows_only(&app, &state_for_order, &runtime_for_order);
        }
    });
    let tls = app.global::<TlsUi>();
    tls.set_post_quantum(rustmail_core::tls::post_quantum_preferred());
    tls.set_active(rustmail_core::tls::post_quantum_active());
    tls.on_save(|on| {
        // Read at the next start; a failure leaves the old choice in place.
        let _ = rustmail_core::tls::set_post_quantum_preferred(on);
    });
    let (state_for_width, runtime_for_width) = (Rc::clone(state), Rc::clone(runtime));
    app.global::<SidebarWidthUi>().on_save(move |width| {
        let Some(core) = state_for_width.borrow().core.clone() else {
            return;
        };
        let width = width.round().max(0.0) as u32;
        runtime_for_width.spawn(async move {
            let _ = core.set_mail_sidebar_width(width).await;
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
    let (state_for_mark_all, runtime_for_mark_all) = (Rc::clone(state), Rc::clone(runtime));
    app.global::<crate::MarkAllUi>().on_save(move |skip| {
        let Some(core) = state_for_mark_all.borrow().core.clone() else {
            return;
        };
        runtime_for_mark_all.spawn(async move {
            let _ = core.set_skip_mark_all_read_question(skip).await;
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

/// The saved sidebar width as the UI length; 0 or out of range is the default.
pub(super) fn sidebar_width_px(saved: u32) -> f32 {
    if saved == 0 { 230.0 } else { saved.clamp(230, 480) as f32 }
}

#[cfg(test)]
mod tests {
    use super::sidebar_width_px;

    #[test]
    fn saved_sidebar_width_is_bounded() {
        assert_eq!(sidebar_width_px(0), 230.0);
        assert_eq!(sidebar_width_px(10), 230.0);
        assert_eq!(sidebar_width_px(320), 320.0);
        assert_eq!(sidebar_width_px(9000), 480.0);
    }
}
