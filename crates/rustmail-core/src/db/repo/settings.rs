use crate::error::Result;
use crate::models::Settings;
use rusqlite::{Connection, OptionalExtension, params};

pub fn get(conn: &Connection) -> Result<Settings> {
    let json: Option<String> = conn
        .query_row(
            "SELECT value FROM app_settings WHERE key = 'settings'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    match json {
        Some(json) => Ok(serde_json::from_str(&json)?),
        None => Ok(Settings::default()),
    }
}

pub fn set(conn: &Connection, settings: &Settings) -> Result<()> {
    conn.execute(
        "INSERT INTO app_settings (key, value) VALUES ('settings', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![serde_json::to_string(settings)?],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::testutil;

    #[test]
    fn defaults_when_unset_and_roundtrip() {
        let c = testutil::conn();
        let d = get(&c).unwrap();
        assert!(d.notifications_enabled);
        assert_eq!(d.sync_interval_minutes, 5);
        assert!(d.auto_advance);
        assert!(d.auto_labels_enabled);
        assert!(d.mark_read_on_open);
        assert!(!d.load_remote_images);
        assert!(!d.monochrome_sidebar_icons);
        assert!(!d.reverse_scroll);
        assert!(d.conversation_view);
        assert!(d.spelling_enabled);
        assert!(d.spelling_languages.is_empty());
        assert!(!d.send_plain_text);
        assert!(!d.empty_trash_on_exit);
        assert!(!d.reduce_motion);
        assert_eq!(d.text_size, "system");
        assert_eq!(d.date_order, "system");
        assert!(!d.clock_12h);
        assert_eq!(d.clock_format, "system");
        assert!(!d.cross_account_drop_moves);
        assert!(d.show_avatars);
        assert!(d.group_mail_by_date);
        assert!(d.collect_outgoing_contacts);
        assert!(!d.collect_incoming_contacts);
        assert!(!d.contact_suggest_all_accounts);
        assert!(d.suggest_learned_contacts);
        assert_eq!(d.workspace_layout, "default");
        assert_eq!(d.calendar_week_start, "monday");
        assert_eq!(d.theme_preset, "default");
        assert_eq!(
            d.message_appearance,
            crate::models::MessageAppearance::System
        );
        assert_eq!(d.custom_theme.light_primary, "#0969DA");
        assert!(d.mail_profiles.is_empty());
        assert!(!d.show_account_badges);

        let mut s = d.clone();
        s.theme = "carbon".into();
        s.message_appearance = crate::models::MessageAppearance::Light;
        s.calendar_week_start = "sunday".into();
        s.task_default_project = "Home".into();
        s.task_default_context = "phone".into();
        s.task_default_status = "waiting".into();
        s.task_project_columns = "simple".into();
        s.task_default_wip_limit = 5;
        s.task_default_calendar = "3:7".into();
        s.task_shortcut = "t".into();
        s.notifications_enabled = false;
        s.monochrome_sidebar_icons = true;
        s.task_hide_completed = true;
        s.task_compact_cards = true;
        s.task_table_view = true;
        s.task_timeline_hidden_calendars = vec![0, 7];
        s.reverse_scroll = true;
        s.conversation_view = false;
        s.spelling_enabled = false;
        s.spelling_languages = "en_US, de_DE".into();
        s.send_plain_text = true;
        s.empty_trash_on_exit = true;
        s.composer_window_size = Some((900, 650));
        s.reduce_motion = true;
        s.text_size = "large".into();
        s.date_order = "dmy".into();
        s.clock_12h = true;
        s.clock_format = "24h".into();
        s.cross_account_drop_moves = true;
        s.show_avatars = false;
        s.mail_list_comfortable = true;
        s.corner_style = 2;
        s.hide_read_receipt_requests = true;
        s.skip_mark_all_read_question = true;
        s.share_link_expiry_days = 3;
        s.share_link_password = false;
        s.group_mail_by_date = false;
        s.workspace_layout = "minimal".into();
        s.contact_suggest_all_accounts = true;
        s.theme_preset = "teal".into();
        s.custom_theme.light_primary = "#006B7A".into();
        s.signature_list.push(crate::models::Signature {
            source: Default::default(),
            source_value: String::new(),
            id: "a".into(),
            account_id: 1,
            name: "Work".into(),
            html: "<b>Dean</b>".into(),
            picture: String::new(),
        });
        s.signature_defaults.insert(
            "1".into(),
            crate::models::SignatureDefaults {
                new_id: Some("a".into()),
                reply_id: None,
            },
        );
        s.ai_automation_rules.push(crate::models::AiAutomationRule {
            id: "invoice".into(),
            name: "Invoices".into(),
            source_prompt: "For vendor invoices, move to Important".into(),
            instruction: "It is a vendor invoice".into(),
            enabled: true,
            actions: vec![crate::models::AiAutomationAction {
                kind: "route_to".into(),
                value: "important".into(),
            }],
        });
        s.mail_profiles.push(crate::models::MailProfile {
            id: "work".into(),
            name: "Work".into(),
            color: "#3B82F6".into(),
            account_ids: vec![1, 2],
        });
        set(&c, &s).unwrap();

        let back = get(&c).unwrap();
        assert_eq!(back.theme, "carbon");
        assert_eq!(
            back.message_appearance,
            crate::models::MessageAppearance::Light
        );
        assert_eq!(back.calendar_week_start, "sunday");
        assert_eq!(back.task_default_project, "Home");
        assert_eq!(back.task_default_context, "phone");
        assert_eq!(back.task_default_status, "waiting");
        assert_eq!(back.task_project_columns, "simple");
        assert_eq!(back.task_default_wip_limit, 5);
        assert_eq!(back.task_default_calendar, "3:7");
        assert_eq!(back.task_shortcut, "t");
        assert!(!back.notifications_enabled);
        assert!(back.monochrome_sidebar_icons);
        assert!(back.task_hide_completed && back.task_compact_cards && back.task_table_view);
        assert_eq!(back.task_timeline_hidden_calendars, vec![0, 7]);
        assert!(back.reverse_scroll);
        assert!(!back.conversation_view);
        assert!(!back.spelling_enabled);
        assert_eq!(back.spelling_languages, "en_US, de_DE");
        assert!(back.send_plain_text);
        assert!(back.empty_trash_on_exit);
        assert_eq!(back.composer_window_size, Some((900, 650)));
        assert!(back.reduce_motion);
        assert_eq!(back.text_size, "large");
        assert_eq!(back.date_order, "dmy");
        assert!(back.clock_12h);
        assert_eq!(back.clock_format, "24h");
        assert!(back.cross_account_drop_moves);
        assert!(!back.show_avatars);
        assert!(back.mail_list_comfortable);
        assert_eq!(back.corner_style, 2);
        assert!(back.hide_read_receipt_requests);
        assert!(back.skip_mark_all_read_question);
        assert_eq!(
            (back.share_link_expiry_days, back.share_link_password),
            (3, false)
        );
        assert!(!back.group_mail_by_date);
        assert!(back.contact_suggest_all_accounts);
        assert_eq!(back.workspace_layout, "minimal");
        assert_eq!(back.theme_preset, "teal");
        assert_eq!(back.custom_theme.light_primary, "#006B7A");
        assert_eq!(back.signature_list.len(), 1);
        assert_eq!(back.signature_list[0].html, "<b>Dean</b>");
        assert_eq!(back.ai_automation_rules, s.ai_automation_rules);
        assert_eq!(back.mail_profiles, s.mail_profiles);
        assert_eq!(
            back.signature_defaults
                .get("1")
                .and_then(|d| d.new_id.as_deref()),
            Some("a")
        );
    }

    /// Blobs written before new fields existed must deserialize with defaults.
    #[test]
    fn old_blob_gets_field_defaults() {
        let c = testutil::conn();
        c.execute(
            "INSERT INTO app_settings (key, value) VALUES ('settings',
             '{\"theme\":\"snow\",\"undoSendSeconds\":20,\"loadRemoteImages\":true}')",
            [],
        )
        .unwrap();
        let s = get(&c).unwrap();
        assert_eq!(s.theme, "snow");
        assert_eq!(s.undo_send_seconds, 20);
        assert!(s.load_remote_images);
        assert!(s.mark_read_on_open);
        assert_eq!(s.task_follow_up_default, 0);
        assert!(!s.task_archive_on_create);
        assert!(!s.task_hide_completed && !s.task_compact_cards && !s.task_table_view);
        assert_eq!(s.task_default_wip_limit, 0);
        assert!(s.task_default_calendar.is_empty());
        assert!(s.task_default_project.is_empty());
        assert!(s.task_default_context.is_empty());
        assert!(s.task_default_status.is_empty());
        assert!(!s.monochrome_sidebar_icons);
        assert!(s.show_avatars);
        assert!(s.group_mail_by_date);
        assert!(s.collect_outgoing_contacts);
        assert!(!s.collect_incoming_contacts);
        assert!(!s.contact_suggest_all_accounts);
        assert!(s.suggest_learned_contacts);
        assert_eq!(s.workspace_layout, "default");
        assert_eq!(s.calendar_week_start, "monday");
        assert_eq!(s.theme_preset, "default");
        assert_eq!(s.custom_theme, crate::models::CustomTheme::default());
        assert!(s.notifications_enabled);
        assert_eq!(s.sync_interval_minutes, 5);
        assert!(s.auto_advance);
        assert!(s.auto_labels_enabled);
        assert!(s.ai_automation_rules.is_empty());
        assert!(s.mail_profiles.is_empty());
        assert!(!s.show_account_badges);
        assert!(!s.ai_model_instant.is_empty());
        assert!(!s.ai_model_cheap.is_empty());
        assert!(!s.ai_model_intelligent.is_empty());
    }

    #[test]
    fn malformed_settings_are_reported_instead_of_silently_reset() {
        let c = testutil::conn();
        c.execute(
            "INSERT INTO app_settings (key, value) VALUES ('settings', '{not-json')",
            [],
        )
        .unwrap();

        assert!(get(&c).is_err());
    }
}
