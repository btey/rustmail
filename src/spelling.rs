//! Spell checking in the composer, with the Hunspell dictionaries installed on
//! the computer (`rustmail_core::spelling`).
//!
//! Nothing is loaded until a message is written, the check runs off the UI
//! thread a moment after typing stops, and the dictionaries are let go again
//! when the composer closes, so reading mail costs nothing. The result moves
//! with the text: the editor keeps the underlines on their words while the
//! next check runs.

use crate::compose_editor::LazyComposeEditor;
use crate::rich_compose::RichComposeDocument;
use crate::{ActionMenuEntry, AppWindow, SpellingUi};
use rustmail_core::spelling::{self as engine, Speller};
use slint::{ComponentHandle, ModelRc, Timer, TimerMode, VecModel};
use std::cell::RefCell;
use std::collections::HashSet;
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

/// How long typing must pause before the text is checked.
const PAUSE: Duration = Duration::from_millis(600);
/// Corrections shown in the menu.
const SUGGESTIONS: usize = 6;
/// Text longer than this is not checked (a pasted book).
const MAX_CHECKED_BYTES: usize = 512 * 1024;

static ENABLED: AtomicBool = AtomicBool::new(true);

pub(crate) fn set_enabled(enabled: bool) {
    ENABLED.store(enabled, Ordering::Relaxed);
}

fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

#[derive(Default)]
struct Paths {
    dictionaries: Option<PathBuf>,
    personal: Option<PathBuf>,
}

static PATHS: Mutex<Paths> = Mutex::new(Paths {
    dictionaries: None,
    personal: None,
});

/// Where the user's own dictionaries and added words live.
pub(crate) fn set_paths(dictionaries: PathBuf, personal: PathBuf) {
    let mut paths = PATHS.lock().unwrap_or_else(PoisonError::into_inner);
    paths.dictionaries = Some(dictionaries);
    paths.personal = Some(personal);
}

/// The dictionaries in memory, or the fact that there are none to load.
enum Loaded {
    NotTried,
    None,
    Ready(Speller),
}

type SharedSpeller = Arc<Mutex<Loaded>>;

/// The languages the person chose in Settings (empty: the system's).
static CHOSEN: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// `en_US, de_DE` as a list of dictionary names.
pub(crate) fn parse_languages(text: &str) -> Vec<String> {
    text.split([',', ';', ' '])
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect()
}

pub(crate) fn set_languages(text: &str) {
    *CHOSEN.lock().unwrap_or_else(PoisonError::into_inner) = parse_languages(text);
}

/// The dictionaries found on this computer, for Settings to show.
pub(crate) fn installed_text() -> String {
    let dirs = search_dirs();
    engine::installed_languages(&dirs)
        .into_iter()
        .map(|language| language.id)
        .collect::<Vec<_>>()
        .join(", ")
}

fn search_dirs() -> Vec<PathBuf> {
    let extra = PATHS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .dictionaries
        .clone()
        .into_iter()
        .collect::<Vec<_>>();
    let mut dirs = engine::dictionary_dirs(&extra);
    if let Some(dir) = std::env::var_os("RUSTMAIL_DICTIONARY_DIR") {
        dirs.insert(0, PathBuf::from(dir));
    }
    dirs
}

/// Which dictionaries to load: the chosen ones, else those that fit the
/// locales.
pub(crate) fn languages_to_load(
    installed: &[engine::Language],
    chosen: &[String],
    locales: &[String],
) -> Vec<String> {
    if chosen.is_empty() {
        engine::default_languages(installed, locales)
    } else {
        chosen.to_vec()
    }
}

fn load() -> Loaded {
    let personal = PATHS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .personal
        .clone();
    let dirs = search_dirs();
    let installed = engine::installed_languages(&dirs);
    let locales = sys_locale::get_locales().collect::<Vec<_>>();
    let chosen = CHOSEN.lock().unwrap_or_else(PoisonError::into_inner).clone();
    let languages = languages_to_load(&installed, &chosen, &locales);
    match Speller::load(&dirs, &languages, personal) {
        Some(speller) => Loaded::Ready(speller),
        None => Loaded::None,
    }
}

struct Service {
    app: slint::Weak<AppWindow>,
    document: Rc<RefCell<RichComposeDocument>>,
    editor: Rc<RefCell<LazyComposeEditor>>,
    timer: Timer,
    speller: SharedSpeller,
    /// The text the last check was asked for.
    asked: String,
    /// Words not to mark again until the composer closes.
    ignored: HashSet<String>,
    /// The word the menu is open on: where it is and what it says.
    menu_word: Option<(Range<usize>, String)>,
    menu_suggestions: Vec<String>,
}

thread_local! {
    static SERVICE: RefCell<Option<Service>> = const { RefCell::new(None) };
}

/// Hook the composer's document and editor up. Called once at startup.
pub(crate) fn install(
    app: &AppWindow,
    document: Rc<RefCell<RichComposeDocument>>,
    editor: Rc<RefCell<LazyComposeEditor>>,
) {
    SERVICE.with(|slot| {
        *slot.borrow_mut() = Some(Service {
            app: app.as_weak(),
            document,
            editor,
            timer: Timer::default(),
            speller: Arc::new(Mutex::new(Loaded::NotTried)),
            asked: String::new(),
            ignored: HashSet::new(),
            menu_word: None,
            menu_suggestions: Vec::new(),
        });
    });
    app.global::<SpellingUi>().on_menu_requested(|_x, _y| open_menu());
    let weak = app.as_weak();
    app.global::<SpellingUi>().on_action(move |id| {
        if let Some(app) = weak.upgrade() {
            run_action(&app, id.as_str());
        }
    });
}

/// The document changed or was drawn: check it after a pause.
pub(crate) fn note_document(text: &str) {
    SERVICE.with(|slot| {
        let mut slot = slot.borrow_mut();
        let Some(service) = slot.as_mut() else {
            return;
        };
        if !enabled() || text.len() > MAX_CHECKED_BYTES {
            return;
        }
        if text == service.asked {
            return;
        }
        service.asked.clear();
        service.asked.push_str(text);
        let wanted = text.to_owned();
        service.timer.start(TimerMode::SingleShot, PAUSE, move || {
            check_later(wanted.clone());
        });
    });
}

/// The chosen languages changed: load the dictionaries again and re-check.
pub(crate) fn languages_changed() {
    SERVICE.with(|slot| {
        if let Some(service) = slot.borrow().as_ref() {
            *service
                .speller
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Loaded::NotTried;
        }
    });
    recheck_now();
}

/// Check again now, or clear the underlines when checking was switched off.
pub(crate) fn recheck_now() {
    let text = SERVICE.with(|slot| {
        let mut slot = slot.borrow_mut();
        let service = slot.as_mut()?;
        service.asked.clear();
        let document = service.document.try_borrow().ok()?;
        Some(document.text().to_owned())
    });
    let Some(text) = text else {
        return;
    };
    if enabled() {
        note_document(&text);
    } else {
        apply_ranges(&text, Vec::new());
    }
}

/// The composer closed: let the dictionaries go.
pub(crate) fn release() {
    SERVICE.with(|slot| {
        let mut slot = slot.borrow_mut();
        if let Some(service) = slot.as_mut() {
            service.timer.stop();
            service.asked.clear();
            service.ignored.clear();
            service.menu_word = None;
            *service
                .speller
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Loaded::NotTried;
        }
    });
}

fn check_later(text: String) {
    let speller = SERVICE.with(|slot| slot.borrow().as_ref().map(|s| Arc::clone(&s.speller)));
    let Some(speller) = speller else {
        return;
    };
    std::thread::spawn(move || {
        let ranges = {
            let mut guard = speller.lock().unwrap_or_else(PoisonError::into_inner);
            if matches!(*guard, Loaded::NotTried) {
                *guard = load();
            }
            match &*guard {
                Loaded::Ready(speller) => speller.misspelled(&text),
                _ => Vec::new(),
            }
        };
        let _ = slint::invoke_from_event_loop(move || apply_ranges(&text, ranges));
    });
}

/// Underline `ranges` if the document still says `text`.
fn apply_ranges(text: &str, ranges: Vec<Range<usize>>) {
    let parts = SERVICE.with(|slot| {
        let slot = slot.borrow();
        let service = slot.as_ref()?;
        Some((
            service.app.upgrade()?,
            Rc::clone(&service.document),
            Rc::clone(&service.editor),
            service.ignored.clone(),
        ))
    });
    let Some((app, document, editor, ignored)) = parts else {
        return;
    };
    let Ok(document) = document.try_borrow() else {
        return;
    };
    let Ok(mut editor) = editor.try_borrow_mut() else {
        return;
    };
    // The text moved on while the check ran: the next check will come.
    if document.text() != text {
        return;
    }
    let ranges = ranges
        .into_iter()
        .filter(|range| {
            text.get(range.clone())
                .is_some_and(|word| !ignored.contains(&word.to_lowercase()))
        })
        .collect();
    editor.set_misspellings(text, ranges);
    // Draw again with the underlines.
    crate::compose_controller::apply_compose_editor_surface(
        &app,
        &document,
        document.selection(),
        &mut editor,
    );
}

/// Fill the menu for the word at the caret, which a right click just placed.
fn open_menu() {
    let prepared = SERVICE.with(|slot| {
        let mut slot = slot.borrow_mut();
        let service = slot.as_mut()?;
        let app = service.app.upgrade()?;
        let document = service.document.try_borrow().ok()?;
        let mut editor = service.editor.try_borrow_mut().ok()?;
        let caret = usize::try_from(document.selection().end).ok()?;
        let range = editor.misspelling_at(&document, caret)?;
        let word = document.text().get(range.clone())?.to_owned();
        Some((app, range, word, Arc::clone(&service.speller)))
    });
    let entries = ModelRc::new(VecModel::<ActionMenuEntry>::default());
    let Some((app, range, word, speller)) = prepared else {
        SERVICE.with(|slot| {
            if let Some(service) = slot.borrow_mut().as_mut() {
                service.menu_word = None;
            }
        });
        if let Some(app) = SERVICE.with(|slot| slot.borrow().as_ref().and_then(|s| s.app.upgrade())) {
            app.global::<SpellingUi>().set_entries(entries);
        }
        return;
    };
    // The dictionaries are already loaded (the word is underlined); a lookup
    // takes a few milliseconds.
    let suggestions = match &*speller.lock().unwrap_or_else(PoisonError::into_inner) {
        Loaded::Ready(speller) => speller.suggestions(&word, SUGGESTIONS),
        _ => Vec::new(),
    };
    let entry = |id: String, title: String| ActionMenuEntry {
        id: id.into(),
        title: title.into(),
        icon: Default::default(),
        disabled: false,
        destructive: false,
    };
    let model = VecModel::<ActionMenuEntry>::default();
    for (index, suggestion) in suggestions.iter().enumerate() {
        model.push(entry(format!("s:{index}"), suggestion.clone()));
    }
    if suggestions.is_empty() {
        model.push(ActionMenuEntry {
            disabled: true,
            ..entry("none".into(), app.global::<SpellingUi>().get_no_suggestions_text().to_string())
        });
    }
    model.push(entry("ignore".into(), app.global::<SpellingUi>().get_ignore_text().to_string()));
    model.push(entry("learn".into(), app.global::<SpellingUi>().get_learn_text().to_string()));
    SERVICE.with(|slot| {
        if let Some(service) = slot.borrow_mut().as_mut() {
            service.menu_word = Some((range, word));
            service.menu_suggestions = suggestions;
        }
    });
    app.global::<SpellingUi>().set_entries(ModelRc::new(model));
}

fn run_action(app: &AppWindow, id: &str) {
    let target = SERVICE.with(|slot| {
        let slot = slot.borrow();
        let service = slot.as_ref()?;
        let (range, word) = service.menu_word.clone()?;
        let replacement = id
            .strip_prefix("s:")
            .and_then(|index| index.parse::<usize>().ok())
            .and_then(|index| service.menu_suggestions.get(index).cloned());
        Some((range, word, replacement))
    });
    let Some((range, word, replacement)) = target else {
        return;
    };
    match id {
        "ignore" => {
            SERVICE.with(|slot| {
                if let Some(service) = slot.borrow_mut().as_mut() {
                    service.ignored.insert(word.to_lowercase());
                }
            });
            recheck_now();
        }
        "learn" => {
            let speller = SERVICE.with(|slot| slot.borrow().as_ref().map(|s| Arc::clone(&s.speller)));
            if let Some(speller) = speller
                && let Loaded::Ready(speller) =
                    &mut *speller.lock().unwrap_or_else(PoisonError::into_inner)
                && let Err(error) = speller.learn(&word)
            {
                tracing::warn!(%error, "could not save the word to the personal dictionary");
            }
            recheck_now();
        }
        _ => {
            let Some(replacement) = replacement else {
                return;
            };
            replace_word(app, range, &word, &replacement);
        }
    }
}

/// Put `replacement` where the misspelled word is, if the text still has it
/// there.
fn replace_word(app: &AppWindow, range: Range<usize>, word: &str, replacement: &str) {
    let parts = SERVICE.with(|slot| {
        let slot = slot.borrow();
        let service = slot.as_ref()?;
        Some((Rc::clone(&service.document), Rc::clone(&service.editor)))
    });
    let Some((document, editor)) = parts else {
        return;
    };
    let mut document = document.borrow_mut();
    // The menu may have been open while the text changed.
    let current = {
        let mut editor = editor.borrow_mut();
        editor.misspelling_at(&document, range.end)
    };
    let Some(range) = current.filter(|r| document.text().get(r.clone()) == Some(word)) else {
        return;
    };
    let _ = document.update_selection(range.start as i32, range.end as i32);
    let selection = document.insert_text(replacement);
    crate::compose_controller::apply_rich_compose(app, &document, selection, &mut editor.borrow_mut());
}

#[cfg(test)]
mod tests {
    // The tests pass one range on purpose: a list holding a single word.
    #![allow(clippy::single_range_in_vec_init)]

    use super::*;
    use slint::Model;
    use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};

    struct Headless(Rc<MinimalSoftwareWindow>);
    impl slint::platform::Platform for Headless {
        fn create_window_adapter(
            &self,
        ) -> Result<Rc<dyn slint::platform::WindowAdapter>, slint::PlatformError> {
            Ok(self.0.clone())
        }
    }

    fn speller(dir: &std::path::Path) -> Speller {
        std::fs::write(dir.join("en_US.aff"), "SET UTF-8\n").unwrap();
        std::fs::write(dir.join("en_US.dic"), "4\nhello\nworld\nword\nagain\n").unwrap();
        Speller::load(
            &[dir.to_path_buf()],
            &["en_US".to_owned()],
            Some(dir.join("personal.txt")),
        )
        .unwrap()
    }

    #[test]
    fn the_menu_corrects_ignores_and_learns_a_word_through_the_composer() {
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        slint::platform::set_platform(Box::new(Headless(window))).unwrap();
        let app = AppWindow::new().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let document = Rc::new(RefCell::new(RichComposeDocument::default()));
        let editor = Rc::new(RefCell::new(LazyComposeEditor::default()));
        install(&app, Rc::clone(&document), Rc::clone(&editor));
        SERVICE.with(|slot| {
            let slot = slot.borrow();
            let service = slot.as_ref().unwrap();
            *service.speller.lock().unwrap() = Loaded::Ready(speller(dir.path()));
        });

        let text = "hello wrold again, wrold";
        document.borrow_mut().synchronize(text, 8, 8);
        let ranges = SERVICE.with(|slot| {
            match &*slot.borrow().as_ref().unwrap().speller.lock().unwrap() {
                Loaded::Ready(speller) => speller.misspelled(text),
                _ => unreachable!(),
            }
        });
        assert_eq!(ranges, vec![6..11, 19..24]);
        apply_ranges(text, ranges.clone());
        assert_eq!(editor.borrow_mut().misspelling_at(&document.borrow(), 8), Some(6..11));
        assert_eq!(editor.borrow_mut().misspelling_at(&document.borrow(), 2), None);

        // A result for text that has since changed is not applied.
        apply_ranges("something else", vec![0..4]);
        assert_eq!(editor.borrow_mut().misspelling_at(&document.borrow(), 2), None);

        // Right click on a word: corrections, then Ignore and Add.
        open_menu();
        let entries: Vec<(String, String)> = app
            .global::<SpellingUi>()
            .get_entries()
            .iter()
            .map(|e| (e.id.to_string(), e.title.to_string()))
            .collect();
        assert!(entries.iter().any(|(id, title)| id.starts_with("s:") && title == "world"), "{entries:?}");
        assert!(entries.iter().any(|(id, _)| id == "ignore"));
        assert!(entries.iter().any(|(id, _)| id == "learn"));
        let wanted = entries.iter().find(|(_, title)| title == "world").unwrap().0.clone();
        run_action(&app, &wanted);
        assert_eq!(document.borrow().text(), "hello world again, wrold");

        // No menu on a word that is spelled right.
        document.borrow_mut().update_selection(2, 2);
        open_menu();
        assert_eq!(app.global::<SpellingUi>().get_entries().row_count(), 0);

        // Ignore: the word is not marked again in this message.
        let text = document.borrow().text().to_owned();
        let ranges = vec![text.rfind("wrold").unwrap()..text.len()];
        apply_ranges(&text, ranges.clone());
        document.borrow_mut().update_selection(ranges[0].end as i32, ranges[0].end as i32);
        open_menu();
        run_action(&app, "ignore");
        apply_ranges(&text, ranges.clone());
        assert_eq!(editor.borrow_mut().misspelling_at(&document.borrow(), ranges[0].end), None);

        // Add to dictionary: the speller knows it and the file has it.
        SERVICE.with(|slot| slot.borrow_mut().as_mut().unwrap().ignored.clear());
        apply_ranges(&text, ranges.clone());
        open_menu();
        run_action(&app, "learn");
        assert!(std::fs::read_to_string(dir.path().join("personal.txt")).unwrap().contains("wrold"));

        // Closing the composer lets the dictionaries go.
        release();
        SERVICE.with(|slot| {
            let slot = slot.borrow();
            assert!(matches!(
                *slot.as_ref().unwrap().speller.lock().unwrap(),
                Loaded::NotTried
            ));
        });
    }

    #[test]
    fn chosen_languages_win_over_the_locale_and_an_empty_choice_follows_it() {
        assert_eq!(parse_languages(" en_US, de_DE ;fr_FR"), ["en_US", "de_DE", "fr_FR"]);
        assert!(parse_languages("  ").is_empty());
        let installed: Vec<_> = ["de_DE", "en_US"]
            .into_iter()
            .map(|id| engine::Language { id: id.into() })
            .collect();
        let locales = vec!["en_GB".to_owned()];
        assert_eq!(languages_to_load(&installed, &[], &locales), ["en_US"]);
        let chosen = vec!["de_DE".to_owned()];
        assert_eq!(languages_to_load(&installed, &chosen, &locales), ["de_DE"]);
        // A chosen language that is not installed loads nothing (no dictionary
        // is guessed in its place).
        let dir = tempfile::tempdir().unwrap();
        assert!(Speller::load(&[dir.path().to_path_buf()], &["xx_XX".to_owned()], None).is_none());
    }

}
