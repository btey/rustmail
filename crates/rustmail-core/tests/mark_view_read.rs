use rustmail_core::Core;
use rustmail_core::config::Paths;
use rustmail_core::models::View;

/// Two accounts; account 1 has unread mail in Inbox and Trash, account 2 in Inbox.
async fn setup() -> (tempfile::TempDir, Core) {
    let tmp = tempfile::tempdir().unwrap();
    let core = Core::start(Paths::for_tests(tmp.path())).await.unwrap();
    core.db
        .write(|conn| {
            for id in 1..=2 {
                conn.execute(
                    "INSERT INTO accounts (id,email,provider,auth_kind,username,imap_host,imap_port,smtp_host,smtp_port,created_at)
                     VALUES (?1,'a'||?1||'@example.com','imap','password','me','127.0.0.1',1,'127.0.0.1',1,0)",
                    [id],
                )?;
                conn.execute("INSERT INTO folders (id,account_id,imap_name,role) VALUES (?1*10+1,?1,'INBOX','inbox')", [id])?;
                conn.execute("INSERT INTO folders (id,account_id,imap_name,role) VALUES (?1*10+2,?1,'Trash','trash')", [id])?;
            }
            for (n, account, folder) in [(1, 1, 11), (2, 1, 11), (3, 1, 12), (4, 2, 21)] {
                conn.execute(
                    "INSERT INTO threads (id,account_id,subject_norm,unread_count,last_message_at) VALUES (?1,?2,'s'||?1,1,1000+?1)",
                    [n, account],
                )?;
                conn.execute(
                    "INSERT INTO messages (thread_id,account_id,folder_id,uid,message_id,subject,from_addr,date,is_read,is_automated,is_draft,is_outgoing)
                     VALUES (?1,?2,?3,?1,'mid-'||?1,'s','x@example.org',1000,0,0,0,0)",
                    [n, account, folder],
                )?;
            }
            Ok(())
        })
        .await
        .unwrap();
    (tmp, core)
}

async fn unread(core: &Core, view: View, account: Option<i64>) -> usize {
    core.list_threads(view, None, account, None, None, (None, 50))
        .await
        .unwrap()
        .threads
        .iter()
        .filter(|t| t.unread_count > 0)
        .count()
}

#[tokio::test]
async fn a_whole_list_is_marked_read_for_one_account_or_for_all() {
    let (_tmp, core) = setup().await;
    // One account's Inbox only.
    assert_eq!(core.mark_view_read(View::Inbox, Some(1)).await.unwrap(), 2);
    assert_eq!(unread(&core, View::Inbox, Some(1)).await, 0);
    assert_eq!(unread(&core, View::Inbox, Some(2)).await, 1);
    // The Trash of the same account was not touched.
    assert_eq!(unread(&core, View::Trash, Some(1)).await, 1);
    // Nothing left to mark there.
    assert_eq!(core.mark_view_read(View::Inbox, Some(1)).await.unwrap(), 0);
    // All accounts.
    assert_eq!(core.mark_view_read(View::Inbox, None).await.unwrap(), 1);
    assert_eq!(core.mark_view_read(View::Trash, None).await.unwrap(), 1);
    // Sent and Drafts are never marked.
    assert_eq!(core.mark_view_read(View::Sent, None).await.unwrap(), 0);
}

#[tokio::test]
async fn one_folder_can_be_left_out_of_the_sync_and_put_back() {
    let (_tmp, core) = setup().await;
    core.db
        .write(|conn| {
            conn.execute(
                "INSERT INTO folders (id,account_id,imap_name,delimiter,selectable) VALUES (13,1,'Lists/News','/',1)",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let state = |core: &Core| {
        let db = core.db.clone();
        async move {
            db.read(|conn| {
                let skip = rustmail_core::db::repo::accounts::get_config(conn, 1)?
                    .unwrap()
                    .settings
                    .connection
                    .imap_skip_folders;
                let selectable: bool =
                    conn.query_row("SELECT selectable FROM folders WHERE id = 13", [], |r| {
                        r.get(0)
                    })?;
                Ok((skip, selectable))
            })
            .await
            .unwrap()
        }
    };
    core.set_folder_synced(13, false).await.unwrap();
    assert_eq!(state(&core).await, (vec!["Lists/News".to_owned()], false));
    // Leaving it out twice does not list it twice.
    core.set_folder_synced(13, false).await.unwrap();
    assert_eq!(state(&core).await.0.len(), 1);
    // Back on: off the list, even if the person had listed only its last part.
    core.set_folder_synced(13, true).await.unwrap();
    assert!(state(&core).await.0.is_empty());
    // The Inbox always syncs.
    assert!(core.set_folder_synced(11, false).await.is_err());
}

#[tokio::test]
async fn the_folder_list_shows_both_states_and_marks_the_folders_that_always_sync() {
    let (_tmp, core) = setup().await;
    core.db
        .write(|conn| {
            conn.execute(
                "INSERT INTO folders (id,account_id,imap_name,delimiter,selectable) VALUES (13,1,'Lists/News','/',1)",
                [],
            )?;
            // A container that cannot hold mail has nothing to choose.
            conn.execute(
                "INSERT INTO folders (id,account_id,imap_name,delimiter,selectable) VALUES (14,1,'Lists','/',0)",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let before = core.folder_sync_choices(1).await.unwrap();
    assert!(before.iter().all(|c| c.folder_id != 14));
    let news = before.iter().find(|c| c.folder_id == 13).unwrap();
    assert!(news.synced && !news.always);
    assert!(before.iter().any(|c| c.folder_id == 11 && c.always));
    // The ones that always sync come first.
    assert!(before[0].always);
    core.set_folder_synced(13, false).await.unwrap();
    let after = core.folder_sync_choices(1).await.unwrap();
    assert!(!after.iter().find(|c| c.folder_id == 13).unwrap().synced);
    // An account that is not plain IMAP has no list.
    assert!(core.folder_sync_choices(999).await.is_err());
}
