//! Process-wide allocator maintenance between pipeline phases.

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
