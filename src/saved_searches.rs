//! The saved searches in the mail list's filter menu.

use crate::{AppWindow, SavedSearchesUi, WorkspaceSearchFilter};
use crate::mail::CoreMailSource;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

/// Load the saved searches into the menu. A failure leaves the menu as it was.
pub(crate) fn refresh(app: &AppWindow, core: &CoreMailSource, runtime: &tokio::runtime::Runtime) {
    if let Ok(searches) = runtime.block_on(core.list_saved_searches()) {
        let rows: Vec<WorkspaceSearchFilter> = searches
            .into_iter()
            .map(|search| WorkspaceSearchFilter {
                title: SharedString::from(search.name),
                value: SharedString::from(search.id.to_string()),
            })
            .collect();
        app.global::<SavedSearchesUi>()
            .set_rows(ModelRc::new(VecModel::from(rows)));
    }
}
