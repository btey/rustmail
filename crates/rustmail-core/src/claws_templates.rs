//! Claws Mail templates (the numbered files of its `templates` folder).
//!
//! From Claws Mail's own source (`src/common/template.c`): each template is a
//! file named `1`, `2`, ... with header lines `Name:`, `Subject:`, `From:`,
//! `To:`, `Cc:`, `Bcc:` and `Reply-To:`, an empty line, and then the raw body.
//! Only `Name:` is required. A body of one NUL byte means empty.
//!
//! A template here has a name, a subject and a body. A Claws template is
//! imported only when that is all it holds: one that fills in recipients or
//! the sender, or whose subject or body uses a Claws variable (`%date`, `%f`,
//! `%cursor`... any `%` followed by a letter), would not do the same here and
//! is left out and named. `%%` is a literal percent sign. Nothing is run.

use std::path::PathBuf;

const MAX_BYTES: usize = 256 * 1024;
const MAX_FILES: usize = 500;

/// A template we can use.
#[derive(Debug, PartialEq, Eq)]
pub struct ClawsTemplate {
    pub name: String,
    pub subject: Option<String>,
    pub body: String,
}

/// Whether `text` uses a Claws variable; `%%` becomes `%` in `clean`.
fn variable(text: &str) -> Option<String> {
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '%' {
            match chars.peek() {
                Some('%') => {
                    chars.next();
                }
                Some(next) if next.is_alphabetic() => {
                    let word: String = chars.clone().take_while(|c| c.is_alphanumeric()).collect();
                    return Some(format!("%{word}"));
                }
                _ => {}
            }
        }
    }
    None
}

fn unescape(text: &str) -> String {
    text.replace("%%", "%")
}

/// One template file's text: the template, or why it is left out.
pub fn parse(text: &str) -> Result<ClawsTemplate, String> {
    let text = text.replace("\r\n", "\n");
    let (head, body) = match text.split_once("\n\n") {
        Some((head, body)) => (head, body),
        None => (text.as_str(), ""),
    };
    let (mut name, mut subject) = (None, None);
    for line in head.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match key.trim().to_ascii_lowercase().as_str() {
            "name" => name = Some(value.to_owned()),
            "subject" => subject = Some(value.to_owned()).filter(|v| !v.is_empty()),
            "from" | "to" | "cc" | "bcc" | "reply-to" if !value.is_empty() => {
                return Err(format!("it fills in the {} header", key.trim()));
            }
            _ => {}
        }
    }
    let name = name
        .filter(|name| !name.is_empty())
        .ok_or("it has no Name line")?;
    let body = body.trim_end_matches('\0').to_owned();
    for part in [subject.as_deref().unwrap_or(""), body.as_str()] {
        if let Some(word) = variable(part) {
            return Err(format!("it uses the variable {word}"));
        }
    }
    Ok(ClawsTemplate {
        name: name.chars().take(100).collect(),
        subject: subject.map(|s| unescape(&s)),
        body: unescape(&body),
    })
}

impl crate::Core {
    /// Adds the templates of a Claws Mail `templates` folder. A template with
    /// the name of an existing one is skipped, so a repeat adds nothing.
    /// Returns how many were added and the files left out, with reasons.
    pub async fn import_claws_templates(
        &self,
        folder: PathBuf,
    ) -> crate::error::Result<(usize, Vec<String>)> {
        let files =
            tokio::task::spawn_blocking(move || -> std::io::Result<Vec<(String, String)>> {
                let mut files = Vec::new();
                for entry in std::fs::read_dir(&folder)?.flatten().take(MAX_FILES) {
                    // Plain files only, never through a link.
                    let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
                        continue;
                    };
                    if !meta.is_file() || meta.len() as usize > MAX_BYTES {
                        continue;
                    }
                    if let Ok(bytes) = std::fs::read(entry.path()) {
                        files.push((
                            entry.file_name().to_string_lossy().into_owned(),
                            String::from_utf8_lossy(&bytes).into_owned(),
                        ));
                    }
                }
                // Claws orders them by their number.
                files.sort_by_key(|(name, _)| name.parse::<u64>().unwrap_or(u64::MAX));
                Ok(files)
            })
            .await
            .map_err(|error| crate::error::CoreError::Other(error.to_string()))?
            .map_err(|error| crate::error::CoreError::Other(error.to_string()))?;
        let existing: Vec<String> = self
            .list_snippets()
            .await?
            .into_iter()
            .map(|snippet| snippet.name.to_lowercase())
            .collect();
        let (mut added, mut left_out) = (0, Vec::new());
        let mut seen = existing;
        for (file, text) in files {
            match parse(&text) {
                Ok(template) => {
                    if seen.contains(&template.name.to_lowercase()) {
                        continue;
                    }
                    seen.push(template.name.to_lowercase());
                    self.save_snippet(None, template.name, None, template.subject, template.body)
                        .await?;
                    added += 1;
                }
                Err(why) => left_out.push(format!("{file}: {why}")),
            }
        }
        Ok((added, left_out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plain_template_is_read_and_one_with_variables_or_recipients_is_named() {
        let ok =
            parse("Name: Thanks\nSubject: Re: your note\n\nThank you,\r\n50%% done, 100 % sure\n")
                .unwrap();
        assert_eq!(ok.name, "Thanks");
        assert_eq!(ok.subject.as_deref(), Some("Re: your note"));
        assert_eq!(ok.body, "Thank you,\n50% done, 100 % sure\n");
        assert_eq!(parse("Name: Empty\n\n\0").unwrap().body, "");
        assert!(
            parse("Name: x\nSubject: %s\n\nhi")
                .unwrap_err()
                .contains("%s")
        );
        assert!(
            parse("Name: x\n\nOn %date you wrote")
                .unwrap_err()
                .contains("%date")
        );
        assert!(
            parse("Name: x\nTo: a@example.org\n\nhi")
                .unwrap_err()
                .contains("To header")
        );
        assert!(
            parse("Subject: no name\n\nhi")
                .unwrap_err()
                .contains("Name")
        );
        // An empty recipient line is nothing.
        assert!(parse("Name: x\nTo: \nCc:\n\nhi").is_ok());
    }

    #[test]
    fn damaged_input_never_panics() {
        for text in ["", "\n\n", "Name", "Name:\n\n%", "Name: a\n\n%%%%%", "\0\0"] {
            let _ = parse(text);
        }
    }
}
