//! Qubes OS: preview attachments only after a disposable has converted them
//! (Settings > Qubes OS features > "Preview attachments in a disposable").
//!
//! The preview code parses attachments, and attachments are chosen by whoever
//! wrote the mail. With this option on, a PDF is first sent to a disposable by
//! `qvm-convert-pdf`, which gives back a PDF made only of pictures of its
//! pages, and an image by `qvm-convert-img`, which gives back a plain PNG
//! rebuilt from the pixels the disposable decoded (usage and behaviour from
//! that program's own man page: `qvm-convert-img input-file output-file`, the
//! picture is processed in a disposable, converted to a simple RGBA form and
//! stripped of metadata); only the converted file is shown. Plain text is shown
//! as it is. Every other type is refused with the reason rather than parsed in
//! this qube: refusing is the point. See ROADMAP Q1.

use std::path::Path;
use std::time::Duration;

/// The converter program of the Qubes PDF converter package.
const CONVERT_PDF: &str = "qvm-convert-pdf";
/// The converter program of the Qubes image converter package.
const CONVERT_IMG: &str = "qvm-convert-img";
/// Picture types the converter's GraphicsMagick reads; each is only ever
/// opened in the disposable.
const IMAGE_TYPES: [&str; 6] = [
    "image/png",
    "image/jpeg",
    "image/gif",
    "image/bmp",
    "image/webp",
    "image/tiff",
];
const MAX_TRUSTED_BYTES: u64 = 64 * 1024 * 1024;
const WAIT: Duration = Duration::from_secs(180);

/// True when the option is on (master switch and the preview choice).
pub(crate) async fn wanted(core: &rustmail_core::Core) -> bool {
    core.get_settings()
        .await
        .is_ok_and(|s| s.qubes_features && s.qubes_preview_disposable)
}

fn media(mime: &str) -> String {
    mime.split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

/// What may be shown for this type with the option on: the bytes to hand to
/// the viewer and their type, or the reason it may not.
pub(crate) async fn trusted(bytes: Vec<u8>, mime: &str) -> Result<(Vec<u8>, String), String> {
    match media(mime).as_str() {
        "application/pdf" => convert_pdf(CONVERT_PDF, bytes)
            .await
            .map(|pdf| (pdf, "application/pdf".to_owned())),
        kind if IMAGE_TYPES.contains(&kind) => convert_image(CONVERT_IMG, bytes)
            .await
            .map(|png| (png, "image/png".to_owned())),
        "text/plain" => Ok((bytes, "text/plain".to_owned())),
        _ => Err(
            "Previews are made in a disposable, which handles PDF files and pictures here. Use Open with another qube for this file, or turn the preview option off in Settings."
                .into(),
        ),
    }
}

/// Converts one PDF with `program` (a path or a name on `PATH`) inside a
/// private folder and returns the converted file. The original is never run
/// or shown. The folder is removed afterwards.
pub(crate) async fn convert_pdf(program: &str, bytes: Vec<u8>) -> Result<Vec<u8>, String> {
    let dir = tempfile::Builder::new()
        .prefix("rustmail-convert-")
        .tempdir()
        .map_err(|error| error.to_string())?;
    // A random name made by the system, created private (0600).
    let (_file, input) = tempfile::Builder::new()
        .prefix("attachment-")
        .suffix(".pdf")
        .tempfile_in(dir.path())
        .map_err(|error| error.to_string())?
        .keep()
        .map_err(|error| error.to_string())?;
    write_private(&input, &bytes)?;
    let stem = input
        .file_stem()
        .map(|name| name.to_string_lossy().into_owned())
        .ok_or("no file name")?;
    let run = tokio::process::Command::new(program)
        .arg(&input)
        .current_dir(dir.path())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .status();
    let status = match tokio::time::timeout(WAIT, run).await {
        Ok(Ok(status)) => status,
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!(
                "{program} was not found. Install the Qubes PDF converter, or turn the preview option off in Settings."
            ));
        }
        Ok(Err(error)) => return Err(format!("{program}: {error}")),
        Err(_) => return Err("The disposable took too long to convert the file.".into()),
    };
    // The converter moves the original to ~/QubesUntrustedPDFs; take our copy
    // out of there again, by its exact name only.
    remove_original(&format!("{stem}.pdf"));
    if !status.success() {
        return Err(format!("{program} ended with {status}; nothing is shown."));
    }
    let output = dir.path().join(format!("{stem}.trusted.pdf"));
    let meta = std::fs::symlink_metadata(&output)
        .map_err(|_| "The converter made no file; nothing is shown.".to_owned())?;
    if !meta.is_file() || meta.file_type().is_symlink() || meta.len() > MAX_TRUSTED_BYTES {
        return Err("The converted file cannot be used; nothing is shown.".into());
    }
    std::fs::read(&output).map_err(|error| error.to_string())
}

/// Converts one picture with `program` (`qvm-convert-img input output`) inside
/// a private folder and returns the PNG it wrote. The original is never opened
/// here; the folder is removed afterwards. The output must be a PNG (checked by
/// its signature) of a bounded size, or nothing is shown.
pub(crate) async fn convert_image(program: &str, bytes: Vec<u8>) -> Result<Vec<u8>, String> {
    let dir = tempfile::Builder::new()
        .prefix("rustmail-convert-")
        .tempdir()
        .map_err(|error| error.to_string())?;
    let (_file, input) = tempfile::Builder::new()
        .prefix("picture-")
        .suffix(".img")
        .tempfile_in(dir.path())
        .map_err(|error| error.to_string())?
        .keep()
        .map_err(|error| error.to_string())?;
    write_private(&input, &bytes)?;
    let output = dir.path().join("converted.png");
    let run = tokio::process::Command::new(program)
        .arg(&input)
        .arg(&output)
        .current_dir(dir.path())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .status();
    let status = match tokio::time::timeout(WAIT, run).await {
        Ok(Ok(status)) => status,
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!(
                "{program} was not found. Install the Qubes image converter, or turn the preview option off in Settings."
            ));
        }
        Ok(Err(error)) => return Err(format!("{program}: {error}")),
        Err(_) => return Err("The disposable took too long to convert the picture.".into()),
    };
    if !status.success() {
        return Err(format!("{program} ended with {status}; nothing is shown."));
    }
    let meta = std::fs::symlink_metadata(&output)
        .map_err(|_| "The converter made no file; nothing is shown.".to_owned())?;
    if !meta.is_file() || meta.file_type().is_symlink() || meta.len() > MAX_TRUSTED_BYTES {
        return Err("The converted file cannot be used; nothing is shown.".into());
    }
    let png = std::fs::read(&output).map_err(|error| error.to_string())?;
    if !png.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Err("The converted file is not a PNG picture; nothing is shown.".into());
    }
    Ok(png)
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    std::fs::write(path, bytes).map_err(|error| error.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn remove_original(name: &str) {
    let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from) else {
        return;
    };
    let path = home.join("QubesUntrustedPDFs").join(name);
    if std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file() && !m.file_type().is_symlink()) {
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn fake_converter(dir: &Path, body: &str) -> String {
        let path = dir.join("fake-convert");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.to_string_lossy().into_owned()
    }

    #[tokio::test]
    async fn only_the_converted_file_is_returned() {
        let tools = tempfile::tempdir().unwrap();
        // Like qvm-convert-pdf: the output is named after the input.
        let program = fake_converter(
            tools.path(),
            "in=\"$1\"; out=\"${in%.pdf}.trusted.pdf\"; printf 'CONVERTED' > \"$out\"; rm -f \"$in\"",
        );
        let pdf = convert_pdf(&program, b"%PDF-evil".to_vec()).await.unwrap();
        assert_eq!(pdf, b"CONVERTED");
    }

    #[tokio::test]
    async fn a_failed_or_missing_conversion_shows_nothing() {
        let tools = tempfile::tempdir().unwrap();
        let failing = fake_converter(tools.path(), "exit 3");
        let error = convert_pdf(&failing, b"%PDF".to_vec()).await.unwrap_err();
        assert!(error.contains("nothing is shown"), "{error}");
        // Exit 0 without an output file is a failure too.
        let silent = fake_converter(tools.path(), "exit 0");
        assert!(convert_pdf(&silent, b"%PDF".to_vec()).await.is_err());
        let error = convert_pdf("/nonexistent/qvm-convert-pdf", b"%PDF".to_vec())
            .await
            .unwrap_err();
        assert!(error.contains("not found"), "{error}");
    }

    #[tokio::test]
    async fn a_picture_is_shown_only_as_the_png_the_converter_wrote() {
        let tools = tempfile::tempdir().unwrap();
        // Like qvm-convert-img: input and output are the two arguments.
        let good = fake_converter(
            tools.path(),
            "printf '\\211PNG\\r\\n\\032\\nPIXELS' > \"$2\"",
        );
        let png = convert_image(&good, b"GIF89a-evil".to_vec()).await.unwrap();
        assert!(png.starts_with(b"\x89PNG") && png.ends_with(b"PIXELS"));
        // Anything that is not a PNG is not shown, nor is a failure or a
        // missing program or output.
        let not_png = fake_converter(tools.path(), "printf '<svg/>' > \"$2\"");
        assert!(convert_image(&not_png, b"x".to_vec()).await.unwrap_err().contains("not a PNG"));
        let failing = fake_converter(tools.path(), "exit 3");
        assert!(convert_image(&failing, b"x".to_vec()).await.is_err());
        let silent = fake_converter(tools.path(), "exit 0");
        assert!(convert_image(&silent, b"x".to_vec()).await.is_err());
        let error = convert_image("/nonexistent/qvm-convert-img", b"x".to_vec())
            .await
            .unwrap_err();
        assert!(error.contains("not found"), "{error}");
    }

    #[tokio::test]
    async fn other_types_are_refused_not_parsed_here() {
        let (text, mime) = trusted(b"hello".to_vec(), "text/plain; charset=utf-8")
            .await
            .unwrap();
        assert_eq!((text.as_slice(), mime.as_str()), (&b"hello"[..], "text/plain"));
        for mime in ["application/vnd.ms-excel", "text/html", "image/svg+xml", ""] {
            let error = trusted(b"x".to_vec(), mime).await.unwrap_err();
            assert!(error.contains("disposable"), "{mime}: {error}");
        }
    }
}
