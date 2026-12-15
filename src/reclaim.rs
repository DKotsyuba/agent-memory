//! Release free allocator pages at the end of large, infrequent resident jobs.

/// Call on a blocking worker once the job's temporary collections have dropped.
/// The allocator decides which unused pages it can return. Live readers keep
/// their allocations. Other platforms retain the system allocator's defaults.
pub(crate) fn after_heavy_work() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        unsafe extern "C" {
            fn malloc_trim(pad: usize) -> std::ffi::c_int;
        }

        // SAFETY: glibc's thread-safe malloc_trim(size_t) takes no pointers.
        // Zero requests the minimum trailing padding. No release is also valid.
        unsafe { malloc_trim(0) };
    }
}
