//! Process-wide allocator maintenance between pipeline phases.

/// Selects the allocator's delayed-purge policy (10 ms).
///
/// The default build's option value can differ from the vendored mimalloc
/// default, and purging later leaves large normalization buffers charged to
/// the cgroup. Option 15 is `mi_option_purge_delay` in the pinned mimalloc
/// 3.x enum; the value is the documented default.
#[cfg(not(target_os = "macos"))]
#[allow(unsafe_code)]
pub(crate) fn configure() {
    // libmimalloc-sys 0.1.49 does not bind `mi_option_purge_delay` (15) but
    // binds the two options that follow it. The assertion fails the build if
    // the enum shifts, so the number cannot silently retarget another option.
    const MI_OPTION_PURGE_DELAY: libmimalloc_sys::mi_option_t = 15;
    const _: () = assert!(
        libmimalloc_sys::mi_option_use_numa_nodes == MI_OPTION_PURGE_DELAY + 1
            && libmimalloc_sys::mi_option_limit_os_alloc == MI_OPTION_PURGE_DELAY + 2
    );
    // SAFETY: `mi_option_set` has no pointer arguments and only writes an
    // allocator option.
    unsafe {
        libmimalloc_sys::mi_option_set(MI_OPTION_PURGE_DELAY, 10);
    }
}

/// Other platforms either use the system allocator or the counting allocator.
#[cfg(target_os = "macos")]
pub(crate) fn configure() {}

/// Releases free pages retained by the bundled allocator.
///
/// Flow candidate construction allocates and frees large normalization
/// buffers; when evidence collection follows it, those free pages otherwise
/// remain charged to the process and push the whole-tree peak above the run
/// budget. The call only asks mimalloc to collect its own free lists; it does
/// not receive or dereference any pointer.
#[cfg(not(target_os = "macos"))]
#[allow(unsafe_code)]
pub(crate) fn release_free_memory() {
    // SAFETY: `mi_collect` has no pointer arguments and only acts on the
    // allocator's internal free lists.
    unsafe {
        libmimalloc_sys::mi_collect(true);
    }
}

/// Other platforms either use the system allocator or the counting allocator.
#[cfg(target_os = "macos")]
pub(crate) fn release_free_memory() {}
