//! What the process can ask of the operating system to keep keys from reaching
//! the disk. Both are best effort: a refusal is not an error.

/// Keep these bytes out of swap.
pub(crate) fn lock_memory(bytes: &[u8]) {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        // SAFETY: `mlock` only reads the mapping of a live slice; it does not
        // touch the contents.
        #[allow(unsafe_code)]
        let locked = unsafe { rustix::mm::mlock(bytes.as_ptr().cast_mut().cast(), bytes.len()) };
        if let Err(error) = locked {
            tracing::debug!(%error, "could not keep the key out of swap");
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let _ = bytes;
}

/// A crash must not write the key and decrypted mail into a core file.
pub fn disable_core_dumps() {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
        let limit = Rlimit {
            current: Some(0),
            maximum: getrlimit(Resource::Core).maximum,
        };
        if let Err(error) = setrlimit(Resource::Core, limit) {
            tracing::debug!(%error, "could not turn off core dumps");
        }
    }
}
