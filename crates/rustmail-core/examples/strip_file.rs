//! Runs the hidden-detail remover of "Remove hidden details from files I send"
//! on files, for checking its output with real tools (`ffprobe`, `exiftool`,
//! `tar`, an office program):
//! `cargo run -p rustmail-core --example strip_file -- in.mp3 out-folder`
//! writes `out-folder/<name>` for each input that changed and says so.
fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 2 {
        eprintln!("usage: strip_file <file>... <output folder>");
        std::process::exit(2);
    }
    let out = std::path::PathBuf::from(args.pop().unwrap_or_default());
    std::fs::create_dir_all(&out).expect("output folder");
    for input in args {
        let bytes = std::fs::read(&input).expect("input file");
        let name = std::path::Path::new(&input)
            .file_name()
            .expect("file name")
            .to_owned();
        match rustmail_core::metadata_strip::strip(&bytes) {
            Some(stripped) => {
                std::fs::write(out.join(&name), stripped).expect("write");
                println!("changed   {input}");
            }
            None => println!("unchanged {input}"),
        }
    }
}
