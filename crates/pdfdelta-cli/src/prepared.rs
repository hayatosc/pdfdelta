//! One extraction per side for the default comparison command.
//!
//! The default command needs both the text channel's reading-order candidates
//! and the native evidence every other channel reads. Preparing them in two
//! separate processes extracts the same PDF twice. Here one bounded child per
//! side parses and extracts the input once and returns both products, so the
//! parent holds no raw extraction and the duplicate parse disappears.
//!
//! The parent still owns order selection, the diff, graph construction, and the
//! comparison: only preparation moves into the child, which keeps the same
//! resource limits as an exclusive native worker plus the flow budgets on top.

use std::{collections::BTreeSet, path::Path, sync::Arc};

use pdfdelta_core::{
    document::{Channel, EvidenceStore},
    pdf::{PageRef, ParseLimits},
};
use pdfdelta_diff::{Error as DiffError, OrderCandidates};

use crate::{
    args::CompareCommand,
    evidence_compare::{self, CollectedEvidence},
    flow_cmd::{self, SideMeta},
    fs::{input_read_diff_error, read_limited_typed},
    native_worker::{self, FlowOutput},
};

/// One side prepared by a bounded child.
pub(crate) struct PreparedSide {
    pub(crate) bytes: Arc<[u8]>,
    pub(crate) store: EvidenceStore,
    pub(crate) page_refs: Vec<PageRef>,
    /// Reading-order candidates and the flow metadata that describes their
    /// extraction, when the child produced them.
    pub(crate) flow: Option<(OrderCandidates, SideMeta)>,
}

/// Whether this comparison can prepare each side with one child.
///
/// Preparation inside a child reproduces exactly the in-process path's
/// extraction, limits, and evidence, so the gates only exclude options whose
/// *reported* behavior differs: a trace records in-process stage durations, a
/// review bundle retains the parent's extraction inputs, an extraction cache
/// and a raised limit scale change the limits the child would extract under,
/// passwords change the parse error text a caller sees, and external font
/// identity files are only read by the parent.
pub(crate) fn eligible(
    command: &CompareCommand<'_>,
    channels: &BTreeSet<Channel>,
    trace: bool,
) -> bool {
    // Tests compare both preparation paths on one fixture pair.
    #[cfg(debug_assertions)]
    if std::env::var_os("PDFDELTA_PREPARED_SIDES").is_some_and(|value| value == "0") {
        return false;
    }
    let (Some(old), Some(new)) = (command.old_path, command.new_path) else {
        return false;
    };
    if old == Path::new("-") || new == Path::new("-") {
        return false;
    }
    channels.contains(&Channel::Text)
        && !trace
        && command.trace_path.is_none()
        && command.old_password_file.is_none()
        && command.new_password_file.is_none()
        && command.old_font_identities.is_empty()
        && command.new_font_identities.is_empty()
        && command.extraction_cache_dir.is_none()
        && command.options.review_dir.is_none()
        && command.options.agent_review_dir.is_none()
        && command.limit_scale == 1.0
}

/// Prepares both sides with one bounded child each.
///
/// `serial_sides` runs one child at a time for inputs whose concurrent
/// extraction peak exceeds the preparation budget, exactly as the in-process
/// path prepares one side at a time for the same inputs.
///
/// # Errors
///
/// Returns `Ok(None)` when the private scratch directory is unavailable, so the
/// caller prepares both sides in process. The input read or a child failure is
/// returned as an error. A side whose flow candidates were unavailable, or whose
/// flow cache cannot be loaded, keeps its evidence and reports `flow: None`, so
/// the caller can fall back to preparing the flow side itself.
pub(crate) fn prepare_pair(
    old_path: &Path,
    new_path: &Path,
    command: &CompareCommand<'_>,
    channels: &BTreeSet<Channel>,
    serial_sides: bool,
) -> Result<Option<(PreparedSide, PreparedSide)>, DiffError> {
    let directory = match flow_cmd::CacheDirectory::create() {
        Ok(directory) => Arc::new(directory),
        Err(error) => {
            // The private scratch directory carries the flow products between
            // the children and this process. Without it the sides are prepared
            // in process, exactly as before this path existed.
            crate::profile::note("prepared_sides_unavailable", &error.to_string());
            return Ok(None);
        }
    };
    let prepare =
        |bytes: Arc<[u8]>, name: &str| prepare_side(bytes, command, channels, &directory, name);
    if serial_sides {
        let old_bytes = read_side_input(old_path)?;
        let old = prepare(old_bytes, "old")?;
        let new_bytes = read_side_input(new_path)?;
        return Ok(Some((old, prepare(new_bytes, "new")?)));
    }
    // Read both inputs before starting either side so a missing old input is
    // reported before the new input is read. Reads are I/O only; the CPU-bound
    // preparation of both sides still runs in parallel from these bytes.
    let old_bytes = read_side_input(old_path)?;
    let new_bytes = read_side_input(new_path)?;
    let directory_ref = &directory;
    std::thread::scope(|scope| {
        let old =
            scope.spawn(move || prepare_side(old_bytes, command, channels, directory_ref, "old"));
        let new = prepare_side(new_bytes, command, channels, directory_ref, "new");
        let old = old
            .join()
            .unwrap_or_else(|payload| std::panic::resume_unwind(payload));
        Ok(Some((old?, new?)))
    })
}

/// Reads one input's bytes on the calling thread.
fn read_side_input(path: &Path) -> Result<Arc<[u8]>, DiffError> {
    let parse_limits = ParseLimits::default();
    read_limited_typed(path, parse_limits.max_input_bytes).map_err(|error| {
        input_read_diff_error(error, "PDF input bytes", parse_limits.max_input_bytes)
    })
}

/// Has a bounded child extract bytes the caller already read once for both
/// products.
fn prepare_side(
    bytes: Arc<[u8]>,
    command: &CompareCommand<'_>,
    channels: &BTreeSet<Channel>,
    directory: &flow_cmd::CacheDirectory,
    name: &str,
) -> Result<PreparedSide, DiffError> {
    let candidates_path = directory.file(&format!("{name}.candidates"));
    let evidence_path = directory.file(&format!("{name}.evidence"));
    let (store, page_refs) = native_worker::collect_with_flow(
        &bytes,
        None,
        &[],
        None,
        channels,
        Some(FlowOutput {
            candidates: &candidates_path,
            evidence: &evidence_path,
            limit_scale: command.limit_scale,
        }),
    )?;
    let flow = load_flow(&evidence_path, &candidates_path, &bytes, &page_refs);
    Ok(PreparedSide {
        bytes,
        store,
        page_refs,
        flow,
    })
}

/// Loads the flow products a child wrote for one side.
///
/// Returns `None` when the child wrote none, or when they cannot be read or
/// decoded: the native store is complete either way, and an unusable flow cache
/// only costs the caller its in-process flow preparation for this side.
fn load_flow(
    evidence_path: &Path,
    candidates_path: &Path,
    bytes: &Arc<[u8]>,
    page_refs: &[PageRef],
) -> Option<(OrderCandidates, SideMeta)> {
    flow_cmd::load_cached_side_evidence(evidence_path)
        .and_then(|evidence| {
            evidence
                .map(|evidence| {
                    let candidates = flow_cmd::load_cached_side(candidates_path)?;
                    let meta = SideMeta::from_cached_side(evidence, Arc::clone(bytes), page_refs);
                    Ok((candidates, meta))
                })
                .transpose()
        })
        .unwrap_or_else(|error| {
            crate::profile::note("prepared_flow_unavailable", &error.to_string());
            None
        })
}

/// Finishes both sides' remaining channels from their prepared stores.
///
/// Preparation already acquired the native evidence, so only the channels that
/// need the input bytes and page references remain: image identities, page
/// rasters, and widget crops. The prepared path never retains inputs or passes
/// passwords, and only runs at the default limit scale.
///
/// # Errors
///
/// Returns a failure of image hashing or page rendering.
pub(crate) fn finish_evidence(
    old: PreparedSide,
    new: PreparedSide,
    channels: &BTreeSet<Channel>,
) -> Result<(CollectedEvidence, CollectedEvidence), DiffError> {
    let finish = |side: PreparedSide| {
        evidence_compare::finish_collected(
            side.bytes,
            side.store,
            &side.page_refs,
            false,
            channels,
            false,
            1.0,
        )
    };
    Ok((finish(old)?, finish(new)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unusable_flow_cache_leaves_the_side_without_flow() {
        let directory = flow_cmd::CacheDirectory::create().expect("scratch directory");
        let evidence = directory.file("old.evidence");
        let candidates = directory.file("old.candidates");
        let bytes: Arc<[u8]> = Arc::from(&b"%PDF-1.7"[..]);

        // No flow products: the child built none.
        assert!(load_flow(&evidence, &candidates, &bytes, &[]).is_none());

        // Readable evidence but a missing candidate stream.
        std::fs::write(
            &evidence,
            r#"{"issues":[],"image_issue_pages":[],"encoded_image_pages":[],"glyph_name_identity_pages":[],"clip_uncertain_pages":[]}"#,
        )
        .expect("evidence file");
        assert!(load_flow(&evidence, &candidates, &bytes, &[]).is_none());

        // A corrupt candidate stream.
        std::fs::write(&candidates, b"not a candidate cache").expect("candidate file");
        assert!(load_flow(&evidence, &candidates, &bytes, &[]).is_none());

        // Undecodable evidence.
        std::fs::write(&evidence, b"{").expect("evidence file");
        assert!(load_flow(&evidence, &candidates, &bytes, &[]).is_none());
    }
}
