//! Standards-based CardDAV discovery and two-way contact synchronization.

pub mod discovery;
pub mod http;
pub mod sync;
pub mod task;
pub mod vcard;
pub mod xml;

use crate::error::CoreError;

/// Google's CardDAV endpoint. A connection whose address starts with this
/// signs in with the account's Google token (scope [`GOOGLE_SCOPE`]), not with
/// a password.
pub const GOOGLE_PREFIX: &str = "https://www.googleapis.com/carddav/v1/";
pub const GOOGLE_SCOPE: &str = "https://www.googleapis.com/auth/carddav";

/// Whether `url` is a Google CardDAV address.
pub fn is_google(url: &str) -> bool {
    url.starts_with(GOOGLE_PREFIX)
}

/// The default contacts list of a Google account.
pub fn google_book_url(email: &str) -> String {
    let mut url = url::Url::parse(GOOGLE_PREFIX).expect("a constant address");
    if let Ok(mut path) = url.path_segments_mut() {
        path.pop_if_empty();
        path.extend(["principals", email, "lists", "default", ""]);
    }
    url.to_string()
}

pub fn err(message: impl Into<String>) -> CoreError {
    CoreError::CardDav(message.into())
}

#[cfg(test)]
mod google_tests {
    use super::*;

    #[test]
    fn the_google_list_address_names_the_account_and_marks_a_google_connection() {
        let url = google_book_url("me+tag@example.com");
        assert_eq!(
            url,
            "https://www.googleapis.com/carddav/v1/principals/me+tag@example.com/lists/default/"
        );
        assert!(is_google(&url));
        assert!(!is_google("https://dav.example.com/carddav/v1/"));
        assert!(!is_google(
            "https://www.googleapis.com.evil.example/carddav/v1/x"
        ));
    }
}
