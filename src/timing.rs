//! Timing notes for steps that should be fast, printed to the terminal the app
//! was started from. A step that took over a second is always reported;
//! `RUSTMAIL_TIMING=1` reports every one.

use std::time::Duration;

/// Reports how long `what` took, when it was slow or when timing is on.
pub(crate) fn note(what: &str, took: Duration, detail: &str) {
    let all = std::env::var_os("RUSTMAIL_TIMING").is_some_and(|value| value == "1");
    if took >= Duration::from_secs(1) || all {
        eprintln!("rustmail timing: {what} took {took:.2?} ({detail})");
    }
}
