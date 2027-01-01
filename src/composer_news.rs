//! The composer's Newsgroups field. The mail engine takes groups as
//! `group.name@news` recipients, so the field is turned into those when a
//! message is sent or saved, and back when a reply or draft is opened.

const SUFFIX: &str = "@news";

fn group_of(token: &str) -> Option<&str> {
    let at = token.len().checked_sub(SUFFIX.len())?;
    let (name, suffix) = token.split_at_checked(at)?;
    suffix.eq_ignore_ascii_case(SUFFIX).then_some(name)
}

fn valid(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+'))
}

/// The To text without its group addresses, and the groups it named.
pub(crate) fn split(to: &str) -> (String, Vec<String>) {
    let mut rest = Vec::new();
    let mut groups = Vec::new();
    for part in to.split([',', ';']).map(str::trim).filter(|p| !p.is_empty()) {
        let address = part
            .rsplit_once('<')
            .map_or(part, |(_, tail)| tail.trim_end_matches('>'));
        match group_of(address).filter(|name| valid(name)) {
            Some(name) => groups.push(name.to_owned()),
            None => rest.push(part),
        }
    }
    (rest.join(", "), groups)
}

/// The field's text with `found` added, each group once.
pub(crate) fn merge(field: &str, found: &[String]) -> String {
    let mut groups: Vec<&str> = Vec::new();
    for name in names(field).chain(found.iter().map(String::as_str)) {
        if !groups.iter().any(|g| g.eq_ignore_ascii_case(name)) {
            groups.push(name);
        }
    }
    groups.join(", ")
}

fn names(field: &str) -> impl Iterator<Item = &str> {
    field
        .split(|c: char| c == ',' || c == ';' || c.is_whitespace())
        .filter(|part| !part.is_empty())
        .map(|part| group_of(part).unwrap_or(part))
}

/// `to` with the field's groups appended as `name@news`. The error is the
/// first entry that cannot be a group name.
pub(crate) fn with_groups(to: &str, field: &str) -> Result<String, String> {
    let mut out: Vec<String> = Vec::new();
    let trimmed = to.trim().trim_end_matches([',', ';']);
    if !trimmed.is_empty() {
        out.push(trimmed.to_owned());
    }
    for name in names(field) {
        if !valid(name) {
            return Err(name.to_owned());
        }
        out.push(format!("{name}{SUFFIX}"));
    }
    Ok(out.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_addresses_move_to_the_field_and_back() {
        let (to, groups) = split("ann@example.org, comp.lang.rust@news, <a.b@NEWS>");
        assert_eq!(to, "ann@example.org");
        assert_eq!(groups, ["comp.lang.rust", "a.b"]);
        assert_eq!(merge("a.b", &groups), "a.b, comp.lang.rust");
        assert_eq!(
            with_groups("ann@example.org, ", "comp.lang.rust x.y@news").unwrap(),
            "ann@example.org, comp.lang.rust@news, x.y@news"
        );
        assert_eq!(with_groups("", "").unwrap(), "");
    }

    #[test]
    fn something_that_is_not_a_group_name_is_refused() {
        assert_eq!(with_groups("", "a.b, me@example.org").unwrap_err(), "me@example.org");
        assert_eq!(split("é@news").1, Vec::<String>::new());
    }
}
