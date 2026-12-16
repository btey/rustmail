//! Claws Mail "Actions" (`actionsrc`) read as message actions.
//!
//! From Claws Mail's own source (`src/prefs_actions.c`): each line is
//! `Menu name: command` (the separator is a colon and a space), a `/` in the
//! menu name makes a submenu, a command that starts with `|`, `>` or `*` or
//! ends with `|`, `>` or `&` has a special meaning, and the placeholders are
//! `%f` (the message file), `%F`, `%p`, `%u`, `%h`, `%s`, `%S`, `%as{}` and
//! `%%`. Here an action runs a command on the open message with `%f` and `%%`
//! only, so a line is imported only when its command uses nothing else; any
//! other line is left out and named. The file is read as text and nothing in it
//! is run; an imported action runs only when the person chooses it.

use crate::models::MessageAction;

const MAX_BYTES: usize = 256 * 1024;
const MAX_LINES: usize = 500;

/// What the file held: actions we can run, and lines we cannot with the reason.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ParsedActions {
    pub actions: Vec<MessageAction>,
    pub left_out: Vec<String>,
}

/// Why this command would not do the same here, or `None` when it would.
fn problem(command: &str) -> Option<String> {
    if command.starts_with(['|', '>', '*']) {
        return Some("it sends text to the command".into());
    }
    if command.ends_with(['|', '>', '&']) {
        return Some("it replaces or inserts text, or runs in the background".into());
    }
    let mut chars = command.chars();
    while let Some(c) = chars.next() {
        if c == '%' {
            match chars.next() {
                Some('f' | '%') => {}
                Some(other) => return Some(format!("the placeholder %{other}")),
                None => return Some("a lone %".into()),
            }
        }
    }
    if command.contains('\0') || command.len() > 2048 {
        return Some("an unusable command".into());
    }
    None
}

pub fn parse(text: &str) -> ParsedActions {
    let mut out = ParsedActions::default();
    for line in text.lines().take(MAX_LINES) {
        let line = line.trim_end();
        if line.trim().is_empty() {
            continue;
        }
        let Some((name, command)) = line.split_once(": ") else {
            continue;
        };
        // A submenu path becomes one name.
        let name = name
            .split('/')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" – ");
        let command = command.trim();
        if name.is_empty() || command.is_empty() {
            continue;
        }
        let name: String = name.chars().take(60).collect();
        match problem(command) {
            None => out.actions.push(MessageAction {
                id: String::new(),
                name,
                command: command.to_owned(),
            }),
            Some(why) => out.left_out.push(format!("{name}: {why}")),
        }
    }
    out
}

impl crate::Core {
    /// Adds the actions of a Claws Mail `actionsrc` file after the ones already
    /// there (an action with the same name is skipped, so a repeat adds
    /// nothing; at most [`crate::actions::MAX_ACTIONS`] are kept). Returns how
    /// many were added and the lines left out, with reasons.
    pub async fn import_claws_actions(
        &self,
        path: std::path::PathBuf,
    ) -> crate::error::Result<(usize, Vec<String>)> {
        let text = tokio::task::spawn_blocking(move || -> std::io::Result<String> {
            let meta = std::fs::symlink_metadata(&path)?;
            if !meta.is_file() || meta.len() as usize > MAX_BYTES {
                return Err(std::io::Error::other(
                    "not an actions file of a usable size",
                ));
            }
            Ok(String::from_utf8_lossy(&std::fs::read(&path)?).into_owned())
        })
        .await
        .map_err(|error| crate::error::CoreError::Other(error.to_string()))?
        .map_err(|error| crate::error::CoreError::Other(error.to_string()))?;
        let mut parsed = parse(&text);
        let mut actions = self
            .db
            .read(|conn| Ok(crate::db::repo::settings::get(conn)?.message_actions))
            .await?;
        let mut added = 0;
        for action in std::mem::take(&mut parsed.actions) {
            if actions.len() >= crate::actions::MAX_ACTIONS {
                parsed
                    .left_out
                    .push(format!("{}: the list of actions is full", action.name));
                continue;
            }
            if actions
                .iter()
                .any(|existing| existing.name.eq_ignore_ascii_case(&action.name))
            {
                continue;
            }
            actions.push(action);
            added += 1;
        }
        if added > 0 {
            self.save_message_actions(actions).await?;
        }
        Ok((added, parsed.left_out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_commands_and_the_message_file_are_kept_and_the_rest_is_named() {
        let found = parse(
            "Open in Gimp: gimp %f\nTools/Spam/Report: spamreport %f %%\nFilter: |sed s/a/b/\nAsk: grep %u %f\nBackground: xterm -e less %f &\nPart: save %p\nnot an action\nEmpty: \n/leading: ls\n",
        );
        let names: Vec<&str> = found.actions.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["Open in Gimp", "Tools – Spam – Report", "leading"]);
        assert_eq!(found.actions[1].command, "spamreport %f %%");
        assert_eq!(found.left_out.len(), 4, "{:?}", found.left_out);
        assert!(found.left_out[0].starts_with("Filter: it sends text"));
        assert!(found.left_out[1].starts_with("Ask: the placeholder %u"));
        assert!(found.left_out[2].starts_with("Background: it replaces"));
        assert!(found.left_out[3].starts_with("Part: the placeholder %p"));
    }

    #[test]
    fn hostile_input_gives_nothing_and_never_panics() {
        for text in ["", ": ", "a: %", "\0: \0", &"x: y\n".repeat(10_000)] {
            let found = parse(text);
            assert!(found.actions.len() + found.left_out.len() <= MAX_LINES);
        }
    }
}
