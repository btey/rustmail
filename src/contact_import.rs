//! "Import contacts": the contacts found in a file are listed first, and only
//! the ones the person ticks are saved.

use super::*;
use rustmail_core::contacts_io::ContactPreview;
use rustmail_core::models::ContactRecord;

/// What the open dialog stands for: the records behind its rows and the
/// counts of entries that could not be used.
#[derive(Default)]
struct Pending {
    records: Vec<ContactRecord>,
    invalid: usize,
    over_limit: usize,
}

thread_local! {
    static PENDING: RefCell<Pending> = RefCell::new(Pending::default());
}

/// Lists the contacts of `preview` in the dialog, all ticked except the ones
/// already saved.
pub(super) fn open(app: &AppWindow, preview: ContactPreview) {
    let rows: Vec<ContactImportRow> = preview
        .records
        .iter()
        .zip(&preview.saved)
        .map(|(record, saved)| ContactImportRow {
            name: record.name.clone().into(),
            email: record.email.clone().into(),
            saved: *saved,
            selected: !*saved,
        })
        .collect();
    let ui = app.global::<ContactImportUi>();
    ui.set_selected_count(i32::try_from(rows.iter().filter(|r| r.selected).count()).unwrap_or(0));
    ui.set_unusable(preview.invalid.to_string().into());
    ui.set_left_unread(preview.over_limit.to_string().into());
    ui.set_rows(slint::ModelRc::new(slint::VecModel::from(rows)));
    PENDING.with(|pending| {
        *pending.borrow_mut() = Pending {
            records: preview.records,
            invalid: preview.invalid,
            over_limit: preview.over_limit,
        };
    });
    ui.set_open(true);
}

fn close(app: &AppWindow) {
    let ui = app.global::<ContactImportUi>();
    ui.set_open(false);
    ui.set_rows(slint::ModelRc::default());
    PENDING.with(|pending| *pending.borrow_mut() = Pending::default());
}

/// The records whose rows are ticked.
pub(crate) fn chosen(records: &[ContactRecord], selected: &[bool]) -> Vec<ContactRecord> {
    records
        .iter()
        .zip(selected)
        .filter(|(_, selected)| **selected)
        .map(|(record, _)| record.clone())
        .collect()
}

pub(super) fn register(
    app: &AppWindow,
    state: &Rc<RefCell<InboxState>>,
    runtime: &Rc<tokio::runtime::Runtime>,
) {
    let ui = app.global::<ContactImportUi>();
    let weak = app.as_weak();
    ui.on_toggle(move |index| {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let ui = app.global::<ContactImportUi>();
        let rows = ui.get_rows();
        if let Some(mut row) = usize::try_from(index).ok().and_then(|i| rows.row_data(i)) {
            row.selected = !row.selected;
            rows.set_row_data(index as usize, row);
        }
        refresh_count(&app);
    });
    let weak = app.as_weak();
    ui.on_select_all(move |all| {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let rows = app.global::<ContactImportUi>().get_rows();
        for index in 0..rows.row_count() {
            if let Some(mut row) = rows.row_data(index) {
                row.selected = all;
                rows.set_row_data(index, row);
            }
        }
        refresh_count(&app);
    });
    let weak = app.as_weak();
    ui.on_cancel(move || {
        if let Some(app) = weak.upgrade() {
            close(&app);
        }
    });
    let (weak, state, runtime) = (app.as_weak(), Rc::clone(state), Rc::clone(runtime));
    ui.on_confirm(move || {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let rows = app.global::<ContactImportUi>().get_rows();
        let selected: Vec<bool> = (0..rows.row_count())
            .map(|i| rows.row_data(i).is_some_and(|row| row.selected))
            .collect();
        let (records, invalid, over_limit) = PENDING.with(|pending| {
            let pending = pending.borrow();
            (
                chosen(&pending.records, &selected),
                pending.invalid,
                pending.over_limit,
            )
        });
        close(&app);
        let Some(core) = state.borrow().core.as_ref().map(|core| core.file_core()) else {
            return;
        };
        match runtime.block_on(core.import_selected_contacts(records, invalid, over_limit)) {
            Ok(summary) => app.set_contact_save_status(UiMessage::three_arguments(
                "Imported {} contacts; {} were already saved and {} could not be used.",
                summary.added,
                summary.skipped,
                summary.invalid + summary.over_limit,
            )),
            Err(error) => app.set_contact_save_status(UiMessage::detail(
                "Could not import contacts: {}",
                error,
            )),
        }
    });
}

fn refresh_count(app: &AppWindow) {
    let ui = app.global::<ContactImportUi>();
    let rows = ui.get_rows();
    let count = (0..rows.row_count())
        .filter(|i| rows.row_data(*i).is_some_and(|row| row.selected))
        .count();
    ui.set_selected_count(i32::try_from(count).unwrap_or(i32::MAX));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_ticked_records_are_kept_in_order() {
        let record = |email: &str| {
            let mut r = rustmail_core::contacts_io::blank_record_for_import();
            r.email = email.into();
            r
        };
        let records = vec![record("a@x.org"), record("b@x.org"), record("c@x.org")];
        let kept = chosen(&records, &[true, false, true]);
        let emails: Vec<&str> = kept.iter().map(|r| r.email.as_str()).collect();
        assert_eq!(emails, ["a@x.org", "c@x.org"]);
        assert!(chosen(&records, &[false, false, false]).is_empty());
        // A short list of ticks keeps only what it covers.
        assert_eq!(chosen(&records, &[true]).len(), 1);
    }
}
