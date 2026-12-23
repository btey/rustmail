use super::*;
use crate::db::testutil;
use rusqlite::Connection;

fn setup() -> (Connection, i64) {
    let mut c = testutil::conn();
    let mut s = SqliteTaskStore::new(&mut c);
    s.ensure_default_project().unwrap();
    let p = s.list_projects().unwrap()[0].id;
    (c, p)
}

fn col(c: &mut Connection, p: i64, kind: ColumnKind) -> TaskColumn {
    SqliteTaskStore::new(c)
        .list_columns(p)
        .unwrap()
        .into_iter()
        .find(|x| x.kind == kind)
        .unwrap()
}

fn task(c: &mut Connection, p: i64, title: &str) -> Task {
    SqliteTaskStore::new(c)
        .create_task(NewTask {
            project_id: p,
            title: title.into(),
            ..Default::default()
        })
        .unwrap()
}

#[test]
fn activity_groups_use_fixed_windows_and_preserve_all_records() {
    let records = |times: &[i64]| {
        times
            .iter()
            .enumerate()
            .map(|(id, at)| TaskActivity {
                id: id as i64,
                task_id: 1,
                kind: "edited".into(),
                text: format!("Change {id}"),
                at: *at,
            })
            .collect()
    };
    let groups = group_activity(records(&[600_000, 540_000, 539_999, 480_000]), 1);
    assert_eq!(groups.iter().map(Vec::len).collect::<Vec<_>>(), [2, 2]);
    assert_eq!(
        groups
            .into_iter()
            .flatten()
            .map(|record| record.id)
            .collect::<Vec<_>>(),
        [0, 1, 2, 3]
    );
    assert_eq!(group_activity(records(&[1, 1]), 0).len(), 2);
    assert!(group_activity(Vec::new(), 5).is_empty());
}

#[test]
fn activity_records_capture_changed_fields_and_values() {
    let (mut c, p) = setup();
    let original = task(&mut c, p, "Before");
    let mut store = SqliteTaskStore::new(&mut c);
    store
        .update_task(
            original.id,
            TaskPatch {
                title: Some("After".into()),
                priority: Some(3),
                percent: Some(Some(50)),
                ..Default::default()
            },
        )
        .unwrap();
    let log = store.list_activity(original.id).unwrap();
    let edit = log.iter().find(|entry| entry.kind == "edited").unwrap();
    assert!(
        edit.text.contains("title: \"Before\" -> \"After\""),
        "{}",
        edit.text
    );
    assert!(edit.text.contains("priority: 0 -> 3"), "{}", edit.text);
    assert!(
        edit.text.contains("progress: (none) -> 50%"),
        "{}",
        edit.text
    );
    assert!(!edit.text.contains("description:"), "{}", edit.text);
    let label = store.create_label("Urgent", "#ff0000").unwrap();
    store.set_task_labels(original.id, &[label.id]).unwrap();
    let log = store.list_activity(original.id).unwrap();
    let labels = log.iter().find(|entry| entry.kind == "labels").unwrap();
    assert!(
        labels.text.contains("labels: [] -> [\"Urgent\"]"),
        "{}",
        labels.text
    );
}

#[test]
fn seeds_once_with_default_columns_and_no_sample_tasks() {
    let (mut c, p) = setup();
    let mut s = SqliteTaskStore::new(&mut c);
    s.ensure_default_project().unwrap();
    assert_eq!(s.list_projects().unwrap().len(), 1);
    let kinds: Vec<_> = s.list_columns(p).unwrap().iter().map(|c| c.kind).collect();
    assert_eq!(
        kinds,
        [
            ColumnKind::Inbox,
            ColumnKind::Next,
            ColumnKind::Waiting,
            ColumnKind::Scheduled,
            ColumnKind::Done,
            ColumnKind::Someday
        ]
    );
    assert!(s.list_tasks(&TaskFilter::default()).unwrap().is_empty());
    // Deleting everything must not re-seed.
    s.delete_project(p).unwrap();
    s.ensure_default_project().unwrap();
    assert!(s.list_projects().unwrap().is_empty());
}

#[test]
fn crud_and_validation() {
    let (mut c, p) = setup();
    let t = task(&mut c, p, "  Write report ");
    assert_eq!(t.title, "Write report");
    assert_eq!(t.column_id, col(&mut c, p, ColumnKind::Inbox).id);
    let mut s = SqliteTaskStore::new(&mut c);
    assert!(
        s.create_task(NewTask {
            project_id: p,
            title: "  ".into(),
            ..Default::default()
        })
        .is_err()
    );
    let u = s
        .update_task(
            t.id,
            TaskPatch {
                due_at: Some(Some(5)),
                priority: Some(2),
                assignee: Some(Some(("a@x.dev".into(), "Ann".into()))),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!((u.due_at, u.priority), (Some(5), 2));
    assert_eq!(u.assignee_name.as_deref(), Some("Ann"));
    assert!(
        s.update_task(
            t.id,
            TaskPatch {
                priority: Some(9),
                ..Default::default()
            }
        )
        .is_err()
    );
    let cleared = s
        .update_task(
            t.id,
            TaskPatch {
                due_at: Some(None),
                assignee: Some(None),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!((cleared.due_at, cleared.assignee_email), (None, None));
    s.delete_task(t.id).unwrap();
    assert!(s.get_task(t.id).is_err());
}

#[test]
fn move_reorder_complete_reopen_and_wip_is_advisory() {
    let (mut c, p) = setup();
    let a = task(&mut c, p, "a");
    let b = task(&mut c, p, "b");
    let d = task(&mut c, p, "d");
    let next = col(&mut c, p, ColumnKind::Next);
    let mut s = SqliteTaskStore::new(&mut c);
    s.update_column(
        next.id,
        ColumnPatch {
            wip_limit: Some(Some(1)),
            ..Default::default()
        },
    )
    .unwrap();
    let first = s.move_task(a.id, next.id, None).unwrap();
    assert!(!first.wip_exceeded);
    let second = s.move_task(b.id, next.id, Some(a.id)).unwrap();
    assert!(second.wip_exceeded, "reported, not enforced");
    let third = s.move_task(d.id, next.id, None).unwrap();
    assert!(third.wip_exceeded);
    let order = |s: &mut SqliteTaskStore, col| {
        s.list_tasks(&TaskFilter::default())
            .unwrap()
            .into_iter()
            .filter(|t| t.column_id == col)
            .map(|t| t.title)
            .collect::<Vec<_>>()
    };
    assert_eq!(order(&mut s, next.id), ["d", "a", "b"]);
    // A reorder rewrites only the moved row.
    let before: Vec<_> = [a.id, b.id]
        .iter()
        .map(|i| s.get_task(*i).unwrap().position)
        .collect();
    s.move_task(d.id, next.id, Some(b.id)).unwrap();
    assert_eq!(order(&mut s, next.id), ["a", "b", "d"]);
    let after: Vec<_> = [a.id, b.id]
        .iter()
        .map(|i| s.get_task(*i).unwrap().position)
        .collect();
    assert_eq!(before, after);
    assert!(s.list_columns(p).unwrap().iter().any(|c| c.over_wip));

    let done = s.complete_task(a.id).unwrap();
    assert!(done.completed_at.is_some());
    assert!(
        s.list_tasks(&TaskFilter::default())
            .unwrap()
            .iter()
            .all(|t| t.id != a.id)
    );
    let with_done = TaskFilter {
        include_done: true,
        ..Default::default()
    };
    assert!(
        s.list_tasks(&with_done)
            .unwrap()
            .iter()
            .any(|t| t.id == a.id)
    );
    let reopened = s.reopen_task(a.id).unwrap();
    assert_eq!((reopened.completed_at, reopened.column_id), (None, next.id));
    let log: Vec<_> = s
        .list_activity(a.id)
        .unwrap()
        .into_iter()
        .map(|x| x.kind)
        .collect();
    assert!(log.contains(&"completed".to_owned()) && log.contains(&"reopened".to_owned()));
}

#[test]
fn columns_reorder_collapse_and_delete_moves_tasks() {
    let (mut c, p) = setup();
    let t = task(&mut c, p, "x");
    let inbox = col(&mut c, p, ColumnKind::Inbox);
    let next = col(&mut c, p, ColumnKind::Next);
    let mut s = SqliteTaskStore::new(&mut c);
    let extra = s.create_column(p, "Review").unwrap();
    s.reorder_column(extra.id, None).unwrap();
    assert_eq!(s.list_columns(p).unwrap()[0].id, extra.id);
    s.reorder_column(extra.id, Some(inbox.id)).unwrap();
    assert_eq!(s.list_columns(p).unwrap()[1].id, extra.id);
    s.set_column_collapsed(extra.id, true).unwrap();
    assert!(
        s.list_columns(p)
            .unwrap()
            .iter()
            .any(|c| c.id == extra.id && c.collapsed)
    );
    s.delete_column(inbox.id, next.id).unwrap();
    assert_eq!(s.get_task(t.id).unwrap().column_id, next.id);
    assert!(s.delete_column(next.id, next.id).is_err());
}

#[test]
fn a_task_moves_to_another_projects_inbox() {
    let (mut c, p) = setup();
    let t = task(&mut c, p, "x");
    let done = col(&mut c, p, ColumnKind::Done);
    let mut s = SqliteTaskStore::new(&mut c);
    s.move_task(t.id, done.id, None).unwrap();
    assert!(s.get_task(t.id).unwrap().completed_at.is_some());
    let other = s.create_project("Other", "#000000").unwrap();
    s.move_task_to_project(t.id, other.id).unwrap();
    let moved = s.get_task(t.id).unwrap();
    assert_eq!(moved.project_id, other.id);
    assert!(moved.completed_at.is_none());
    let inbox = s
        .list_columns(other.id)
        .unwrap()
        .into_iter()
        .find(|c| c.kind == ColumnKind::Inbox)
        .unwrap();
    assert_eq!(moved.column_id, inbox.id);
    assert!(s.move_task_to_project(t.id, other.id).is_err());
    assert!(s.move_task_to_project(t.id, 9999).is_err());
}

#[test]
fn contexts_labels_checklist_and_counts() {
    let (mut c, p) = setup();
    let t = task(&mut c, p, "t");
    let u = task(&mut c, p, "u");
    let now = 1_000;
    let mut s = SqliteTaskStore::new(&mut c);
    let ctx = s.create_context("@computer").unwrap();
    assert_eq!(ctx.name, "computer");
    assert!(s.create_context("Computer").is_err());
    let lab = s.create_label("Urgent", "#f00").unwrap();
    s.set_task_labels(t.id, &[lab.id]).unwrap();
    s.update_task(
        t.id,
        TaskPatch {
            context_id: Some(Some(ctx.id)),
            due_at: Some(Some(now - 1)),
            ..Default::default()
        },
    )
    .unwrap();
    s.update_task(
        u.id,
        TaskPatch {
            due_at: Some(Some(now + 10)),
            ..Default::default()
        },
    )
    .unwrap();
    let i1 = s.add_checklist_item(t.id, "one").unwrap();
    s.add_checklist_item(t.id, "two").unwrap();
    s.update_checklist_item(i1.id, None, Some(true)).unwrap();
    let got = s.get_task(t.id).unwrap();
    assert_eq!((got.checklist_total, got.checklist_done), (2, 1));
    assert_eq!(got.label_ids, [lab.id]);
    let counts = s.counts(now).unwrap();
    assert_eq!((counts.inbox, counts.today, counts.upcoming), (2, 1, 1));
    assert_eq!(counts.per_project, [(p, 2)]);
    assert_eq!(counts.per_context, [(ctx.id, 1)]);
    assert_eq!(counts.per_label, [(lab.id, 1)]);
    let by_label = TaskFilter {
        label_id: Some(lab.id),
        ..Default::default()
    };
    assert_eq!(s.list_tasks(&by_label).unwrap().len(), 1);
    s.delete_context(ctx.id).unwrap();
    assert_eq!(s.get_task(t.id).unwrap().context_id, None);
    s.delete_label(lab.id).unwrap();
    assert!(s.get_task(t.id).unwrap().label_ids.is_empty());
    s.delete_checklist_item(i1.id).unwrap();
    assert_eq!(s.get_task(t.id).unwrap().checklist_total, 1);
}

fn seed_mail(c: &Connection, subject: &str, thread: i64, mid: &str) {
    c.execute(
        "INSERT OR IGNORE INTO accounts (id, email, provider, auth_kind, username, imap_host,
            imap_port, smtp_host, smtp_port, created_at)
         VALUES (1, 'me@test.dev', 'imap', 'password', 'me', 'h', 993, 'h', 587, 0)",
        [],
    )
    .unwrap();
    c.execute(
        "INSERT OR IGNORE INTO folders (id, account_id, imap_name, role) VALUES (1, 1, 'INBOX', 'inbox')",
        [],
    )
    .unwrap();
    c.execute(
        "INSERT OR IGNORE INTO threads (id, account_id, subject_norm) VALUES (?1, 1, 's')",
        [thread],
    )
    .unwrap();
    c.execute(
        "INSERT INTO messages (account_id, thread_id, folder_id, uid, message_id, subject,
            from_addr, to_json, cc_json, date, snippet)
         VALUES (1, ?1, 1, ?1, ?2, ?3, 'a@x.dev', '[]', '[]', 1, '')",
        rusqlite::params![thread, mid, subject],
    )
    .unwrap();
}

#[test]
fn links_survive_mail_moves_and_missing_mail_is_reported() {
    let (mut c, p) = setup();
    let t = task(&mut c, p, "follow up");
    seed_mail(&c, "Quarterly invoice", 1, "<m1@x>");
    let mut s = SqliteTaskStore::new(&mut c);
    let link = |mid: &str, thread| NewLink {
        kind: LinkKind::MailReceived,
        account_email: Some("me@test.dev".into()),
        thread_id: Some(thread),
        message_id: Some(mid.into()),
        event_uid: None,
        other_task_uid: None,
    };
    let l = s.add_link(t.id, link("<m1@x>", 1)).unwrap();
    s.add_link(t.id, link("<gone@x>", 99)).unwrap();
    assert_eq!(
        s.add_link(t.id, link("<m1@x>", 1)).unwrap().id,
        l.id,
        "no duplicates"
    );
    let found = s.list_links(t.id).unwrap();
    assert!(
        matches!(&found[0].target, LinkTarget::Mail { thread_id: 1, subject, from, date: 1, .. } if subject == "Quarterly invoice" && from == "a@x.dev")
    );
    assert!(matches!(found[1].target, LinkTarget::MailNotFound));
    assert!(matches!(&found[0].target, LinkTarget::Mail { to, .. } if to.is_empty()));

    // The thread id changes (mail moved/re-threaded): resolve by Message-ID.
    s.conn
        .execute(
            "INSERT INTO threads (id, account_id, subject_norm) VALUES (7, 1, 's')",
            [],
        )
        .unwrap();
    s.conn
        .execute(
            "UPDATE messages SET thread_id = 7 WHERE message_id = '<m1@x>'",
            [],
        )
        .unwrap();
    assert!(matches!(
        s.list_links(t.id).unwrap()[0].target,
        LinkTarget::Mail { thread_id: 7, .. }
    ));

    // Deleted mail leaves a "not found" link, not a broken task.
    s.conn.execute("DELETE FROM messages", []).unwrap();
    assert!(matches!(
        s.list_links(t.id).unwrap()[0].target,
        LinkTarget::MailNotFound
    ));
    assert_eq!(s.get_task(t.id).unwrap().link_count, 2);
    s.remove_link(l.id).unwrap();
    assert_eq!(s.list_links(t.id).unwrap().len(), 1);
}

#[test]
fn task_links_validate_and_resolve() {
    let (mut c, p) = setup();
    let a = task(&mut c, p, "a");
    let b = task(&mut c, p, "b");
    let mut s = SqliteTaskStore::new(&mut c);
    let to = |uid: &str| NewLink {
        kind: LinkKind::TaskBlocks,
        account_email: None,
        thread_id: None,
        message_id: None,
        event_uid: None,
        other_task_uid: Some(uid.into()),
    };
    assert!(s.add_link(a.id, to(&a.uid)).is_err());
    assert!(s.add_link(a.id, to("nope")).is_err());
    s.add_link(a.id, to(&b.uid)).unwrap();
    assert!(
        matches!(&s.list_links(a.id).unwrap()[0].target, LinkTarget::Task { title, .. } if title == "b")
    );
    s.delete_task(b.id).unwrap();
    assert!(matches!(
        s.list_links(a.id).unwrap()[0].target,
        LinkTarget::TaskNotFound
    ));
}

#[test]
fn dependencies_are_listed_as_prerequisite_first_and_loops_are_refused() {
    let (mut c, p) = setup();
    let a = task(&mut c, p, "a");
    let b = task(&mut c, p, "b");
    let d = task(&mut c, p, "d");
    let other = {
        let mut s = SqliteTaskStore::new(&mut c);
        s.create_project("Other", "#336699").unwrap()
    };
    let x = task(&mut c, other.id, "x");
    let mut s = SqliteTaskStore::new(&mut c);
    let link = |kind: LinkKind, uid: &str| NewLink {
        kind,
        account_email: None,
        thread_id: None,
        message_id: None,
        event_uid: None,
        other_task_uid: Some(uid.into()),
    };
    // "a blocks b" and "d depends on b" are both written prerequisite first.
    s.add_link(a.id, link(LinkKind::TaskBlocks, &b.uid))
        .unwrap();
    s.add_link(d.id, link(LinkKind::TaskDepends, &b.uid))
        .unwrap();
    // A link to a task of another project is not an edge of this project.
    s.add_link(a.id, link(LinkKind::TaskBlocks, &x.uid))
        .unwrap();
    let mut edges = s.list_dependencies(p).unwrap();
    edges.sort_unstable();
    assert_eq!(edges, vec![(a.id, b.id), (b.id, d.id)]);

    // d waits for b, which waits for a: a may not wait for d, in either wording.
    assert!(
        s.add_link(a.id, link(LinkKind::TaskDepends, &d.uid))
            .is_err()
    );
    assert!(
        s.add_link(d.id, link(LinkKind::TaskBlocks, &a.uid))
            .is_err()
    );
    assert!(
        s.add_link(b.id, link(LinkKind::TaskBlocks, &a.uid))
            .is_err()
    );
    // The same link again is not a loop, and a different order is fine.
    s.add_link(a.id, link(LinkKind::TaskBlocks, &b.uid))
        .unwrap();
    s.add_link(a.id, link(LinkKind::TaskBlocks, &d.uid))
        .unwrap();
    assert_eq!(s.list_dependencies(p).unwrap().len(), 3);
}

#[test]
fn text_search_covers_title_description_linked_subject_and_escapes_wildcards() {
    let (mut c, p) = setup();
    let a = task(&mut c, p, "Pay invoice");
    let b = task(&mut c, p, "Call");
    let d = task(&mut c, p, "100% done");
    seed_mail(&c, "Budget approval", 1, "<m@x>");
    let mut s = SqliteTaskStore::new(&mut c);
    s.update_task(
        b.id,
        TaskPatch {
            description: Some("about the roadmap".into()),
            ..Default::default()
        },
    )
    .unwrap();
    s.add_link(
        d.id,
        NewLink {
            kind: LinkKind::MailSent,
            account_email: Some("me@test.dev".into()),
            thread_id: None,
            message_id: Some("<m@x>".into()),
            event_uid: None,
            other_task_uid: None,
        },
    )
    .unwrap();
    let q = |s: &mut SqliteTaskStore, t: &str| {
        s.list_tasks(&TaskFilter {
            text: Some(t.into()),
            ..Default::default()
        })
        .unwrap()
        .into_iter()
        .map(|t| t.id)
        .collect::<Vec<_>>()
    };
    assert_eq!(q(&mut s, "INVOICE"), [a.id]);
    assert_eq!(q(&mut s, "roadmap"), [b.id]);
    assert_eq!(q(&mut s, "budget"), [d.id], "linked mail subject");
    assert_eq!(q(&mut s, "100%"), [d.id]);
    assert!(q(&mut s, "%").len() == 1, "% is literal");
}

#[test]
fn focus_lists() {
    let (mut c, p) = setup();
    let wait = col(&mut c, p, ColumnKind::Waiting);
    let some = col(&mut c, p, ColumnKind::Someday);
    let a = task(&mut c, p, "inbox");
    let b = task(&mut c, p, "waiting");
    let d = task(&mut c, p, "someday");
    let m = SqliteTaskStore::new(&mut c)
        .create_task(NewTask {
            project_id: p,
            title: "mail".into(),
            from_mail: true,
            ..Default::default()
        })
        .unwrap();
    let mut s = SqliteTaskStore::new(&mut c);
    s.move_task(b.id, wait.id, None).unwrap();
    s.move_task(d.id, some.id, None).unwrap();
    let f = |focus| TaskFilter {
        focus: Some(focus),
        ..Default::default()
    };
    let ids = |s: &mut SqliteTaskStore, focus| {
        s.list_tasks(&f(focus))
            .unwrap()
            .into_iter()
            .map(|t| t.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(&mut s, TaskFocus::Inbox), [a.id, m.id]);
    assert_eq!(ids(&mut s, TaskFocus::WaitingFor), [b.id]);
    assert_eq!(ids(&mut s, TaskFocus::Someday), [d.id]);
    assert_eq!(ids(&mut s, TaskFocus::FromEmail), [m.id]);
}

#[test]
fn every_mutation_stamps_logs_and_tombstones_purge() {
    let (mut c, p) = setup();
    let t = task(&mut c, p, "t");
    let mut s = SqliteTaskStore::new(&mut c);
    let state = |s: &SqliteTaskStore, id: i64| -> (String, i64, Option<i64>) {
        s.conn
            .query_row(
                "SELECT sync_state, updated_at, deleted_at FROM tasks WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap()
    };
    s.conn
        .execute(
            "UPDATE tasks SET sync_state = 'synced', updated_at = 0 WHERE id = ?1",
            [t.id],
        )
        .unwrap();
    s.update_task(
        t.id,
        TaskPatch {
            title: Some("t2".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let (st, upd, del) = state(&s, t.id);
    assert_eq!((st.as_str(), del), ("dirty", None));
    assert!(upd > 0);
    s.delete_task(t.id).unwrap();
    let (_, _, del) = state(&s, t.id);
    assert!(del.is_some(), "tombstone, not a hard delete");
    let ops: Vec<String> = s
        .conn
        .prepare("SELECT op FROM task_changes WHERE entity = 'task' ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(ops, ["create", "update", "delete"]);
    assert_eq!(s.purge_tombstones(0).unwrap(), 0, "not old enough");
    assert!(s.purge_tombstones(i64::MAX).unwrap() >= 1);
    let left: i64 = s
        .conn
        .query_row("SELECT COUNT(*) FROM tasks", [], |r| r.get(0))
        .unwrap();
    assert_eq!(left, 0);
}

#[test]
fn project_delete_tombstones_children_and_cross_project_moves_are_refused() {
    let (mut c, p) = setup();
    let t = task(&mut c, p, "t");
    let mut s = SqliteTaskStore::new(&mut c);
    let other = s.create_project("Work", "").unwrap();
    let other_col = s.list_columns(other.id).unwrap()[0].id;
    assert!(s.move_task(t.id, other_col, None).is_err());
    s.delete_project(p).unwrap();
    assert!(s.get_task(t.id).is_err());
    assert_eq!(s.list_projects().unwrap().len(), 1);
    assert!(s.list_columns(p).unwrap().is_empty());
}

#[test]
fn a_task_from_a_thread_links_the_newest_message() {
    let (mut c, p) = setup();
    seed_mail(&c, "Quarterly invoice", 1, "<old@x>");
    c.execute(
        "INSERT INTO messages (account_id, thread_id, folder_id, uid, message_id, subject,
            from_addr, to_json, cc_json, date, snippet)
         VALUES (1, 1, 1, 2, '<new@x>', 'Re: Quarterly invoice', 'a@x.dev', '[]', '[]', 5, '')",
        [],
    )
    .unwrap();
    let waiting = col(&mut c, p, ColumnKind::Waiting);
    let mut s = SqliteTaskStore::new(&mut c);
    let draft = |status| TaskDraft {
        title: None,
        project_id: None,
        status,
        due_at: Some(10),
        context_id: None,
        label_ids: vec![],
    };
    let task = s.create_from_thread(1, draft(ColumnKind::Waiting)).unwrap();
    assert_eq!(task.title, "Re: Quarterly invoice");
    assert_eq!(task.column_id, waiting.id);
    assert_eq!(task.source, TaskSource::Mail);
    assert_eq!((task.due_at, task.link_count), (Some(10), 1));
    let links = s.list_links(task.id).unwrap();
    assert_eq!(links[0].link.message_id.as_deref(), Some("<new@x>"));
    assert!(matches!(
        links[0].target,
        LinkTarget::Mail { thread_id: 1, .. }
    ));
    assert!(
        s.list_activity(task.id)
            .unwrap()
            .iter()
            .any(|a| a.kind == "from_mail" && a.text.contains("Quarterly invoice"))
    );

    // An edited title wins; a project without the status column uses its Inbox.
    let named = TaskDraft {
        title: Some("Pay it".into()),
        ..draft(ColumnKind::Custom)
    };
    let task = s.create_from_thread(1, named).unwrap();
    assert_eq!(task.title, "Pay it");

    assert!(matches!(
        s.create_from_thread(99, draft(ColumnKind::Inbox)),
        Err(crate::error::CoreError::NotFound(_))
    ));
    s.conn
        .execute(
            "UPDATE messages SET message_id = NULL WHERE thread_id = 1",
            [],
        )
        .unwrap();
    let before = s.list_tasks(&TaskFilter::default()).unwrap().len();
    assert!(s.create_from_thread(1, draft(ColumnKind::Inbox)).is_err());
    assert_eq!(s.list_tasks(&TaskFilter::default()).unwrap().len(), before);
}

#[test]
fn threads_report_their_task_status_and_whether_a_reply_is_awaited() {
    let (mut c, p) = setup();
    seed_mail(&c, "Invoice", 1, "<a@x>");
    seed_mail(&c, "Contract", 2, "<b@x>");
    seed_mail(&c, "Untouched", 3, "<c@x>");
    let waiting = col(&mut c, p, ColumnKind::Waiting);
    let mut s = SqliteTaskStore::new(&mut c);
    let draft = |status| TaskDraft {
        title: None,
        project_id: None,
        status,
        due_at: None,
        context_id: None,
        label_ids: vec![],
    };
    let invoice = s.create_from_thread(1, draft(ColumnKind::Waiting)).unwrap();
    s.create_from_thread(2, draft(ColumnKind::Next)).unwrap();

    let found = s.threads_with_tasks(None).unwrap();
    assert_eq!(found.len(), 2, "unlinked threads have no chip");
    let by = |id| found.iter().find(|t| t.thread_id == id).unwrap();
    assert_eq!(by(1).status, waiting.name);
    assert!(by(1).waiting_on_reply, "no reply yet");
    assert!(!by(2).waiting_on_reply, "not in Waiting for");
    assert_eq!(s.threads_with_tasks(Some(&[2])).unwrap().len(), 1);

    // A reply arrives after the task was made: no longer awaited.
    s.conn
        .execute(
            "INSERT INTO messages (account_id, thread_id, folder_id, uid, message_id, subject,
                from_addr, to_json, cc_json, date, snippet)
             VALUES (1, 1, 1, 9, '<r@x>', 'Re: Invoice', 'a@x.dev', '[]', '[]', ?1, '')",
            [crate::models::now_ms() + 60_000],
        )
        .unwrap();
    let found = s.threads_with_tasks(Some(&[1])).unwrap();
    assert!(!found[0].waiting_on_reply);
    assert_eq!(found[0].task_id, invoice.id);

    // A deleted task drops the chip.
    s.delete_task(invoice.id).unwrap();
    assert!(s.threads_with_tasks(Some(&[1])).unwrap().is_empty());
}

#[test]
fn a_reply_without_a_next_actions_column_leaves_the_task_and_says_why() {
    let (mut c, p) = setup();
    seed_mail(&c, "Invoice", 1, "<a@x>");
    let waiting = col(&mut c, p, ColumnKind::Waiting);
    let mut s = SqliteTaskStore::new(&mut c);
    let task = s
        .create_from_thread(
            1,
            TaskDraft {
                title: None,
                project_id: None,
                status: ColumnKind::Waiting,
                due_at: None,
                context_id: None,
                label_ids: vec![],
            },
        )
        .unwrap();
    s.update_task(
        task.id,
        TaskPatch {
            move_back_on_reply: Some(true),
            ..Default::default()
        },
    )
    .unwrap();
    s.conn
        .execute(
            "UPDATE task_columns SET deleted_at = 1 WHERE kind = 'next'",
            [],
        )
        .unwrap();
    s.conn
        .execute(
            "INSERT INTO messages (account_id, thread_id, folder_id, uid, message_id, subject,
                from_addr, to_json, cc_json, date, snippet)
             VALUES (1, 1, 1, 11, '<r1@x>', 'Re: x', 'a@x.dev', '[]', '[]', ?1, '')",
            rusqlite::params![crate::models::now_ms() + 60_000],
        )
        .unwrap();
    let replies = s.note_replies_detailed(&[1]).unwrap();
    assert_eq!(replies.len(), 1);
    assert!(!replies[0].moved_back);
    assert_eq!(s.get_task(task.id).unwrap().column_id, waiting.id);
    let log = s.list_activity(task.id).unwrap();
    assert!(
        log.iter()
            .any(|a| a.text.contains("no Next actions column"))
    );
    // Noted once: the same reply adds nothing the next time.
    assert!(s.note_replies(&[1]).unwrap().is_empty());
}

#[test]
fn a_reply_is_noted_once_and_moves_a_waiting_task_back_when_asked() {
    let (mut c, p) = setup();
    seed_mail(&c, "Invoice", 1, "<a@x>");
    seed_mail(&c, "Contract", 2, "<b@x>");
    let next = col(&mut c, p, ColumnKind::Next);
    let waiting = col(&mut c, p, ColumnKind::Waiting);
    let mut s = SqliteTaskStore::new(&mut c);
    let draft = || TaskDraft {
        title: None,
        project_id: None,
        status: ColumnKind::Waiting,
        due_at: None,
        context_id: None,
        label_ids: vec![],
    };
    let moves = s.create_from_thread(1, draft()).unwrap();
    let stays = s.create_from_thread(2, draft()).unwrap();
    s.update_task(
        moves.id,
        TaskPatch {
            move_back_on_reply: Some(true),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(s.get_task(moves.id).unwrap().move_back_on_reply);
    assert!(!s.get_task(stays.id).unwrap().move_back_on_reply);

    // Nothing has come in yet.
    assert!(s.note_replies(&[1, 2]).unwrap().is_empty());

    let later = crate::models::now_ms() + 60_000;
    for (thread, uid, mid) in [(1_i64, 11_i64, "<r1@x>"), (2, 12, "<r2@x>")] {
        s.conn
            .execute(
                "INSERT INTO messages (account_id, thread_id, folder_id, uid, message_id, subject,
                    from_addr, to_json, cc_json, date, snippet)
                 VALUES (1, ?1, 1, ?2, ?3, 'Re: x', 'a@x.dev', '[]', '[]', ?4, '')",
                rusqlite::params![thread, uid, mid, later],
            )
            .unwrap();
    }
    // Only the threads named in the call are looked at.
    assert_eq!(s.note_replies(&[1]).unwrap(), vec![moves.id]);
    let moved = s.get_task(moves.id).unwrap();
    assert_eq!(moved.column_id, next.id, "moved back to Next actions");
    let log = s.list_activity(moves.id).unwrap();
    assert!(
        log.iter()
            .any(|a| a.kind == "reply" && a.text.contains("Re: x"))
    );
    assert!(log.iter().any(|a| a.text.starts_with("Moved back")));

    // The other task only gets the note; it was not asked to move.
    assert_eq!(s.note_replies(&[2]).unwrap(), vec![stays.id]);
    assert_eq!(s.get_task(stays.id).unwrap().column_id, waiting.id);

    // Both tasks show a "reply received" pill until they are completed.
    let mut replied = s.replied_tasks().unwrap();
    replied.sort();
    assert_eq!(replied, vec![moves.id, stays.id]);
    s.complete_task(stays.id).unwrap();
    assert_eq!(s.replied_tasks().unwrap(), vec![moves.id]);

    // The same reply is not noted twice.
    assert!(s.note_replies(&[1, 2]).unwrap().is_empty());
    let replies = |s: &mut SqliteTaskStore, id| {
        s.list_activity(id)
            .unwrap()
            .iter()
            .filter(|a| a.kind == "reply")
            .count()
    };
    assert_eq!(
        (replies(&mut s, moves.id), replies(&mut s, stays.id)),
        (1, 1)
    );
}

#[test]
fn a_quick_capture_stays_marked_until_it_leaves_the_inbox() {
    let (mut c, p) = setup();
    let next = col(&mut c, p, ColumnKind::Next);
    let inbox = col(&mut c, p, ColumnKind::Inbox);
    let mut s = SqliteTaskStore::new(&mut c);
    let make = |s: &mut SqliteTaskStore, title: &str, column: i64, quick: bool| {
        s.create_task(NewTask {
            project_id: p,
            column_id: Some(column),
            title: title.into(),
            quick_capture: quick,
            ..Default::default()
        })
        .unwrap()
    };
    let captured = make(&mut s, "Call the bank", inbox.id, true);
    assert!(captured.quick_capture);
    assert!(!make(&mut s, "Planned", inbox.id, false).quick_capture);
    // Only the Inbox can hold an unprocessed capture.
    assert!(!make(&mut s, "Straight to Next", next.id, true).quick_capture);

    // Moving it inside the Inbox keeps the mark; leaving the Inbox clears it.
    s.move_task(captured.id, inbox.id, None).unwrap();
    assert!(s.get_task(captured.id).unwrap().quick_capture);
    s.move_task(captured.id, next.id, None).unwrap();
    assert!(!s.get_task(captured.id).unwrap().quick_capture);
    // Back in the Inbox it is an ordinary task now.
    s.move_task(captured.id, inbox.id, None).unwrap();
    assert!(!s.get_task(captured.id).unwrap().quick_capture);
}

#[test]
fn a_hand_set_percent_is_kept_validated_and_clearable() {
    let (mut c, p) = setup();
    let mut s = SqliteTaskStore::new(&mut c);
    let task = plain_task(&mut s, p, "Write the report");
    assert_eq!(task.percent, None);
    let set = |s: &mut SqliteTaskStore, v: Option<i64>| {
        s.update_task(
            task.id,
            TaskPatch {
                percent: Some(v),
                ..Default::default()
            },
        )
    };
    assert_eq!(set(&mut s, Some(65)).unwrap().percent, Some(65));
    assert!(set(&mut s, Some(101)).is_err());
    assert!(set(&mut s, Some(-1)).is_err());
    assert_eq!(s.get_task(task.id).unwrap().percent, Some(65));
    assert_eq!(set(&mut s, None).unwrap().percent, None);
}

fn plain_task(s: &mut SqliteTaskStore, p: i64, title: &str) -> Task {
    s.create_task(NewTask {
        project_id: p,
        title: title.into(),
        ..Default::default()
    })
    .unwrap()
}

#[test]
fn a_sent_email_is_linked_and_the_task_moves_as_chosen() {
    let (mut c, p) = setup();
    seed_mail(&c, "Quarterly invoice", 1, "<sent@x>");
    let waiting = col(&mut c, p, ColumnKind::Waiting);
    let mut s = SqliteTaskStore::new(&mut c);
    let sent = || SentMail {
        account_email: "me@test.dev".into(),
        thread_id: 1,
        message_id: "<sent@x>".into(),
    };

    let a = plain_task(&mut s, p, "Ask about the invoice");
    let after = s
        .record_sent(a.id, sent(), AfterSend::Waiting, Some(1_000))
        .unwrap();
    assert_eq!(after.column_id, waiting.id);
    assert_eq!(after.follow_up_at, Some(1_000));
    assert_eq!(after.link_count, 1);
    let links = s.list_links(a.id).unwrap();
    assert_eq!(links[0].link.kind, LinkKind::MailSent);
    assert!(matches!(
        links[0].target,
        LinkTarget::Mail { thread_id: 1, .. }
    ));
    let log = s.list_activity(a.id).unwrap();
    assert!(log.iter().any(|x| x.kind == "sent"));
    assert!(
        log.iter()
            .any(|x| x.text.starts_with("Moved to Waiting for"))
    );

    // Keep leaves the task alone and no follow-up is set without a time.
    let b = plain_task(&mut s, p, "FYI mail");
    let kept = s.record_sent(b.id, sent(), AfterSend::Keep, None).unwrap();
    assert_eq!((kept.column_id, kept.follow_up_at), (b.column_id, None));

    // Done completes it.
    let d = plain_task(&mut s, p, "Last mail");
    let done = s.record_sent(d.id, sent(), AfterSend::Done, None).unwrap();
    assert!(done.completed_at.is_some());

    // Nothing changes when the message cannot be linked.
    let e = plain_task(&mut s, p, "No id");
    let bad = SentMail {
        message_id: "  ".into(),
        ..sent()
    };
    assert!(
        s.record_sent(e.id, bad, AfterSend::Waiting, Some(5))
            .is_err()
    );
    let unchanged = s.get_task(e.id).unwrap();
    assert_eq!(
        (unchanged.column_id, unchanged.link_count),
        (e.column_id, 0)
    );
}

#[test]
fn a_reply_to_a_task_mail_is_noted_and_moves_the_task_back() {
    let (mut c, p) = setup();
    let next = col(&mut c, p, ColumnKind::Next);
    let waiting = col(&mut c, p, ColumnKind::Waiting);
    seed_mail(&c, "Quarterly invoice", 1, "<sent@x>");
    let mut s = SqliteTaskStore::new(&mut c);
    let task = plain_task(&mut s, p, "Chase the invoice");
    s.update_task(
        task.id,
        TaskPatch {
            move_back_on_reply: Some(true),
            ..Default::default()
        },
    )
    .unwrap();
    let sent = SentMail {
        account_email: "me@test.dev".into(),
        thread_id: 1,
        message_id: "<sent@x>".into(),
    };
    s.record_sent(task.id, sent, AfterSend::Waiting, None)
        .unwrap();
    assert_eq!(s.get_task(task.id).unwrap().column_id, waiting.id);
    assert!(s.note_replies(&[1]).unwrap().is_empty(), "no reply yet");

    s.conn
        .execute(
            "INSERT INTO messages (account_id, thread_id, folder_id, uid, message_id, subject,
                from_addr, to_json, cc_json, date, snippet)
             VALUES (1, 1, 1, 22, '<reply@x>', 'Re: Quarterly invoice', 'a@x.dev', '[]', '[]', ?1, '')",
            [crate::models::now_ms() + 5_000],
        )
        .unwrap();
    assert_eq!(
        s.note_replies_detailed(&[1]).unwrap(),
        vec![RepliedTask {
            task_id: task.id,
            title: "Chase the invoice".into(),
            subject: "Re: Quarterly invoice".into(),
            moved_back: true,
        }]
    );
    assert_eq!(s.get_task(task.id).unwrap().column_id, next.id);
    assert!(
        s.list_activity(task.id)
            .unwrap()
            .iter()
            .any(|a| a.kind == "reply" && a.text.contains("Re: Quarterly invoice"))
    );
}

#[test]
fn a_due_follow_up_is_announced_once_until_the_time_changes() {
    let (mut c, p) = setup();
    seed_mail(&c, "Quarterly invoice", 1, "<sent@x>");
    let mut s = SqliteTaskStore::new(&mut c);
    let task = plain_task(&mut s, p, "Chase the invoice");
    let sent = SentMail {
        account_email: "me@test.dev".into(),
        thread_id: 1,
        message_id: "<sent@x>".into(),
    };
    let follow_up = crate::models::now_ms() + 10_000;
    s.record_sent(task.id, sent, AfterSend::Waiting, Some(follow_up))
        .unwrap();

    assert!(
        s.note_follow_ups_due(follow_up - 1).unwrap().is_empty(),
        "not due"
    );
    let due = s.note_follow_ups_due(follow_up + 1).unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].task_id, task.id);
    assert_eq!(due[0].title, "Chase the invoice");
    assert!(
        s.note_follow_ups_due(follow_up + 2).unwrap().is_empty(),
        "announced once"
    );
    assert!(
        s.list_activity(task.id)
            .unwrap()
            .iter()
            .any(|a| a.kind == "follow_up")
    );

    // A new follow-up time is announced again when it passes.
    let later = follow_up + 3 * 86_400_000;
    s.update_task(
        task.id,
        TaskPatch {
            follow_up_at: Some(Some(later)),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(s.note_follow_ups_due(later - 1).unwrap().is_empty());
    assert_eq!(s.note_follow_ups_due(later + 1).unwrap().len(), 1);
}

#[tokio::test]
async fn a_reply_announces_itself_on_the_event_bus() {
    let tmp = tempfile::tempdir().unwrap();
    let core = crate::Core::start(crate::Paths::for_tests(tmp.path()))
        .await
        .unwrap();
    core.tasks_open().await.unwrap();
    let task_id = core
        .db
        .write(|conn| {
            seed_mail(conn, "Quarterly invoice", 1, "<sent@x>");
            let mut s = SqliteTaskStore::new(conn);
            let p = s.list_projects()?[0].id;
            let task = plain_task(&mut s, p, "Chase the invoice");
            let sent = SentMail {
                account_email: "me@test.dev".into(),
                thread_id: 1,
                message_id: "<sent@x>".into(),
            };
            s.record_sent(task.id, sent, AfterSend::Waiting, None)?;
            conn.execute(
                "INSERT INTO messages (account_id, thread_id, folder_id, uid, message_id, subject,
                    from_addr, to_json, cc_json, date, snippet)
                 VALUES (1, 1, 1, 22, '<reply@x>', 'Re: Quarterly invoice', 'a@x.dev', '[]', '[]', ?1, '')",
                [crate::models::now_ms() + 5_000],
            )?;
            Ok(task.id)
        })
        .await
        .unwrap();

    let mut events = core.bus.subscribe();
    assert_eq!(
        core.task_note_replies(vec![1]).await.unwrap(),
        vec![task_id]
    );
    let announced = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let Ok(crate::events::CoreEvent::TaskReplyReceived {
                task_id,
                title,
                subject,
                ..
            }) = events.recv().await
            {
                break (task_id, title, subject);
            }
        }
    })
    .await
    .expect("TaskReplyReceived");
    assert_eq!(
        announced,
        (
            task_id,
            "Chase the invoice".into(),
            "Re: Quarterly invoice".into()
        )
    );
    // The same reply is never announced twice.
    assert!(core.task_note_replies(vec![1]).await.unwrap().is_empty());
}

#[test]
fn an_unanswered_follow_up_lists_the_task_under_today() {
    let (mut c, p) = setup();
    seed_mail(&c, "Quarterly invoice", 1, "<sent@x>");
    let mut s = SqliteTaskStore::new(&mut c);
    let task = plain_task(&mut s, p, "Chase the invoice");
    let sent = SentMail {
        account_email: "me@test.dev".into(),
        thread_id: 1,
        message_id: "<sent@x>".into(),
    };
    let follow_up = crate::models::now_ms() + 10_000;
    s.record_sent(task.id, sent, AfterSend::Waiting, Some(follow_up))
        .unwrap();
    let today = |s: &mut SqliteTaskStore, end: i64| {
        let list = s
            .list_tasks(&TaskFilter {
                focus: Some(TaskFocus::Today),
                today_end_ms: end,
                ..Default::default()
            })
            .unwrap();
        (list.len(), s.counts(end).unwrap().today)
    };

    assert_eq!(today(&mut s, follow_up - 1), (0, 0), "not due yet");
    assert!(s.no_reply_days(follow_up - 1).unwrap().is_empty());
    let three_days = follow_up + 3 * 86_400_000;
    assert_eq!(s.no_reply_days(three_days).unwrap(), vec![(task.id, 3)]);
    assert_eq!(
        today(&mut s, follow_up),
        (1, 1),
        "follow-up time reached, no reply"
    );

    // A reply after the mail was sent: no follow-up is needed.
    s.conn
        .execute(
            "INSERT INTO messages (account_id, thread_id, folder_id, uid, message_id, subject,
                from_addr, to_json, cc_json, date, snippet)
             VALUES (1, 1, 1, 21, '<reply@x>', 'Re: Quarterly invoice', 'a@x.dev', '[]', '[]', ?1, '')",
            [crate::models::now_ms() + 5_000],
        )
        .unwrap();
    assert_eq!(today(&mut s, follow_up + 1), (0, 0), "answered");
    assert!(s.no_reply_days(three_days).unwrap().is_empty(), "answered");

    // A task due today still shows on its own account, and counts once.
    s.update_task(
        task.id,
        TaskPatch {
            due_at: Some(Some(follow_up)),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(today(&mut s, follow_up + 1), (1, 1));
}

#[tokio::test]
async fn a_delivered_draft_is_linked_to_its_task_with_a_follow_up_time() {
    let tmp = tempfile::tempdir().unwrap();
    let core = crate::Core::start(crate::Paths::for_tests(tmp.path()))
        .await
        .unwrap();
    core.tasks_open().await.unwrap();
    let (task_id, draft_id) = core
        .db
        .write(|conn: &mut Connection| {
            seed_mail(conn, "Quarterly invoice", 1, "<sent@x>");
            let draft: i64 = conn.query_row("SELECT MAX(id) FROM messages", [], |r| r.get(0))?;
            let mut s = SqliteTaskStore::new(conn);
            let p = s.list_projects()?[0].id;
            let t = plain_task(&mut s, p, "Ask about the invoice");
            Ok((t.id, draft))
        })
        .await
        .unwrap();

    let before = crate::models::now_ms();
    let task = core
        .task_link_sent_draft(task_id, draft_id, AfterSend::Waiting, Some(2))
        .await
        .unwrap();
    assert_eq!(task.link_count, 1);
    let follow_up = task.follow_up_at.unwrap();
    assert!(follow_up >= before + 2 * 86_400_000);

    // A draft that never got a Message-ID is refused and changes nothing.
    let bare = core
        .db
        .write(|conn| {
            conn.execute("UPDATE messages SET message_id = NULL", [])?;
            Ok(())
        })
        .await;
    bare.unwrap();
    assert!(
        core.task_link_sent_draft(task_id, draft_id, AfterSend::Done, None)
            .await
            .is_err()
    );
    assert_eq!(core.task_get(task_id).await.unwrap().link_count, 1);
}

#[tokio::test]
async fn a_queued_send_links_and_announces_once_delivery_is_confirmed() {
    let tmp = tempfile::tempdir().unwrap();
    let core = crate::Core::start(crate::Paths::for_tests(tmp.path()))
        .await
        .unwrap();
    core.tasks_open().await.unwrap();
    let (task_id, queued) = core
        .db
        .write(|conn: &mut Connection| {
            seed_mail(conn, "Quarterly invoice", 1, "<sent@x>");
            let draft: i64 = conn.query_row("SELECT MAX(id) FROM messages", [], |r| r.get(0))?;
            let action = crate::db::repo::actions::enqueue(
                conn,
                1,
                "send",
                Some(draft),
                Some(1),
                &serde_json::json!({}),
                None,
            )?;
            let mut s = SqliteTaskStore::new(conn);
            let p = s.list_projects()?[0].id;
            let t = plain_task(&mut s, p, "Ask about the invoice");
            Ok((
                t.id,
                crate::models::QueueSendResult {
                    action_id: action,
                    draft_id: draft,
                    dispatch_at: 0,
                },
            ))
        })
        .await
        .unwrap();

    let mut events = core.bus.subscribe();
    let step = core
        .task_checklist_add(task_id, "Send the invoice".into())
        .await
        .unwrap()
        .id;
    core.task_link_after_send(
        &queued,
        task_id,
        AfterSend::Waiting,
        Some(2),
        None,
        Some(step),
    );

    // Still queued: nothing is linked and nothing is announced.
    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    assert_eq!(core.task_get(task_id).await.unwrap().link_count, 0);
    assert!(!core.task_checklist(task_id).await.unwrap()[0].done);
    assert!(!matches!(
        events.try_recv(),
        Ok(crate::events::CoreEvent::TaskMailSent { .. })
    ));

    let action = queued.action_id;
    core.db
        .write(move |conn| {
            conn.execute(
                "UPDATE pending_actions SET state = 'done' WHERE id = ?1",
                [action],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let title = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if let Ok(crate::events::CoreEvent::TaskMailSent {
                title,
                after,
                follow_up_days,
                event_booked,
            }) = events.recv().await
            {
                assert_eq!(after, AfterSend::Waiting);
                assert_eq!(follow_up_days, Some(2));
                assert!(!event_booked);
                break title;
            }
        }
    })
    .await
    .expect("TaskMailSent after delivery");
    assert_eq!(title, "Ask about the invoice");
    assert_eq!(core.task_get(task_id).await.unwrap().link_count, 1);
    // The chosen checklist step is ticked once the mail is out, not before.
    assert!(core.task_checklist(task_id).await.unwrap()[0].done);
}

#[tokio::test]
async fn a_follow_up_event_is_booked_and_linked_to_the_task() {
    let tmp = tempfile::tempdir().unwrap();
    let core = crate::Core::start(crate::Paths::for_tests(tmp.path()))
        .await
        .unwrap();
    core.tasks_open().await.unwrap();
    let task_id = core
        .db
        .write(|conn: &mut Connection| {
            let mut s = SqliteTaskStore::new(conn);
            let p = s.list_projects()?[0].id;
            Ok(plain_task(&mut s, p, "Ask about the invoice").id)
        })
        .await
        .unwrap();

    // No follow-up time yet: nothing is booked.
    assert!(
        core.task_create_follow_up_event(task_id, 0, None)
            .await
            .is_err()
    );

    let at = crate::models::now_ms() + 86_400_000;
    core.task_update(
        task_id,
        TaskPatch {
            follow_up_at: Some(Some(at)),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let task = core
        .task_create_follow_up_event(task_id, 0, None)
        .await
        .unwrap();
    assert_eq!(task.link_count, 1);
    let events = core.list_events(at - 1, at + 1).await.unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0].summary.as_deref(),
        Some("Follow up: Ask about the invoice")
    );
}

#[tokio::test]
async fn a_task_made_from_an_event_is_due_at_its_start_and_linked() {
    let tmp = tempfile::tempdir().unwrap();
    let core = crate::Core::start(crate::Paths::for_tests(tmp.path()))
        .await
        .unwrap();
    core.tasks_open().await.unwrap();
    let at = crate::models::now_ms() + 86_400_000;
    let event = core
        .create_event(crate::models::CreateEventArgs {
            account_id: 0,
            calendar_id: None,
            summary: "Budget review".into(),
            description: None,
            location: None,
            join_url: None,
            starts_at: at,
            ends_at: at + 1_800_000,
            all_day: false,
            attendees: Vec::new(),
        })
        .await
        .unwrap();
    let task = core.task_create_from_event(event.id).await.unwrap();
    assert_eq!(task.title, "Budget review");
    assert_eq!(task.due_at, Some(at));
    assert_eq!(task.link_count, 1);
    let links = core.task_links(task.id).await.unwrap();
    assert!(matches!(links[0].target, LinkTarget::Event));
    assert!(core.task_create_from_event(9_999).await.is_err());
}

#[tokio::test]
async fn a_mail_is_linked_to_a_task_by_part_of_its_subject() {
    let tmp = tempfile::tempdir().unwrap();
    let core = crate::Core::start(crate::Paths::for_tests(tmp.path()))
        .await
        .unwrap();
    core.tasks_open().await.unwrap();
    let task_id = core
        .db
        .write(|conn: &mut Connection| {
            seed_mail(conn, "Quarterly invoice", 1, "<q@x>");
            seed_mail(conn, "100% done_", 2, "<d@x>");
            let mut s = SqliteTaskStore::new(conn);
            let p = s.list_projects()?[0].id;
            Ok(plain_task(&mut s, p, "Pay it").id)
        })
        .await
        .unwrap();

    let link = core
        .task_link_mail_by_subject(task_id, "invoice".into())
        .await
        .unwrap();
    assert_eq!(link.thread_id, Some(1));
    // Linking the same mail again changes nothing.
    core.task_link_mail_by_subject(task_id, "INVOICE".into())
        .await
        .unwrap();
    assert_eq!(core.task_get(task_id).await.unwrap().link_count, 1);
    // `%` and `_` are plain characters, not wildcards.
    assert_eq!(
        core.task_link_mail_by_subject(task_id, "100% done_".into())
            .await
            .unwrap()
            .thread_id,
        Some(2)
    );
    assert!(
        core.task_link_mail_by_subject(task_id, "%".into())
            .await
            .is_ok()
    );
    assert!(
        core.task_link_mail_by_subject(task_id, "no such subject".into())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn empty_columns_can_be_collapsed_in_one_go() {
    let tmp = tempfile::tempdir().unwrap();
    let core = crate::Core::start(crate::Paths::for_tests(tmp.path()))
        .await
        .unwrap();
    core.tasks_open().await.unwrap();
    let project = core.task_projects().await.unwrap()[0].id;
    let columns = core.task_columns(project).await.unwrap();
    let busy = columns[0].id;
    core.task_create(NewTask {
        project_id: project,
        column_id: Some(busy),
        title: "Only task".into(),
        ..Default::default()
    })
    .await
    .unwrap();
    let already = columns.iter().filter(|c| c.collapsed).count();
    let collapsed = core.task_collapse_empty(project).await.unwrap();
    assert_eq!(collapsed, columns.len() - 1 - already);
    let after = core.task_columns(project).await.unwrap();
    assert!(!after.iter().find(|c| c.id == busy).unwrap().collapsed);
    assert_eq!(
        after.iter().filter(|c| c.collapsed).count(),
        columns.len() - 1
    );
    // Nothing left to collapse the second time.
    assert_eq!(core.task_collapse_empty(project).await.unwrap(), 0);
}

#[test]
fn an_export_imports_into_another_database_and_twice_changes_nothing() {
    let (mut source, p) = setup();
    let waiting = col(&mut source, p, ColumnKind::Waiting).id;
    let mut s = SqliteTaskStore::new(&mut source);
    let context = s.create_context("computer").unwrap();
    let label = s.create_label("finance", "#ff8800").unwrap();
    let open = s
        .create_task(NewTask {
            project_id: p,
            column_id: Some(waiting),
            title: "Ask about the invoice".into(),
            description: "Total and VAT.".into(),
            due_at: Some(1_800_000_000_000),
            priority: 2,
            context_id: Some(context.id),
            label_ids: vec![label.id],
            ..Default::default()
        })
        .unwrap();
    let first = s.add_checklist_item(open.id, "Find the number").unwrap();
    s.add_checklist_item(open.id, "Write the mail").unwrap();
    s.update_checklist_item(first.id, None, Some(true)).unwrap();
    let finished = plain_task(&mut s, p, "Book the room");
    s.complete_task(finished.id).unwrap();
    let export = s.export_all(1).unwrap();
    let json = serde_json::to_string(&export).unwrap();

    let (mut target, _) = setup();
    let parsed: transfer::TaskExport = serde_json::from_str(&json).unwrap();
    let mut t = SqliteTaskStore::new(&mut target);
    let report = t.import_all(&parsed).unwrap();
    assert_eq!(report.tasks_created, 2);
    assert_eq!(report.tasks_skipped, 0);
    assert_eq!(report.projects_created, 0);

    let project = t.list_projects().unwrap()[0].id;
    let tasks = t
        .list_tasks(&TaskFilter {
            project_id: Some(project),
            include_done: true,
            ..Default::default()
        })
        .unwrap();
    let imported = tasks
        .iter()
        .find(|x| x.title == "Ask about the invoice")
        .unwrap();
    assert_eq!(imported.description, "Total and VAT.");
    assert_eq!(imported.due_at, Some(1_800_000_000_000));
    assert_eq!(imported.priority, 2);
    assert_eq!((imported.checklist_total, imported.checklist_done), (2, 1));
    let columns = t.list_columns(project).unwrap();
    let column = columns.iter().find(|c| c.id == imported.column_id).unwrap();
    assert_eq!(column.kind, ColumnKind::Waiting);
    assert_eq!(
        t.list_contexts()
            .unwrap()
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>(),
        ["computer"]
    );
    assert_eq!(imported.label_ids.len(), 1);
    let done = tasks.iter().find(|x| x.title == "Book the room").unwrap();
    assert!(done.completed_at.is_some());

    // The same file again adds nothing.
    let again = t.import_all(&parsed).unwrap();
    assert_eq!(again.tasks_created, 0);
    assert_eq!(again.tasks_skipped, 2);
}

#[test]
fn an_import_creates_missing_projects_and_columns_and_rejects_other_versions() {
    let (mut c, _) = setup();
    let mut s = SqliteTaskStore::new(&mut c);
    let export = transfer::TaskExport {
        app: "rustmail".into(),
        version: transfer::EXPORT_VERSION,
        exported_at: 0,
        projects: vec![transfer::ExportProject {
            name: "Move house".into(),
            colour: "#3366ff".into(),
            columns: vec![transfer::ExportColumn {
                name: "Boxes".into(),
                kind: ColumnKind::Custom,
            }],
            tasks: vec![transfer::ExportTask {
                title: "Pack the kitchen".into(),
                description: String::new(),
                column: "Boxes".into(),
                due_at: None,
                start_at: None,
                priority: 9,
                context: None,
                assignee_email: None,
                assignee_name: None,
                labels: Vec::new(),
                checklist: Vec::new(),
                completed_at: None,
                percent: Some(40),
                co_assignees: vec![("di@example.org".into(), Some("Di".into()))],
                mail_links: Vec::new(),
            }],
        }],
    };
    let report = s.import_all(&export).unwrap();
    assert_eq!(report.projects_created, 1);
    assert_eq!(report.tasks_created, 1);
    let project = s
        .list_projects()
        .unwrap()
        .into_iter()
        .find(|p| p.name == "Move house")
        .unwrap();
    let columns = s.list_columns(project.id).unwrap();
    assert!(columns.iter().any(|c| c.name == "Boxes"));
    let task = &s
        .list_tasks(&TaskFilter {
            project_id: Some(project.id),
            include_done: true,
            ..Default::default()
        })
        .unwrap()[0];
    // An out-of-range priority is clamped, not stored as given.
    assert_eq!(task.priority, 3);
    assert_eq!(task.percent, Some(40));
    // The other people on the task travel with it.
    assert_eq!(
        s.list_co_assignees().unwrap(),
        vec![(
            task.id,
            "di@example.org".to_string(),
            Some("Di".to_string())
        )]
    );

    let mut wrong = export;
    wrong.version = 99;
    assert!(s.import_all(&wrong).is_err());
}

#[test]
fn due_today_is_announced_once_a_day_even_when_nothing_is_due() {
    let (mut c, p) = setup();
    let mut s = SqliteTaskStore::new(&mut c);
    let end_of_day = 2_000_000_000_000;
    // Nothing due: the day is used up and the first check reports nothing.
    assert_eq!(s.note_due_today(end_of_day, "2026-10-27").unwrap(), None);
    s.create_task(NewTask {
        project_id: p,
        title: "Pay the rent".into(),
        due_at: Some(end_of_day - 1000),
        ..Default::default()
    })
    .unwrap();
    // A task added later the same day does not start an announcement.
    assert_eq!(s.note_due_today(end_of_day, "2026-10-27").unwrap(), None);
    // The next day announces what is listed under Today, once.
    assert_eq!(s.note_due_today(end_of_day, "2026-10-28").unwrap(), Some(1));
    assert_eq!(s.note_due_today(end_of_day, "2026-10-28").unwrap(), None);
}

#[test]
fn the_task_views_list_conversations_with_open_and_waiting_tasks() {
    use crate::db::repo::threads::{ListArgs, count};
    use crate::models::View;

    let (mut c, p) = setup();
    seed_mail(&c, "Quarterly invoice", 1, "<sent@x>");
    seed_mail(&c, "Unrelated", 2, "<other@x>");
    let counts = |c: &Connection, view: View| {
        count(
            c,
            &ListArgs {
                view,
                tab: None,
                account_id: None,
                folder_id: None,
                cursor: None,
                limit: 50,
            },
        )
        .unwrap()
    };
    assert_eq!(counts(&c, View::WithTasks), 0);
    assert_eq!(counts(&c, View::WaitingOnReply), 0);

    let mut s = SqliteTaskStore::new(&mut c);
    let task = plain_task(&mut s, p, "Chase the invoice");
    let sent = SentMail {
        account_email: "me@test.dev".into(),
        thread_id: 1,
        message_id: "<sent@x>".into(),
    };
    s.record_sent(task.id, sent, AfterSend::Waiting, None)
        .unwrap();
    assert_eq!(counts(&c, View::WithTasks), 1);
    assert_eq!(counts(&c, View::WaitingOnReply), 1);

    // An answer arrives: still a task conversation, no longer waiting.
    c.execute(
        "INSERT INTO messages (account_id, thread_id, folder_id, uid, message_id, subject,
            from_addr, to_json, cc_json, date, snippet)
         VALUES (1, 1, 1, 22, '<reply@x>', 'Re: Quarterly invoice', 'a@x.dev', '[]', '[]', ?1, '')",
        [crate::models::now_ms() + 5_000],
    )
    .unwrap();
    assert_eq!(counts(&c, View::WithTasks), 1);
    assert_eq!(counts(&c, View::WaitingOnReply), 0);

    // Done tasks drop out of both views.
    let mut s = SqliteTaskStore::new(&mut c);
    s.complete_task(task.id).unwrap();
    assert_eq!(counts(&c, View::WithTasks), 0);
}

#[test]
fn a_simple_project_starts_with_four_columns_and_tasks_still_land_somewhere() {
    let (mut c, _) = setup();
    let mut s = SqliteTaskStore::new(&mut c);
    let full = s.create_project("Full", "").unwrap();
    let simple = s
        .create_project_with("Simple", "", ColumnSet::Simple)
        .unwrap();
    let kinds = |s: &mut SqliteTaskStore, id| -> Vec<ColumnKind> {
        s.list_columns(id).unwrap().iter().map(|c| c.kind).collect()
    };
    assert_eq!(kinds(&mut s, full.id).len(), 6);
    assert_eq!(
        kinds(&mut s, simple.id),
        vec![
            ColumnKind::Inbox,
            ColumnKind::Next,
            ColumnKind::Waiting,
            ColumnKind::Done
        ]
    );
    assert_eq!(ColumnSet::from_setting("simple"), ColumnSet::Simple);
    assert_eq!(ColumnSet::from_setting("anything"), ColumnSet::Full);
    // A task whose wanted column kind is missing is still created.
    let task = s
        .create_task(NewTask {
            project_id: simple.id,
            column_id: None,
            title: "t".into(),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(task.project_id, simple.id);
}

#[test]
fn the_first_recipient_is_named_with_a_count_of_the_others() {
    use super::store::first_recipient;
    assert_eq!(first_recipient("[]"), "");
    assert_eq!(first_recipient("not json"), "");
    assert_eq!(
        first_recipient(r#"[{"name":null,"email":"a@x.dev"}]"#),
        "a@x.dev"
    );
    assert_eq!(
        first_recipient(
            r#"[{"name":" Ana ","email":"a@x.dev"},{"name":null,"email":"b@x.dev"},{"name":null,"email":"c@x.dev"}]"#
        ),
        "Ana +2"
    );
}

#[test]
fn more_people_can_be_added_to_a_task_and_removed() {
    let (mut c, p) = setup();
    let t = task(&mut c, p, "review the contract");
    let mut s = SqliteTaskStore::new(&mut c);
    s.update_task(
        t.id,
        TaskPatch {
            assignee: Some(Some(("first@x.dev".into(), "First".into()))),
            ..Default::default()
        },
    )
    .unwrap();
    s.add_co_assignee(t.id, " ana@x.dev ", Some(" Ana "))
        .unwrap();
    s.add_co_assignee(t.id, "ANA@x.dev", None).unwrap();
    s.add_co_assignee(t.id, "first@x.dev", None).unwrap();
    s.add_co_assignee(t.id, "bo@x.dev", None).unwrap();
    assert!(s.add_co_assignee(t.id, "not an address", None).is_err());
    assert!(s.add_co_assignee(9999, "z@x.dev", None).is_err());
    let all = s.list_co_assignees().unwrap();
    assert_eq!(
        all.iter()
            .map(|(_, e, n)| (e.as_str(), n.as_deref()))
            .collect::<Vec<_>>(),
        [("ana@x.dev", Some("Ana")), ("bo@x.dev", None)]
    );
    s.remove_co_assignee(t.id, "ana@x.dev").unwrap();
    assert_eq!(s.list_co_assignees().unwrap().len(), 1);
    let log = s.list_activity(t.id).unwrap();
    assert!(log.iter().any(|a| a.text == "Added assignee: Ana"));
    assert!(log.iter().any(|a| a.text == "Removed assignee: ana@x.dev"));
    // Deleting the task hides its people.
    s.delete_task(t.id).unwrap();
    assert!(s.list_co_assignees().unwrap().is_empty());
}

#[test]
fn an_export_carries_mail_links_by_message_id_and_can_be_limited_to_one_account() {
    let (mut c, p) = setup();
    let mut s = SqliteTaskStore::new(&mut c);
    let linked = plain_task(&mut s, p, "Answer the landlord");
    let other = plain_task(&mut s, p, "Water the plants");
    let unlinked = plain_task(&mut s, p, "Nothing to do with mail");
    let _ = (&other, &unlinked);
    s.add_link(
        linked.id,
        NewLink {
            kind: LinkKind::MailReceived,
            account_email: Some("me@local.test".into()),
            thread_id: Some(7),
            message_id: Some("<a@host>".into()),
            event_uid: None,
            other_task_uid: None,
        },
    )
    .unwrap();
    s.add_link(
        other.id,
        NewLink {
            kind: LinkKind::MailSent,
            account_email: Some("work@example.org".into()),
            thread_id: None,
            message_id: Some("<b@host>".into()),
            event_uid: None,
            other_task_uid: None,
        },
    )
    .unwrap();

    let everything = s.export_all(1).unwrap();
    let all_tasks: usize = everything.projects.iter().map(|p| p.tasks.len()).sum();
    assert_eq!(all_tasks, 3);

    let only = s.export_for_account(1, "ME@local.test").unwrap();
    let tasks: Vec<&transfer::ExportTask> =
        only.projects.iter().flat_map(|p| p.tasks.iter()).collect();
    assert_eq!(tasks.len(), 1, "only the task linked to that account");
    assert_eq!(tasks[0].title, "Answer the landlord");
    assert_eq!(tasks[0].mail_links[0].message_id, "<a@host>");

    // Another database: the task comes back with its link, by Message-ID.
    let json = serde_json::to_string(&only).unwrap();
    let (mut target, _) = setup();
    let mut t = SqliteTaskStore::new(&mut target);
    let report = t
        .import_all(&serde_json::from_str::<transfer::TaskExport>(&json).unwrap())
        .unwrap();
    assert_eq!((report.tasks_created, report.links_created), (1, 1));
    let created = t
        .list_tasks(&TaskFilter {
            include_done: true,
            ..Default::default()
        })
        .unwrap()
        .into_iter()
        .find(|task| task.title == "Answer the landlord")
        .unwrap();
    let links = t.list_links(created.id).unwrap();
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].link.message_id.as_deref(), Some("<a@host>"));
    assert_eq!(
        links[0].link.account_email.as_deref(),
        Some("me@local.test")
    );
}
