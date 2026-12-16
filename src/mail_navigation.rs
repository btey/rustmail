//! Keyboard targets for the visible mailbox projection, independent of widgets.

use crate::{MailListEntry, MailNavigationTarget};
use slint::{Model, ModelRc, SharedString};

pub(super) fn target(
    entries: ModelRc<MailListEntry>,
    current_id: i32,
    movement: SharedString,
    step: i32,
) -> MailNavigationTarget {
    let mut count = 0_usize;
    let mut current = None;
    let mut selected = None;
    // Whether each visible row is unread, in order.
    let mut unread = Vec::new();
    for index in 0..entries.row_count() {
        let Some(entry) = entries.row_data(index) else {
            continue;
        };
        if !entry.is_header && entry.show_row {
            unread.push(entry.email.unread);
            if entry.email.selected {
                selected = Some(count);
            }
            if entry.email.id == current_id && current.is_none() {
                current = Some(count);
            }
            count += 1;
        }
    }
    if count == 0 {
        return MailNavigationTarget {
            id: -1,
            entry_index: -1,
            ..Default::default()
        };
    }
    let current = current.or(selected);
    let last = count - 1;
    let step = step.max(1) as usize;
    let index = match movement.as_str() {
        "next" => current.map_or(0, |index| index.saturating_add(step).min(last)),
        "previous" => current.map_or(last, |index| index.saturating_sub(step)),
        // The next (or previous) unread row; the cursor stays where it is when
        // there is none in that direction.
        "next_unread" => current
            .and_then(|at| (at + 1..count).find(|&i| unread[i]))
            .or_else(|| {
                current
                    .is_none()
                    .then(|| unread.iter().position(|&u| u))
                    .flatten()
            })
            .unwrap_or_else(|| current.unwrap_or(0)),
        "previous_unread" => current
            .and_then(|at| (0..at).rev().find(|&i| unread[i]))
            .or_else(|| {
                current
                    .is_none()
                    .then(|| unread.iter().rposition(|&u| u))
                    .flatten()
            })
            .unwrap_or_else(|| current.unwrap_or(last)),
        "first" => 0,
        "last" => last,
        _ => current.unwrap_or(0),
    };
    let mut headers = 0;
    let mut messages = 0;
    for entry_index in 0..entries.row_count() {
        let Some(entry) = entries.row_data(entry_index) else {
            continue;
        };
        if entry.is_header {
            headers += 1;
        } else if entry.show_row {
            if messages == index {
                return MailNavigationTarget {
                    id: entry.email.id,
                    entry_index: entry_index as i32,
                    preceding_headers: headers,
                    preceding_messages: messages as i32,
                    checked: entry.email.checked,
                };
            }
            messages += 1;
        }
    }
    // A model can be backed by a dynamic source; tolerate a row disappearing
    // between the two reads instead of selecting an unrelated message.
    MailNavigationTarget {
        id: -1,
        entry_index: -1,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn navigation_skips_headers_and_collapsed_rows() {
        let rows = vec![
            MailListEntry {
                is_header: true,
                ..Default::default()
            },
            MailListEntry {
                show_row: false,
                email: crate::EmailRow {
                    id: 1,
                    ..Default::default()
                },
                ..Default::default()
            },
            MailListEntry {
                show_row: true,
                email: crate::EmailRow {
                    id: 2,
                    selected: true,
                    ..Default::default()
                },
                ..Default::default()
            },
            MailListEntry {
                is_header: true,
                ..Default::default()
            },
            MailListEntry {
                show_row: true,
                email: crate::EmailRow {
                    id: 3,
                    checked: true,
                    ..Default::default()
                },
                ..Default::default()
            },
        ];
        let model = ModelRc::new(slint::VecModel::from(rows));
        let next = target(model.clone(), -1, "next".into(), 1);
        assert_eq!(next.id, 3);
        assert_eq!(next.entry_index, 4);
        assert_eq!(next.preceding_headers, 2);
        assert_eq!(next.preceding_messages, 1);
        assert!(next.checked);
        assert_eq!(target(model.clone(), 3, "previous".into(), i32::MAX).id, 2);
        assert_eq!(target(model.clone(), 3, "first".into(), 0).id, 2);
        assert_eq!(target(model, 2, "last".into(), 1).id, 3);
        assert_eq!(target(ModelRc::default(), -1, "next".into(), 1).id, -1);
    }

    #[test]
    fn the_next_and_previous_unread_row_are_found_without_wrapping() {
        let row = |id: i32, unread: bool| MailListEntry {
            show_row: true,
            email: crate::EmailRow {
                id,
                unread,
                ..Default::default()
            },
            ..Default::default()
        };
        // 1 read, 2 unread, 3 read, 4 unread, 5 read.
        let model = ModelRc::new(slint::VecModel::from(vec![
            row(1, false),
            row(2, true),
            row(3, false),
            row(4, true),
            row(5, false),
        ]));
        let go = |from: i32, how: &str| target(model.clone(), from, how.into(), 1).id;
        assert_eq!(go(1, "next_unread"), 2);
        assert_eq!(go(2, "next_unread"), 4);
        // None after the last unread one: the cursor stays.
        assert_eq!(go(4, "next_unread"), 4);
        assert_eq!(go(5, "next_unread"), 5);
        assert_eq!(go(5, "previous_unread"), 4);
        assert_eq!(go(4, "previous_unread"), 2);
        assert_eq!(go(2, "previous_unread"), 2);
        // With no cursor yet: the first or the last unread row.
        assert_eq!(go(-1, "next_unread"), 2);
        assert_eq!(go(-1, "previous_unread"), 4);
    }
}
