//! Creates the three databases (mail, calendar, files) in a folder, with every
//! migration applied, so the `sqlite3` tool can check them:
//! `cargo run -p rustmail-core --example db_probe -- <empty folder>`
use rustmail_core::db::Db;

fn main() {
    let dir = std::path::PathBuf::from(std::env::args().nth(1).expect("folder"));
    std::fs::create_dir_all(&dir).expect("folder");
    drop(Db::open(&dir.join("mail.db")).expect("mail db"));
    drop(Db::open_calendar(&dir.join("calendar.db")).expect("calendar db"));
    drop(Db::open_files(&dir.join("files.db")).expect("files db"));
}
