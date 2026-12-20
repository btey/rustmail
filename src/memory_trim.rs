//! Allocator housekeeping: give freed memory back to the system.
//!
//! A first sync allocates and frees a great deal in short-lived buffers. A
//! measured first sync of 10,000 messages from a fake ActiveSync server made
//! 12.5 GB of allocations of 32 KiB or more, all freed again; the live heap
//! afterwards was under 40 MB. The allocator keeps much of the freed memory,
//! so the process stays large long after the work is done, and on Linux
//! glibc keeps it per thread. Nothing here drops a cache the app uses; it
//! only hands back pages that are already free.

use std::time::Duration;

/// Threads changed since the last trim before an idle account trims again.
/// The routine five-minute check with a few new messages stays below it.
const TRIM_AFTER_THREADS: usize = 200;
/// How long sync must stay quiet before the trim runs.
const QUIET: Duration = Duration::from_secs(5);

/// Tune glibc's allocator before other threads start. Call first in `main`.
///
/// - At most two arenas: glibc otherwise gives busy threads arenas of their
///   own (up to 8 per CPU), and each keeps the memory freed in it.
/// - A fixed 256 KiB mmap threshold: larger blocks (response buffers, mail
///   bodies) are mapped and returned to the system when freed. glibc's
///   default threshold rises after such a block is freed, after which those
///   blocks stay in the heap.
///
/// A setting given through `MALLOC_ARENA_MAX`, `MALLOC_MMAP_THRESHOLD_` or
/// `GLIBC_TUNABLES` is left as the user chose it.
pub fn configure_allocator() {
    #[cfg(glibc)]
    {
        let tunables = std::env::var("GLIBC_TUNABLES").unwrap_or_default();
        let user_set = |variable: &str, tunable: &str| {
            std::env::var_os(variable).is_some() || tunables.contains(tunable)
        };
        if !user_set("MALLOC_ARENA_MAX", "glibc.malloc.arena_max") {
            // SAFETY: mallopt only changes allocator parameters; it runs
            // before any other thread exists.
            unsafe {
                libc::mallopt(libc::M_ARENA_MAX, 2);
            }
        }
        if !user_set("MALLOC_MMAP_THRESHOLD_", "glibc.malloc.mmap_threshold") {
            // SAFETY: as above.
            unsafe {
                libc::mallopt(libc::M_MMAP_THRESHOLD, 256 * 1024);
            }
        }
    }
}

/// Return already-free heap pages to the operating system. Safe at any time:
/// no allocation moves and nothing in use is released.
pub(crate) fn release_free_heap() {
    #[cfg(glibc)]
    // SAFETY: malloc_trim only releases free heap pages; no pointers change.
    unsafe {
        libc::malloc_trim(0);
    }
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
        }
        // SAFETY: a null zone asks every malloc zone to release free pages.
        unsafe {
            malloc_zone_pressure_relief(std::ptr::null_mut(), 0);
        }
    }
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::System::Memory::{GetProcessHeap, HeapCompact};
        // SAFETY: compacts this process's own default heap.
        unsafe {
            HeapCompact(GetProcessHeap(), 0);
        }
    }
}

/// What the core reported, as far as trimming cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SyncSignal {
    /// Mail changed in this many threads.
    MailChanged(usize),
    /// An account finished a sync cycle.
    Idle,
}

/// Decides when a sync has done enough work to be worth a trim.
#[derive(Debug, Default)]
struct SyncTrimState {
    threads: usize,
}

impl SyncTrimState {
    fn mail_changed(&mut self, threads: usize) {
        self.threads = self.threads.saturating_add(threads);
    }

    /// An account went idle: is a trim due?
    fn idle(&self) -> bool {
        self.threads >= TRIM_AFTER_THREADS
    }

    fn trimmed(&mut self) {
        self.threads = 0;
    }
}

/// Start the task that trims once a large sync has gone quiet. Signals that
/// do not fit in its small queue are dropped; a late trim is harmless.
pub(crate) fn spawn_sync_trim(
    runtime: &tokio::runtime::Runtime,
) -> tokio::sync::mpsc::Sender<SyncSignal> {
    spawn_sync_trim_with(runtime, QUIET, std::sync::Arc::new(release_free_heap))
}

fn spawn_sync_trim_with(
    runtime: &tokio::runtime::Runtime,
    quiet: Duration,
    trim: std::sync::Arc<dyn Fn() + Send + Sync>,
) -> tokio::sync::mpsc::Sender<SyncSignal> {
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    runtime.spawn(async move {
        let mut state = SyncTrimState::default();
        let mut due: Option<tokio::time::Instant> = None;
        loop {
            let signal = match due {
                Some(at) => tokio::select! {
                    signal = rx.recv() => signal,
                    () = tokio::time::sleep_until(at) => {
                        due = None;
                        state.trimmed();
                        // malloc_trim walks the whole heap: keep it off the
                        // runtime's worker threads.
                        let trim = trim.clone();
                        let _ = tokio::task::spawn_blocking(move || trim()).await;
                        continue;
                    }
                },
                None => rx.recv().await,
            };
            let Some(signal) = signal else {
                return;
            };
            match signal {
                // More work arrived: wait for the next idle report.
                SyncSignal::MailChanged(threads) => {
                    state.mail_changed(threads);
                    due = None;
                }
                SyncSignal::Idle => {
                    if state.idle() {
                        due = Some(tokio::time::Instant::now() + quiet);
                    }
                }
            }
        }
    });
    tx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_large_sync_asks_for_a_trim() {
        let mut state = SyncTrimState::default();
        state.mail_changed(3);
        assert!(!state.idle(), "a routine check with a few new messages");
        state.mail_changed(TRIM_AFTER_THREADS);
        assert!(state.idle());
        state.trimmed();
        assert!(!state.idle(), "a trim starts the count again");
        state.mail_changed(usize::MAX);
        state.mail_changed(usize::MAX);
        assert!(state.idle());
    }

    #[test]
    fn the_trim_runs_after_sync_goes_quiet_and_not_before() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let trims = Arc::new(AtomicUsize::new(0));
        let counter = trims.clone();
        let quiet = Duration::from_secs(1);
        let tx = spawn_sync_trim_with(
            &runtime,
            quiet,
            Arc::new(move || {
                counter.fetch_add(1, Ordering::SeqCst);
            }),
        );
        runtime.block_on(async {
            let send = |signal| tx.send(signal);
            // A routine check: no trim.
            send(SyncSignal::MailChanged(3)).await.unwrap();
            send(SyncSignal::Idle).await.unwrap();
            // A large sync goes idle, but more mail arrives well inside the
            // quiet time: still no trim.
            send(SyncSignal::MailChanged(TRIM_AFTER_THREADS)).await.unwrap();
            send(SyncSignal::Idle).await.unwrap();
            tokio::time::sleep(quiet / 10).await;
            send(SyncSignal::MailChanged(1)).await.unwrap();
            tokio::time::sleep(quiet * 2).await;
            assert_eq!(trims.load(Ordering::SeqCst), 0);
            // The next idle report trims once.
            send(SyncSignal::Idle).await.unwrap();
            let deadline = tokio::time::Instant::now() + quiet * 10;
            while trims.load(Ordering::SeqCst) == 0 && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(quiet / 10).await;
            }
            assert_eq!(trims.load(Ordering::SeqCst), 1);
            // The count started again: one more idle report does nothing.
            send(SyncSignal::Idle).await.unwrap();
            tokio::time::sleep(quiet * 2).await;
            assert_eq!(trims.load(Ordering::SeqCst), 1);
        });
    }
}
