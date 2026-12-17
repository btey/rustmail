// The settings export builds one large `json!` object.
#![recursion_limit = "256"]

// Keep the application implementation in one compilation unit while exposing
// it to the thin desktop platform launcher.
pub use rustmail_core;
include!("main.rs");
