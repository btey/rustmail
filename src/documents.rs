//! Native document access boundary. Providers import into private staging and
//! export completed files; content-provider URIs never reach filesystem APIs.
use std::{future::Future, path::PathBuf, pin::Pin};
pub type DocumentFuture<T> = Pin<Box<dyn Future<Output = Result<T, String>> + Send>>;
/// Owns a native import copy until Core has staged it. Dropping a cancelled
/// request or an unread channel result must release the copy as well.
pub struct ImportedDocument {
    path: PathBuf,
    cleanup: Option<Box<dyn FnOnce(PathBuf) + Send>>,
}
impl ImportedDocument {
    pub fn source(path: PathBuf) -> Self {
        Self {
            path,
            cleanup: None,
        }
    }
    pub fn temporary(path: PathBuf, cleanup: impl FnOnce(PathBuf) + Send + 'static) -> Self {
        Self {
            path,
            cleanup: Some(Box::new(cleanup)),
        }
    }
    pub fn path(&self) -> &std::path::Path {
        &self.path
    }
}
impl Drop for ImportedDocument {
    fn drop(&mut self) {
        if let Some(cleanup) = self.cleanup.take() {
            cleanup(self.path.clone());
        }
    }
}
/// Runs cancellation even when a task is aborted while awaiting a picker.
pub struct DocumentRequestGuard(pub Box<dyn FnOnce() + Send>);
impl Drop for DocumentRequestGuard {
    fn drop(&mut self) {
        (std::mem::replace(&mut self.0, Box::new(|| {})))();
    }
}
/// How a desktop file dialog presents one request. Hosts whose system picker
/// has no title or file-type filter ignore it.
#[derive(Clone, Default)]
pub struct DocumentDialog {
    pub title: String,
    /// Filter name and the extensions it offers.
    pub filter: Option<(String, &'static [&'static str])>,
}
impl DocumentDialog {
    pub fn titled(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            filter: None,
        }
    }
}
pub trait DocumentProvider: Send + Sync {
    fn import(&self) -> DocumentFuture<Option<ImportedDocument>>;
    fn export(&self, path: PathBuf, name: String) -> DocumentFuture<bool>;
    fn import_with(&self, _dialog: DocumentDialog) -> DocumentFuture<Option<ImportedDocument>> {
        self.import()
    }
    fn export_with(
        &self,
        path: PathBuf,
        name: String,
        _dialog: DocumentDialog,
    ) -> DocumentFuture<bool> {
        self.export(path, name)
    }
    /// Saves several documents for one user action. `None` means the user
    /// chose not to. The default asks for each; the desktop asks for a folder.
    fn export_many(
        &self,
        files: Vec<(PathBuf, String)>,
        dialog: DocumentDialog,
    ) -> DocumentFuture<Option<usize>> {
        let exports = files
            .into_iter()
            .map(|(path, name)| self.export_with(path, name, dialog.clone()))
            .collect::<Vec<_>>();
        Box::pin(async move {
            let mut saved = 0;
            for export in exports {
                if !export.await? {
                    break;
                }
                saved += 1;
            }
            Ok((saved > 0).then_some(saved))
        })
    }
    /// Imports the documents for one user action (compose attachments). The
    /// default opens a single-document picker once; hosts with a multi-select
    /// picker override it. `limit` bounds how many copies a host makes;
    /// hosts that return source paths need not apply it.
    fn import_many(
        &self,
        _limit: usize,
        dialog: DocumentDialog,
    ) -> DocumentFuture<Vec<ImportedDocument>> {
        let import = self.import_with(dialog);
        Box::pin(async move { Ok(import.await?.into_iter().collect()) })
    }
}
/// Runs one document request and hands its result to `on_ready` on the UI
/// thread. Providers rely on Tokio timers and file I/O, so the request runs on
/// the runtime while the event loop keeps going, which desktop dialogs need.
/// Every picker and export goes through here, so a host that must keep the
/// presentation thread idle while its picker covers the window changes only
/// this function.
pub(crate) fn run_request<T: Send + 'static>(
    runtime: &tokio::runtime::Runtime,
    request: DocumentFuture<T>,
    on_ready: impl FnOnce(Result<T, String>) + 'static,
) {
    let request = runtime.spawn(request);
    let abort = request.abort_handle();
    let on_ready = std::rc::Rc::new(std::cell::Cell::new(Some(on_ready)));
    let pending = std::rc::Rc::clone(&on_ready);
    let spawned = slint::spawn_local(async move {
        let result = request.await.unwrap_or_else(|error| Err(error.to_string()));
        if let Some(on_ready) = pending.take() {
            on_ready(result);
        }
    });
    if let Err(error) = spawned {
        abort.abort();
        if let Some(on_ready) = on_ready.take() {
            on_ready(Err(error.to_string()));
        }
    }
}
/// Desktop file dialogs. Mobile hosts inject their own provider through
/// `PlatformContext::app_private`.
#[cfg(desktop)]
pub fn default_provider() -> std::sync::Arc<dyn DocumentProvider> {
    std::sync::Arc::new(DesktopDocuments)
}
pub(crate) fn safe_name(name: &str) -> String {
    // Bidirectional controls would make the saved file read as another, an
    // `.exe` as `invoice_exe.pdf`.
    let name = rustmail_core::mime::without_bidi_controls(name);
    if rustmail_core::files::validate_name(&name).is_ok() {
        name.into_owned()
    } else {
        "download".into()
    }
}

/// `name`, or `name (2)` and so on while a file of that name is in `folder`.
/// A link there counts as a file, wherever it points.
fn free_name(folder: &std::path::Path, name: &str) -> Result<PathBuf, String> {
    let (stem, extension) = match name.rfind('.') {
        Some(at) if at > 0 => name.split_at(at),
        _ => (name, ""),
    };
    (1..1000)
        .map(|number| match number {
            1 => folder.join(name),
            _ => {
                // Room for the number within the 255 bytes a name may have.
                let mut end = stem.len().min(240_usize.saturating_sub(extension.len()));
                while !stem.is_char_boundary(end) {
                    end -= 1;
                }
                folder.join(format!("{} ({number}){extension}", &stem[..end]))
            }
        })
        .find(|path| path.symlink_metadata().is_err())
        .ok_or_else(|| format!("too many files are already named {name}"))
}

/// Copy cached files into `folder` without replacing anything in it.
async fn save_into_folder(
    folder: &std::path::Path,
    files: &[(PathBuf, String)],
) -> Result<usize, String> {
    for (saved, (source, name)) in files.iter().enumerate() {
        let destination = free_name(folder, name)?;
        rustmail_core::files::save_cached_file(source, &destination)
            .await
            .map_err(|e| format!("{name}: {e} ({saved}/{})", files.len()))?;
    }
    Ok(files.len())
}

#[cfg(desktop)]
struct DesktopDocuments;
#[cfg(desktop)]
impl DocumentDialog {
    fn file_dialog(&self) -> rfd::AsyncFileDialog {
        let dialog = rfd::AsyncFileDialog::new().set_title(&self.title);
        match &self.filter {
            Some((name, extensions)) => dialog.add_filter(name, extensions),
            None => dialog,
        }
    }
}
#[cfg(desktop)]
impl DocumentProvider for DesktopDocuments {
    fn import(&self) -> DocumentFuture<Option<ImportedDocument>> {
        self.import_with(DocumentDialog::titled("Upload file"))
    }
    fn export(&self, path: PathBuf, name: String) -> DocumentFuture<bool> {
        self.export_with(path, name, DocumentDialog::titled("Download file"))
    }
    fn import_with(&self, dialog: DocumentDialog) -> DocumentFuture<Option<ImportedDocument>> {
        Box::pin(async move {
            Ok(dialog
                .file_dialog()
                .pick_file()
                .await
                .map(|f| ImportedDocument::source(f.path().to_owned())))
        })
    }
    fn import_many(
        &self,
        _limit: usize,
        dialog: DocumentDialog,
    ) -> DocumentFuture<Vec<ImportedDocument>> {
        Box::pin(async move {
            Ok(dialog
                .file_dialog()
                .pick_files()
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|file| ImportedDocument::source(file.path().to_owned()))
                .collect())
        })
    }
    fn export_many(
        &self,
        files: Vec<(PathBuf, String)>,
        dialog: DocumentDialog,
    ) -> DocumentFuture<Option<usize>> {
        Box::pin(async move {
            let Some(folder) = dialog.file_dialog().pick_folder().await else {
                return Ok(None);
            };
            save_into_folder(folder.path(), &files).await.map(Some)
        })
    }
    fn export_with(
        &self,
        path: PathBuf,
        name: String,
        dialog: DocumentDialog,
    ) -> DocumentFuture<bool> {
        Box::pin(async move {
            let Some(file) = dialog.file_dialog().set_file_name(name).save_file().await else {
                return Ok(false);
            };
            // The dialog has already asked about a file of that name.
            rustmail_core::files::replace_with_cached_file(&path, file.path())
                .await
                .map_err(|e| e.to_string())?;
            Ok(true)
        })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn saved_names_keep_no_bidirectional_controls() {
        assert_eq!(safe_name("invoice_\u{202E}fdp.exe"), "invoice_fdp.exe");
        assert_eq!(safe_name("\u{2067}report\u{2069}.pdf"), "report.pdf");
        assert_eq!(safe_name("\u{202E}"), "download");
    }

    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    fn imported(path: PathBuf, drops: Arc<AtomicUsize>) -> ImportedDocument {
        ImportedDocument::temporary(path, move |path| {
            std::fs::remove_file(path).unwrap();
            drops.fetch_add(1, Ordering::SeqCst);
        })
    }

    #[tokio::test]
    async fn cancellation_releases_delivered_but_unread_import() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("copy");
        std::fs::write(&path, "private attachment").unwrap();
        let drops = Arc::new(AtomicUsize::new(0));
        let (sender, receiver) = tokio::sync::oneshot::channel();
        assert!(sender.send(imported(path.clone(), drops.clone())).is_ok());
        drop(receiver);
        assert!(!path.exists());
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn late_result_releases_import_after_cancellation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("copy");
        std::fs::write(&path, "private attachment").unwrap();
        let drops = Arc::new(AtomicUsize::new(0));
        let (sender, receiver) = tokio::sync::oneshot::channel();
        drop(receiver);
        drop(sender.send(imported(path.clone(), drops.clone())));
        assert!(!path.exists());
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn aborting_task_cancels_request_and_releases_staging_source() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("copy");
        std::fs::write(&path, "private attachment").unwrap();
        let drops = Arc::new(AtomicUsize::new(0));
        let document = imported(path.clone(), drops.clone());
        let cancelled = Arc::new(AtomicUsize::new(0));
        let cancellation = cancelled.clone();
        let guard = DocumentRequestGuard(Box::new(move || {
            cancellation.fetch_add(1, Ordering::SeqCst);
        }));
        let (ready, started) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let _document = document;
            let _guard = guard;
            ready.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        started.await.unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(!path.exists());
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert_eq!(cancelled.load(Ordering::SeqCst), 1);
    }

    struct FakeDocuments {
        directory: PathBuf,
        imports: AtomicUsize,
        cancel_after: usize,
    }

    impl DocumentProvider for FakeDocuments {
        fn import(&self) -> DocumentFuture<Option<ImportedDocument>> {
            let seen = self.imports.fetch_add(1, Ordering::SeqCst);
            let cancel = seen >= self.cancel_after;
            let path = self.directory.join(format!("import-{seen}"));
            Box::pin(async move {
                if cancel {
                    return Ok(None);
                }
                std::fs::write(&path, b"attachment").unwrap();
                Ok(Some(ImportedDocument::temporary(path, |path| {
                    let _ = std::fs::remove_file(path);
                })))
            })
        }
        fn export(&self, _path: PathBuf, _name: String) -> DocumentFuture<bool> {
            Box::pin(async { Ok(false) })
        }
    }

    #[tokio::test]
    async fn saving_several_files_replaces_nothing_in_the_folder() {
        let source = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let cached = source.path().join("cached");
        std::fs::write(&cached, b"new").unwrap();
        std::fs::write(folder.path().join("a.txt"), b"old").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("/nowhere", folder.path().join("link")).unwrap();
        let files = [
            (cached.clone(), "a.txt".to_owned()),
            (cached.clone(), "a.txt".to_owned()),
            (cached.clone(), "link".to_owned()),
        ];
        assert_eq!(save_into_folder(folder.path(), &files).await, Ok(3));
        let read = |name: &str| std::fs::read(folder.path().join(name)).unwrap();
        assert_eq!(read("a.txt"), b"old");
        assert_eq!(read("a (2).txt"), b"new");
        assert_eq!(read("a (3).txt"), b"new");
        #[cfg(unix)]
        assert_eq!(read("link (2)"), b"new");
    }

    #[tokio::test]
    async fn import_many_uses_one_picker_request() {
        let directory = tempfile::tempdir().unwrap();
        let provider = Arc::new(FakeDocuments {
            directory: directory.path().to_owned(),
            imports: AtomicUsize::new(0),
            cancel_after: usize::MAX,
        });
        let documents = provider.import_many(20, DocumentDialog::default()).await.unwrap();
        assert_eq!(documents.len(), 1);
        assert_eq!(provider.imports.load(Ordering::SeqCst), 1);
        drop(documents);
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn import_many_returns_empty_when_the_picker_is_cancelled() {
        let directory = tempfile::tempdir().unwrap();
        let provider = Arc::new(FakeDocuments {
            directory: directory.path().to_owned(),
            imports: AtomicUsize::new(0),
            cancel_after: 0,
        });
        let documents = provider.import_many(20, DocumentDialog::default()).await.unwrap();
        assert!(documents.is_empty());
        assert_eq!(provider.imports.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn desktop_source_survives_document_drop() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("user-original");
        std::fs::write(&path, "original").unwrap();
        drop(ImportedDocument::source(path.clone()));
        assert_eq!(std::fs::read_to_string(path).unwrap(), "original");
    }
}
