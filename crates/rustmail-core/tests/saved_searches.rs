use rustmail_core::{Core, config::Paths};

#[tokio::test]
async fn searches_are_saved_replaced_listed_and_deleted() {
    let temp = tempfile::tempdir().unwrap();
    let core = Core::start(Paths::for_tests(temp.path())).await.unwrap();
    assert!(core.list_saved_searches().await.unwrap().is_empty());

    let big = core
        .save_search("Big files".into(), "larger:5M".into())
        .await
        .unwrap();
    core.save_search("alerts".into(), "from:alerts@example.com is:unread".into())
        .await
        .unwrap();
    let names: Vec<String> = core
        .list_saved_searches()
        .await
        .unwrap()
        .into_iter()
        .map(|s| s.name)
        .collect();
    assert_eq!(names, ["alerts", "Big files"]);

    // The same name in another case replaces the query and keeps one entry.
    let again = core
        .save_search("big FILES".into(), "larger:10M".into())
        .await
        .unwrap();
    assert_eq!(again.id, big.id);
    assert_eq!(again.name, "Big files");
    let all = core.list_saved_searches().await.unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(
        all.iter().find(|s| s.id == big.id).unwrap().query,
        "larger:10M"
    );

    // Nothing to save, or nothing to call it.
    assert!(core.save_search("  ".into(), "x".into()).await.is_err());
    assert!(
        core.save_search("empty".into(), " \n ".into())
            .await
            .is_err()
    );

    core.delete_saved_search(big.id).await.unwrap();
    assert_eq!(core.list_saved_searches().await.unwrap().len(), 1);
    // Deleting what is gone is not an error.
    core.delete_saved_search(big.id).await.unwrap();
}

#[tokio::test]
async fn at_most_fifty_searches_are_kept() {
    let temp = tempfile::tempdir().unwrap();
    let core = Core::start(Paths::for_tests(temp.path())).await.unwrap();
    for n in 0..50 {
        core.save_search(format!("s{n}"), format!("from:a{n}"))
            .await
            .unwrap();
    }
    assert!(
        core.save_search("one too many".into(), "x".into())
            .await
            .is_err()
    );
    // An existing name can still be updated.
    core.save_search("s3".into(), "from:other".into())
        .await
        .unwrap();
    assert_eq!(core.list_saved_searches().await.unwrap().len(), 50);
}

#[tokio::test]
async fn a_saved_search_can_be_renamed_but_not_onto_another_name() {
    let temp = tempfile::tempdir().unwrap();
    let core = Core::start(Paths::for_tests(temp.path())).await.unwrap();
    let big = core
        .save_search("larger:5M".into(), "larger:5M".into())
        .await
        .unwrap();
    let alerts = core
        .save_search("alerts".into(), "from:alerts@example.com".into())
        .await
        .unwrap();

    let renamed = core
        .rename_saved_search(big.id, "  Big\nfiles ".into())
        .await
        .unwrap();
    assert_eq!((renamed.id, renamed.name.as_str()), (big.id, "Big files"));
    assert_eq!(renamed.query, "larger:5M", "the query is unchanged");

    // Another search's name, in any case, is refused and nothing changes.
    assert!(
        core.rename_saved_search(big.id, "ALERTS".into())
            .await
            .is_err()
    );
    // The same search may change only the case of its own name.
    let cased = core
        .rename_saved_search(alerts.id, "Alerts".into())
        .await
        .unwrap();
    assert_eq!(cased.name, "Alerts");
    // Nothing to call it, or nothing to rename.
    assert!(core.rename_saved_search(big.id, " ".into()).await.is_err());
    assert!(core.rename_saved_search(9999, "x".into()).await.is_err());

    let names: Vec<String> = core
        .list_saved_searches()
        .await
        .unwrap()
        .into_iter()
        .map(|s| s.name)
        .collect();
    assert_eq!(names, ["Alerts", "Big files"]);
}

#[tokio::test]
async fn a_saved_search_keeps_its_name_when_its_query_is_replaced() {
    let temp = tempfile::tempdir().unwrap();
    let core = Core::start(Paths::for_tests(temp.path())).await.unwrap();
    let saved = core
        .save_search("Big files".into(), "larger:5M".into())
        .await
        .unwrap();
    core.save_search("Other".into(), "from:a".into())
        .await
        .unwrap();

    let updated = core
        .update_saved_search_query(saved.id, "  larger:20M \n is:unread ".into())
        .await
        .unwrap();
    assert_eq!(updated.name, "Big files");
    assert_eq!(updated.query, "larger:20M is:unread");
    let all = core.list_saved_searches().await.unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(
        all.iter().find(|s| s.id == saved.id).unwrap().query,
        "larger:20M is:unread"
    );
    assert_eq!(
        all.iter().find(|s| s.name == "Other").unwrap().query,
        "from:a",
        "the other search is untouched"
    );

    // An empty query would leave a search that finds nothing; a gone search
    // is reported, not created.
    assert!(
        core.update_saved_search_query(saved.id, " ".into())
            .await
            .is_err()
    );
    assert!(
        core.update_saved_search_query(9999, "x".into())
            .await
            .is_err()
    );
}
