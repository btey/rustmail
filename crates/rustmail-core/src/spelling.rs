//! Spell checking with the Hunspell dictionaries installed on the computer.
//!
//! Nothing is downloaded and nothing leaves the machine: a dictionary is a
//! `<language>.dic` and `<language>.aff` pair found in the usual folders (see
//! [`dictionary_dirs`]) or in a folder the caller adds. The checker is
//! [spellbook](https://github.com/helix-editor/spellbook), a Rust port of
//! Hunspell. A [`Speller`] holds the dictionaries it was given in memory, so
//! the caller keeps one only while a message is being written.
//!
//! What is checked, and what is left alone, is decided in
//! [`Speller::misspelled`]: addresses, links, numbers, acronyms and mixed-case
//! words, quoted lines and a signature are not looked at.

use std::collections::BTreeSet;
use std::io::Write;
use std::ops::Range;
use std::path::{Path, PathBuf};

use unicode_segmentation::UnicodeSegmentation;

/// The largest dictionary file read (a large Hunspell `.dic` is a few MB).
const MAX_DIC_BYTES: u64 = 64 * 1024 * 1024;
const MAX_AFF_BYTES: u64 = 8 * 1024 * 1024;
/// Words kept in a personal dictionary.
const MAX_PERSONAL_WORDS: usize = 20_000;
/// The longest word looked up; anything longer is not a word.
const MAX_WORD_CHARS: usize = 60;

/// A language a dictionary exists for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Language {
    /// The dictionary's file name without its extension, such as `en_US`.
    pub id: String,
}

/// Where Hunspell dictionaries are looked for, most specific first.
pub fn dictionary_dirs(extra: &[PathBuf]) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = extra.to_vec();
    let home = std::env::var_os("HOME").map(PathBuf::from);
    if let Some(data) = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|home| home.join(".local/share")))
    {
        dirs.push(data.join("hunspell"));
    }
    if let Some(home) = &home {
        dirs.push(home.join("Library/Spelling"));
    }
    for fixed in [
        "/usr/share/hunspell",
        "/usr/share/myspell",
        "/usr/share/myspell/dicts",
        "/usr/local/share/hunspell",
        "/opt/homebrew/share/hunspell",
        "/Library/Spelling",
        // Inside a Flatpak and on a host seen from one.
        "/app/share/hunspell",
        "/run/host/usr/share/hunspell",
    ] {
        dirs.push(PathBuf::from(fixed));
    }
    #[cfg(windows)]
    if let Some(appdata) = std::env::var_os("APPDATA") {
        dirs.push(PathBuf::from(appdata).join("hunspell"));
    }
    let mut seen = BTreeSet::new();
    dirs.retain(|dir| seen.insert(dir.clone()));
    dirs
}

/// The languages that have both files of a dictionary in `dirs`, sorted, each
/// once (the first folder that has it wins).
pub fn installed_languages(dirs: &[PathBuf]) -> Vec<Language> {
    let mut found = BTreeSet::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("dic") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if valid_id(stem) && path.with_extension("aff").is_file() {
                found.insert(stem.to_owned());
            }
        }
    }
    found.into_iter().map(|id| Language { id }).collect()
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 32
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Which installed languages to check in when the user chose none: the
/// language of each locale (`es_ES.UTF-8`, `fr-CA`, `en`), exact region first,
/// then any region of the same language. At most three.
pub fn default_languages(installed: &[Language], locales: &[String]) -> Vec<String> {
    let mut chosen: Vec<String> = Vec::new();
    for locale in locales {
        let base = locale.split(['.', '@']).next().unwrap_or_default();
        let normalized = base.replace('-', "_");
        let language = normalized.split('_').next().unwrap_or_default();
        if language.is_empty() {
            continue;
        }
        let exact = installed
            .iter()
            .find(|l| l.id.replace('-', "_").eq_ignore_ascii_case(&normalized));
        let same_language = || {
            installed.iter().find(|l| {
                l.id.replace('-', "_")
                    .split('_')
                    .next()
                    .is_some_and(|code| code.eq_ignore_ascii_case(language))
            })
        };
        if let Some(found) = exact.or_else(same_language)
            && !chosen.contains(&found.id)
        {
            chosen.push(found.id.clone());
        }
        if chosen.len() >= 3 {
            break;
        }
    }
    chosen
}

/// Read a dictionary file as UTF-8 text. Hunspell files declare their own
/// character set on a `SET` line of the `.aff` file; the `.dic` of the same
/// pair uses it too.
fn read_text(path: &Path, limit: u64, charset: Option<&str>) -> Option<String> {
    use std::io::Read;
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > limit {
        return None;
    }
    match charset {
        None => match String::from_utf8(bytes) {
            Ok(text) => Some(text),
            Err(error) => {
                // No declared set and not UTF-8: the Hunspell default.
                let (text, _, _) = encoding_rs::WINDOWS_1252.decode(error.as_bytes());
                Some(text.into_owned())
            }
        },
        Some(label) => {
            let encoding = encoding_rs::Encoding::for_label(label.as_bytes())
                .or_else(|| {
                    // Hunspell writes ISO8859-1, ISO8859-15 and KOI8-R.
                    let squeezed = label.to_ascii_lowercase().replace("iso8859-", "iso-8859-");
                    encoding_rs::Encoding::for_label(squeezed.as_bytes())
                })
                .unwrap_or(encoding_rs::UTF_8);
            let (text, _, _) = encoding.decode(&bytes);
            Some(text.into_owned())
        }
    }
}

/// The character set an `.aff` file declares (`SET ISO8859-1`).
fn declared_charset(aff: &str) -> Option<String> {
    aff.lines()
        .map(str::trim)
        .find_map(|line| line.strip_prefix("SET "))
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

struct Loaded {
    id: String,
    dictionary: spellbook::Dictionary,
}

/// Dictionaries in memory, with the words the user added.
pub struct Speller {
    dictionaries: Vec<Loaded>,
    personal: BTreeSet<String>,
    personal_path: Option<PathBuf>,
}

impl Speller {
    /// Load the dictionaries of `languages` from `dirs`. A language without a
    /// readable dictionary is skipped; `None` when none could be loaded.
    /// `personal_path` is a text file with one added word per line.
    pub fn load(
        dirs: &[PathBuf],
        languages: &[String],
        personal_path: Option<PathBuf>,
    ) -> Option<Self> {
        let mut dictionaries = Vec::new();
        for id in languages {
            if !valid_id(id) {
                continue;
            }
            for dir in dirs {
                let dic = dir.join(format!("{id}.dic"));
                let aff = dir.join(format!("{id}.aff"));
                if !dic.is_file() || !aff.is_file() {
                    continue;
                }
                let Some(aff_text) = read_text(&aff, MAX_AFF_BYTES, None) else {
                    continue;
                };
                let charset = declared_charset(&aff_text);
                // Decode the affix file by its own declaration too.
                let aff_text = match &charset {
                    Some(_) => {
                        read_text(&aff, MAX_AFF_BYTES, charset.as_deref()).unwrap_or(aff_text)
                    }
                    None => aff_text,
                };
                let Some(dic_text) = read_text(&dic, MAX_DIC_BYTES, charset.as_deref()) else {
                    continue;
                };
                match spellbook::Dictionary::new(&aff_text, &dic_text) {
                    Ok(dictionary) => {
                        dictionaries.push(Loaded {
                            id: id.clone(),
                            dictionary,
                        });
                        break;
                    }
                    Err(error) => {
                        tracing::warn!(language = %id, %error, "could not read a spelling dictionary");
                    }
                }
            }
        }
        if dictionaries.is_empty() {
            return None;
        }
        let personal = personal_path
            .as_deref()
            .map(read_personal)
            .unwrap_or_default();
        Some(Self {
            dictionaries,
            personal,
            personal_path,
        })
    }

    /// The languages that are loaded.
    pub fn languages(&self) -> Vec<&str> {
        self.dictionaries.iter().map(|l| l.id.as_str()).collect()
    }

    /// Whether `word` is spelled right in some language, or was added.
    pub fn knows(&self, word: &str) -> bool {
        let word = normalize_word(word);
        if self.personal.contains(&word.to_lowercase()) {
            return true;
        }
        self.dictionaries
            .iter()
            .any(|loaded| loaded.dictionary.check(&word))
    }

    /// The byte ranges of `text` that hold a misspelled word.
    pub fn misspelled(&self, text: &str) -> Vec<Range<usize>> {
        words_to_check(text)
            .into_iter()
            .filter(|range| !self.knows(&text[range.clone()]))
            .collect()
    }

    /// Up to `limit` corrections for `word`, from every language, nearest first.
    pub fn suggestions(&self, word: &str, limit: usize) -> Vec<String> {
        let word = normalize_word(word);
        let mut out: Vec<String> = Vec::new();
        for loaded in &self.dictionaries {
            let mut found = Vec::new();
            loaded.dictionary.suggest(&word, &mut found);
            for suggestion in found {
                if !out.contains(&suggestion) {
                    out.push(suggestion);
                }
            }
        }
        out.truncate(limit);
        out
    }

    /// Add `word` to the personal dictionary and the file behind it.
    pub fn learn(&mut self, word: &str) -> std::io::Result<()> {
        let word = normalize_word(word).to_lowercase();
        if word.is_empty() || word.chars().count() > MAX_WORD_CHARS || word.contains(['\n', '\r']) {
            return Ok(());
        }
        if self.personal.len() >= MAX_PERSONAL_WORDS || !self.personal.insert(word.clone()) {
            return Ok(());
        }
        let Some(path) = &self.personal_path else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        writeln!(file, "{word}")
    }
}

fn read_personal(path: &Path) -> BTreeSet<String> {
    read_text(path, 2 * 1024 * 1024, None)
        .unwrap_or_default()
        .lines()
        .map(|line| line.trim().to_lowercase())
        .filter(|line| !line.is_empty() && line.chars().count() <= MAX_WORD_CHARS)
        .take(MAX_PERSONAL_WORDS)
        .collect()
}

/// The typographic apostrophe is the one dictionaries list; trailing and
/// leading apostrophes are quotes, not part of a word.
fn normalize_word(word: &str) -> String {
    word.replace(['\u{2019}', '\u{2018}', '\u{02bc}'], "'")
        .trim_matches('\'')
        .to_owned()
}

/// The words of `text` worth looking up, as byte ranges.
pub fn words_to_check(text: &str) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut line_start = 0;
    let mut in_signature = false;
    for line in text.split_inclusive('\n') {
        let line_range = line_start..line_start + line.len();
        line_start += line.len();
        let content = line.trim_end_matches(['\n', '\r']);
        if content == "-- " || content == "--" {
            in_signature = true;
            continue;
        }
        if in_signature || content.trim_start().starts_with('>') {
            continue;
        }
        collect_line_words(text, line_range, &mut ranges);
    }
    ranges
}

fn collect_line_words(text: &str, line: Range<usize>, ranges: &mut Vec<Range<usize>>) {
    let content = &text[line.clone()];
    let mut offset = 0;
    // Work on whitespace-separated chunks, so an address or a link is skipped
    // whole instead of being cut into words.
    for chunk in content.split_inclusive(char::is_whitespace) {
        let chunk_start = line.start + offset;
        offset += chunk.len();
        let trimmed = chunk.trim_end();
        if trimmed.is_empty() || skip_chunk(trimmed) {
            continue;
        }
        for (at, segment) in trimmed.split_word_bound_indices() {
            if !segment.chars().next().is_some_and(char::is_alphabetic) {
                continue;
            }
            if segment.chars().count() > MAX_WORD_CHARS || !worth_checking(segment) {
                continue;
            }
            let start = chunk_start + at;
            let trimmed_segment = segment.trim_matches(['\'', '\u{2019}', '\u{2018}']);
            let lead = segment.len()
                - segment
                    .trim_start_matches(['\'', '\u{2019}', '\u{2018}'])
                    .len();
            if trimmed_segment.is_empty() {
                continue;
            }
            ranges.push(start + lead..start + lead + trimmed_segment.len());
        }
    }
}

fn skip_chunk(chunk: &str) -> bool {
    let lower = chunk.to_lowercase();
    chunk.contains('@')
        || lower.contains("://")
        || lower.starts_with("www.")
        || lower.starts_with("mailto:")
        || chunk.contains(['/', '\\', '_', '#'])
        || chunk.chars().any(|c| c.is_ascii_digit())
}

/// Leaves out what is not an ordinary word: acronyms, mixed case such as
/// `iPhone` or `camelCase`, and single punctuation.
fn worth_checking(word: &str) -> bool {
    let letters: Vec<char> = word.chars().filter(|c| c.is_alphabetic()).collect();
    if letters.is_empty() {
        return false;
    }
    if letters.len() >= 2 && letters.iter().all(|c| c.is_uppercase()) {
        return false;
    }
    // A capital after the first letter: iPhone, camelCase, McDonald.
    letters.iter().skip(1).all(|c| !c.is_uppercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    const AFF: &str = "SET UTF-8\nSFX S Y 1\nSFX S 0 s .\n";
    const DIC: &str = "6\nhello\nworld\nmail/S\nfriend/S\ndon't\ncafé\n";

    fn dictionary_dir(files: &[(&str, &[u8])]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, bytes) in files {
            std::fs::write(dir.path().join(name), bytes).unwrap();
        }
        dir
    }

    fn speller(personal: Option<PathBuf>) -> (tempfile::TempDir, Speller) {
        let dir = dictionary_dir(&[("en_US.aff", AFF.as_bytes()), ("en_US.dic", DIC.as_bytes())]);
        let speller = Speller::load(&[dir.path().to_path_buf()], &["en_US".to_owned()], personal)
            .expect("dictionary loads");
        (dir, speller)
    }

    fn marked<'a>(text: &'a str, speller: &Speller) -> Vec<&'a str> {
        speller
            .misspelled(text)
            .into_iter()
            .map(|range| &text[range])
            .collect()
    }

    #[test]
    fn a_misspelled_word_is_found_and_the_rest_is_not() {
        let (_dir, speller) = speller(None);
        assert_eq!(
            marked("Hello wrold, dear friends and mails.", &speller),
            vec!["wrold", "dear", "and"]
        );
        assert_eq!(marked("Hello world", &speller), Vec::<&str>::new());
        // Apostrophes: both forms, and quotes around a word.
        assert_eq!(
            marked("don't don\u{2019}t 'hello'", &speller),
            Vec::<&str>::new()
        );
        assert_eq!(marked("café", &speller), Vec::<&str>::new());
    }

    #[test]
    fn ranges_are_byte_offsets_of_the_word() {
        let (_dir, speller) = speller(None);
        let text = "héllo wrold";
        let ranges = speller.misspelled(text);
        assert_eq!(ranges.len(), 2, "{ranges:?}");
        assert_eq!(&text[ranges[1].clone()], "wrold");
    }

    #[test]
    fn links_addresses_numbers_acronyms_quotes_and_signature_are_left_alone() {
        let (_dir, speller) = speller(None);
        let text = "see https://exmple.org/pth and bob@exmple.org or www.exmple.org\n\
                    room b12 NASA iPhone camelCase\n\
                    > quoted wrold\n\
                    wrold\n\
                    -- \n\
                    signature wrold\n";
        assert_eq!(
            marked(text, &speller),
            vec!["see", "and", "or", "room", "wrold"]
        );
    }

    #[test]
    fn suggestions_come_from_the_dictionary() {
        let (_dir, speller) = speller(None);
        let suggestions = speller.suggestions("wrold", 5);
        assert!(suggestions.contains(&"world".to_owned()), "{suggestions:?}");
        assert!(speller.suggestions("wrold", 0).is_empty());
    }

    #[test]
    fn a_learned_word_is_kept_in_the_personal_file_and_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let personal = dir.path().join("sub").join("personal.txt");
        let (_d, mut one) = speller(Some(personal.clone()));
        assert_eq!(marked("Rustmail", &one), vec!["Rustmail"]);
        one.learn("Rustmail").unwrap();
        one.learn("rustmail").unwrap();
        assert!(marked("Rustmail rustmail", &one).is_empty());
        assert_eq!(std::fs::read_to_string(&personal).unwrap(), "rustmail\n");
        let (_d, two) = speller(Some(personal));
        assert!(two.knows("Rustmail"));
    }

    #[test]
    fn dictionaries_in_other_character_sets_are_decoded() {
        // ISO8859-1: "é" is the single byte 0xE9.
        let aff = b"SET ISO8859-1\n".to_vec();
        let mut dic = b"2\ncaf".to_vec();
        dic.push(0xE9);
        dic.extend(b"\nhello\n");
        let dir = dictionary_dir(&[("fr_FR.aff", &aff), ("fr_FR.dic", &dic)]);
        let speller =
            Speller::load(&[dir.path().to_path_buf()], &["fr_FR".to_owned()], None).expect("loads");
        assert!(speller.knows("café"));
        assert!(!speller.knows("cafe"));
    }

    #[test]
    fn languages_are_listed_and_defaults_follow_the_locales() {
        let dir = dictionary_dir(&[
            ("en_US.aff", b""),
            ("en_US.dic", b""),
            ("es_ES.aff", b""),
            ("es_ES.dic", b""),
            ("lonely.dic", b""),
            ("bad name.dic", b""),
            ("bad name.aff", b""),
        ]);
        let installed = installed_languages(&[dir.path().to_path_buf()]);
        let ids: Vec<&str> = installed.iter().map(|l| l.id.as_str()).collect();
        assert_eq!(ids, ["en_US", "es_ES"]);
        let locales = |list: &[&str]| list.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            default_languages(&installed, &locales(&["es_MX.UTF-8", "en-GB"])),
            ["es_ES", "en_US"]
        );
        assert_eq!(
            default_languages(&installed, &locales(&["fr_FR"])),
            Vec::<String>::new()
        );
        assert_eq!(
            default_languages(&installed, &locales(&["en", "en_US"])),
            ["en_US"]
        );
    }

    #[test]
    fn a_missing_broken_or_hostile_dictionary_gives_nothing() {
        let dir = dictionary_dir(&[
            ("en_US.aff", b"\xff\xfe garbage"),
            ("en_US.dic", b"not a count\n"),
        ]);
        assert!(Speller::load(&[dir.path().to_path_buf()], &["en_US".into()], None).is_none());
        assert!(
            Speller::load(
                &[dir.path().to_path_buf()],
                &["../../etc/passwd".into()],
                None
            )
            .is_none()
        );
        assert!(Speller::load(&[], &["en_US".into()], None).is_none());
    }

    #[test]
    fn long_and_odd_text_does_not_panic() {
        let (_dir, speller) = speller(None);
        let text = format!(
            "{} {}\n{}",
            "a".repeat(10_000),
            "wrold ".repeat(20_000),
            "\u{200d}é'".repeat(1000)
        );
        let _ = speller.misspelled(&text);
        let _ = speller.misspelled("");
        let _ = speller.misspelled("'''  '' ’");
    }
}
