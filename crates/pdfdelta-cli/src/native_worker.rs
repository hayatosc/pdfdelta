//! Native acquisition runs outside the comparison process. Stored fields and
//! page metadata survive an independent glyph-extraction failure.

mod wire;

use std::{
    collections::BTreeSet,
    io::{BufRead, Read, Write},
    path::Path,
    process::Command,
    sync::Arc,
    time::Duration,
};

use pdfdelta_core::{
    document::{
        BackendIdentity, BackendKind, Channel, EvidenceFailure, EvidenceIssue, EvidenceLimits,
        EvidenceStore, PageEvidence, StructuredValue,
    },
    model::{Document, FontProgramHash, PageId},
    pdf::{ObjectRef, PageRef, ParseLimits},
    source::{
        ContentStreamGlyphExtractor, ExternalFontIdentities, ExtractionIssue, ExtractionLimits,
        ExtractionOutcome,
    },
};
use pdfdelta_diff::Error as DiffError;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    extraction_cache::{CeilingWriter, ExtractionCache},
    flow_cmd::CachedSideContext,
    fs::{lowercase_hex, parse_external_font_identities, parse_lopdf},
};

/// Bounds the serialized request header. The widest documented identity table
/// is 1,024 entries of a 127-byte `BaseFont` plus a 64-character digest; the
/// allowance also covers JSON escaping of `BaseFont` names.
const MAX_HEADER: usize = 1024 * 1024;
const MAX_RESPONSE: usize = 128 * 1024 * 1024;
/// Wall-clock safety stop for the native acquisition part.
const TIMEOUT: Duration = Duration::from_secs(35);
/// CPU seconds the native acquisition part of one worker may consume.
const NATIVE_CPU_SECONDS: u64 = 30;
/// Address space the native acquisition part may use.
const NATIVE_ADDRESS_SPACE_BYTES: u64 = crate::render::WORKER_ADDRESS_SPACE_BYTES;
/// CPU seconds a flow candidate build may add on top of the native budget.
///
/// This matches the document CPU budget channel rendering uses, so a document
/// that completes a full render also completes its reading-order hypotheses.
const FLOW_CPU_SECONDS: u64 = 120;
/// Address space a flow candidate build may add on top of the native budget.
///
/// The measured concurrent peak of both sides' candidates and hypotheses is
/// 3.1 GB for the largest benchmark input, about 1.5 GB per side; one side's
/// extraction and evidence store share those pointers instead of duplicating
/// them, so 2 GiB covers one side with headroom.
const FLOW_ADDRESS_SPACE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Wall-clock safety stop for the flow part: five times its CPU budget, so the
/// deterministic CPU budget still expires first at a low CPU quota.
const FLOW_TIMEOUT: Duration = Duration::from_secs(5 * FLOW_CPU_SECONDS);
/// Ceilings a worker that builds flow candidates raises its limits to once its
/// native acquisition is complete.
const FLOW_LIMITS: crate::render::LaterLimits = crate::render::LaterLimits {
    cpu_seconds: NATIVE_CPU_SECONDS + FLOW_CPU_SECONDS,
    address_space: NATIVE_ADDRESS_SPACE_BYTES + FLOW_ADDRESS_SPACE_BYTES,
};

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Job {
    Metadata {
        forms: bool,
    },
    Content {
        structure: bool,
        first_structure_id: u64,
    },
}

/// Where the content worker writes the flow products it builds.
///
/// Both paths live in a private directory the parent created. The worker writes
/// the candidate cache first and its extraction evidence last, so the evidence
/// file's presence certifies that the cache is complete. The parent validates
/// the cache format and checksum before using either.
#[derive(Clone, Copy)]
pub(crate) struct FlowOutput<'a> {
    pub(crate) candidates: &'a Path,
    pub(crate) evidence: &'a Path,
    pub(crate) limit_scale: f64,
}

#[derive(Clone, Serialize, Deserialize)]
struct FlowRequest {
    candidates: String,
    evidence: String,
    limit_scale: f64,
}

#[derive(Serialize, Deserialize)]
struct Request {
    job: Job,
    password: Option<String>,
    /// `(BaseFont, lowercase SHA-256 hex)` pairs. The worker never needs the
    /// original assertion bytes, and only the digest determines extraction
    /// identity and the extraction-cache key.
    font_identities: Vec<(String, String)>,
    /// A UTF-8 cache directory, or `None` to disable the cache: the transport
    /// is JSON, and a non-UTF-8 path must not fail the whole acquisition.
    cache_dir: Option<String>,
    /// Flow candidate preparation requested for the content job.
    #[serde(default)]
    flow: Option<FlowRequest>,
}

#[derive(Serialize, Deserialize)]
struct Acquisition {
    store: EvidenceStore,
    page_refs: Vec<ObjectRef>,
    /// Why a requested flow candidate cache is missing. Diagnostic only: the
    /// parent falls back to preparing the side itself and never reports this
    /// text, so a response that fails to decode loses nothing but the note.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    flow_note: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Failure {
    kind: EvidenceFailure,
    reason: String,
    fatal: bool,
}

impl Failure {
    fn backend(reason: impl Into<String>) -> Self {
        Self {
            kind: EvidenceFailure::BackendFailure,
            reason: reason.into(),
            fatal: false,
        }
    }

    fn core(error: pdfdelta_core::Error) -> Self {
        let kind = match &error {
            pdfdelta_core::Error::LimitExceeded { .. } => EvidenceFailure::ResourceLimit,
            pdfdelta_core::Error::Unsupported(_) => EvidenceFailure::Unsupported,
            pdfdelta_core::Error::Backend(_) => EvidenceFailure::BackendFailure,
            _ => EvidenceFailure::Unresolved,
        };
        Self {
            kind,
            reason: error.to_string(),
            fatal: false,
        }
    }

    /// Converts a fatal acquisition failure into the typed CLI error.
    ///
    /// The class comes from the failure's evidence kind, never from the
    /// message. A resource-limit failure whose producer did not retain the
    /// configured bound stays a limit failure; it does not become backend.
    fn into_diff_error(self) -> DiffError {
        match self.kind {
            EvidenceFailure::Unsupported => DiffError::unsupported(self.reason),
            EvidenceFailure::Unresolved => DiffError::unresolved(self.reason),
            EvidenceFailure::ResourceLimit => DiffError::limit_exceeded_without_bound(self.reason),
            EvidenceFailure::BackendFailure => DiffError::backend(self.reason),
        }
    }
}

fn backend() -> BackendIdentity {
    BackendIdentity {
        kind: BackendKind::NativeParser,
        name: "pdfdelta-native".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        profile: "content-stream-v13-type3-code-gaps-worker-v1".into(),
        model: None,
    }
}

fn revision(bytes: &[u8]) -> String {
    lowercase_hex(&Sha256::digest(bytes))
}

/// Rebuilds the asserted font identities from their transported digests.
fn decode_font_identities(entries: &[(String, String)]) -> Result<ExternalFontIdentities, String> {
    let mut fonts = ExternalFontIdentities::default();
    for (base_font, digest) in entries {
        let digest = decode_sha256_hex(digest)?;
        fonts
            .insert_hash(base_font.as_bytes(), FontProgramHash(digest))
            .map_err(|error| error.to_string())?;
    }
    Ok(fonts)
}

fn decode_sha256_hex(value: &str) -> Result<Vec<u8>, String> {
    if value.len() != 64 || !value.is_ascii() {
        return Err("font identity digest must be 64 ASCII hexadecimal characters".to_owned());
    }
    let mut digest = Vec::with_capacity(32);
    for pair in value.as_bytes().as_chunks::<2>().0 {
        let high = hex_nibble(pair[0])?;
        let low = hex_nibble(pair[1])?;
        digest.push((high << 4) | low);
    }
    Ok(digest)
}

fn hex_nibble(byte: u8) -> Result<u8, String> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err("font identity digest must be 64 ASCII hexadecimal characters".to_owned()),
    }
}

fn issue(store: &mut EvidenceStore, failure: &Failure, channels: &[Channel]) {
    store
        .issues
        .extend(channels.iter().map(|channel| EvidenceIssue {
            boundary: None,
            page: None,
            channel: *channel,
            sources: Vec::new(),
            kind: failure.kind,
            reason: format!("native acquisition: {}", failure.reason),
        }));
}

/// Acquires fields separately so a failed content worker cannot erase them.
///
/// # Errors
/// Returns invalid user configuration or fatal input failures without usable
/// metadata. Other acquisition failures remain explicit evidence obligations.
pub fn collect(
    bytes: &[u8],
    password: Option<&str>,
    font_identities: &[String],
    cache_dir: Option<&Path>,
    channels: &BTreeSet<Channel>,
) -> Result<(EvidenceStore, Vec<PageRef>), DiffError> {
    collect_with_flow(bytes, password, font_identities, cache_dir, channels, None)
}

/// Acquires one side's evidence and, when asked, its flow candidates.
///
/// One bounded child parses and extracts the input once and returns both
/// products: the native evidence store every channel reads and, when
/// [`FlowOutput`] is given, the reading-order candidates the text channel
/// needs. The candidates are not part of the response, so a response that
/// exceeds a transport limit cannot discard them; the caller loads them from
/// [`FlowOutput::candidates`] once [`FlowOutput::evidence`] exists.
///
/// A candidate build that fails or is unavailable leaves the evidence
/// acquisition unaffected; the caller then prepares that side itself.
///
/// # Errors
/// Matches [`collect`].
pub(crate) fn collect_with_flow(
    bytes: &[u8],
    password: Option<&str>,
    font_identities: &[String],
    cache_dir: Option<&Path>,
    channels: &BTreeSet<Channel>,
    flow: Option<FlowOutput<'_>>,
) -> Result<(EvidenceStore, Vec<PageRef>), DiffError> {
    // Validate user configuration before converting a child failure to evidence.
    let fonts = parse_external_font_identities(font_identities).map_err(DiffError::backend)?;
    let identities = fonts
        .iter()
        .map(|(base_font, hash)| {
            (
                String::from_utf8_lossy(base_font).into_owned(),
                lowercase_hex(&hash.0),
            )
        })
        .collect::<Vec<_>>();
    let hash = revision(bytes);
    // The worker request is JSON, so a non-UTF-8 cache or candidate path can
    // only be transported by dropping it; both are best-effort and must never
    // turn a valid comparison into missing evidence.
    let cache_dir = cache_dir.and_then(|path| path.to_str().map(str::to_owned));
    let flow_request = flow.and_then(|flow| {
        let (candidates, evidence) = (flow.candidates.to_str()?, flow.evidence.to_str()?);
        Some(FlowRequest {
            candidates: candidates.to_owned(),
            evidence: evidence.to_owned(),
            limit_scale: flow.limit_scale,
        })
    });
    let request = |job, flow: Option<&FlowRequest>| Request {
        job,
        password: password.map(str::to_owned),
        font_identities: identities.clone(),
        cache_dir: cache_dir.clone(),
        flow: flow.cloned(),
    };
    let forms = channels.contains(&Channel::Forms) || channels.contains(&Channel::Relations);
    let mut metadata = forms.then(|| {
        let _job = crate::profile::span("native_job_metadata");
        invoke(
            bytes,
            &request(Job::Metadata { forms }, None),
            &hash,
            TIMEOUT,
        )
    });
    let first_structure_id = metadata
        .as_ref()
        .and_then(|result| result.as_ref().ok())
        .map_or(0, |result| result.store.structured.len() as u64);
    let content = {
        let _job = crate::profile::span("native_job_content");
        let flow_request = flow_request.as_ref();
        invoke(
            bytes,
            &request(
                Job::Content {
                    structure: channels.contains(&Channel::Text)
                        || channels.contains(&Channel::Relations),
                    first_structure_id,
                },
                flow_request,
            ),
            &hash,
            if flow_request.is_some() {
                TIMEOUT + FLOW_TIMEOUT
            } else {
                TIMEOUT
            },
        )
    };
    if metadata.is_none() && content.is_err() {
        metadata = Some(invoke(
            bytes,
            &request(Job::Metadata { forms: false }, None),
            &hash,
            TIMEOUT,
        ));
    }
    combine(hash, metadata, content, forms)
}

fn combine(
    hash: String,
    metadata: Option<Result<Acquisition, Failure>>,
    content: Result<Acquisition, Failure>,
    forms: bool,
) -> Result<(EvidenceStore, Vec<PageRef>), DiffError> {
    let acquisition = match (metadata, content) {
        (Some(Ok(mut base)), Ok(content)) => {
            if base.store.pages != content.store.pages || base.page_refs != content.page_refs {
                issue(
                    &mut base.store,
                    &Failure::backend("workers disagree on page identity or geometry"),
                    &[Channel::Text, Channel::Relations],
                );
            } else {
                let fields = base.store.structured.len();
                let inventories = base.store.inventories.len();
                let key_inventories = base.store.key_inventories.len();
                let native_structures = base.store.native_structures.len();
                let issues = base.store.issues.len();
                base.store.native = content.store.native;
                base.store.structured.extend(content.store.structured);
                base.store
                    .native_structures
                    .extend(content.store.native_structures);
                base.store.inventories.extend(content.store.inventories);
                base.store
                    .key_inventories
                    .extend(content.store.key_inventories);
                base.store.issues.extend(content.store.issues);
                base.flow_note = content.flow_note;
                if let Err(error) = base.store.validate(EvidenceLimits::default()) {
                    base.store.native = Document::new(Vec::new());
                    base.store.structured.truncate(fields);
                    base.store.inventories.truncate(inventories);
                    base.store.key_inventories.truncate(key_inventories);
                    base.store.native_structures.truncate(native_structures);
                    base.store.issues.truncate(issues);
                    base.flow_note = None;
                    issue(
                        &mut base.store,
                        &Failure::core(error),
                        &[Channel::Text, Channel::Relations],
                    );
                }
            }
            base
        }
        (Some(Ok(mut base)), Err(failure)) => {
            issue(
                &mut base.store,
                &failure,
                &[Channel::Text, Channel::Relations],
            );
            base
        }
        (Some(Err(failure)), Ok(mut content)) => {
            if forms {
                issue(
                    &mut content.store,
                    &failure,
                    &[Channel::Forms, Channel::Relations],
                );
            }
            content
        }
        (None, Ok(content)) => content,
        (metadata, Err(failure)) => {
            if failure.fatal {
                return Err(failure.into_diff_error());
            }
            let mut store = EvidenceStore::from_native(
                hash,
                backend(),
                Vec::new(),
                ExtractionOutcome::complete(Document::new(Vec::new())),
                EvidenceLimits::default(),
            )
            .map_err(DiffError::from)?;
            issue(&mut store, &failure, &[Channel::Text, Channel::Relations]);
            if let Some(Err(metadata)) = metadata {
                issue(&mut store, &metadata, &[Channel::Forms, Channel::Visual]);
            }
            Acquisition {
                store,
                page_refs: Vec::new(),
                flow_note: None,
            }
        }
    };
    acquisition
        .store
        .validate(EvidenceLimits::default())
        .map_err(DiffError::from)?;
    if let Some(note) = &acquisition.flow_note {
        crate::profile::note("flow_candidates_unavailable", note);
    }
    Ok((
        acquisition.store,
        acquisition.page_refs.into_iter().map(PageRef).collect(),
    ))
}

fn invoke(
    bytes: &[u8],
    request: &Request,
    hash: &str,
    timeout: Duration,
) -> Result<Acquisition, Failure> {
    let mut input =
        serde_json::to_vec(request).map_err(|error| Failure::backend(error.to_string()))?;
    if input.len() >= MAX_HEADER || bytes.len() > ParseLimits::default().max_input_bytes {
        return Err(Failure {
            kind: EvidenceFailure::ResourceLimit,
            reason: "native request exceeds its byte budget".into(),
            fatal: false,
        });
    }
    input.push(b'\n');
    input.extend_from_slice(bytes);
    let mut command =
        Command::new(std::env::current_exe().map_err(|error| Failure::backend(error.to_string()))?);
    command.arg("acquire-native");
    let output = match crate::render::run_bounded(&mut command, &input, MAX_RESPONSE, timeout) {
        Ok(output) => output,
        // A worker that also builds flow candidates can die in that optional
        // phase after its native evidence was complete. The native evidence
        // must not depend on the flow build, so it is acquired again alone;
        // the flow side is then prepared by the caller. A worker that died in
        // its native phase was still under the native soft limits, so the
        // retry fails the same way within the same budget.
        Err(_) if request.flow.is_some() => {
            let native_only = Request {
                job: request.job,
                password: request.password.clone(),
                font_identities: request.font_identities.clone(),
                cache_dir: request.cache_dir.clone(),
                flow: None,
            };
            return invoke(bytes, &native_only, hash, TIMEOUT);
        }
        Err((kind, reason)) => {
            return Err(Failure {
                kind,
                reason,
                fatal: false,
            });
        }
    };
    let acquisition: Result<wire::Acquisition, Failure> = serde_json::from_slice(&output)
        .map_err(|error| Failure::backend(format!("invalid native response: {error}")))?;
    let acquisition = acquisition?.decode()?;
    validate_response(&acquisition, request.job, hash)?;
    Ok(acquisition)
}

fn validate_response(value: &Acquisition, job: Job, hash: &str) -> Result<(), Failure> {
    let store = &value.store;
    store
        .validate(EvidenceLimits::default())
        .map_err(Failure::core)?;
    if store.revision != hash
        || store.backends != [backend()]
        || !store.rendered.is_empty()
        || value.page_refs.len() != store.pages.len()
        || value
            .page_refs
            .iter()
            .any(|reference| reference.object_number == 0)
        || store
            .pages
            .iter()
            .enumerate()
            .any(|(index, page)| page.page.0 as usize != index)
    {
        return Err(Failure::backend(
            "native response has inconsistent input, backend, or page identity",
        ));
    }
    let invalid_role =
        match job {
            Job::Metadata { .. } => {
                !store.native.items().is_empty()
                    || !store.native.vector_lines().is_empty()
                    || !store.native.marked_content().is_empty()
                    || !store.native_structures.is_empty()
                    || !store.native.last_non_text_paint().is_empty()
                    || store
                        .inventories
                        .iter()
                        .any(|inventory| inventory.channel != Channel::Forms)
                    || store
                        .structured
                        .iter()
                        .any(|value| !matches!(value.value, StructuredValue::FormField { .. }))
            }
            Job::Content {
                first_structure_id, ..
            } => {
                store.inventories.iter().any(|inventory| {
                    !matches!(inventory.channel, Channel::Text | Channel::Relations)
                }) || store.structured.iter().any(|value| {
                    value.id < first_structure_id
                        || matches!(
                            value.value,
                            StructuredValue::FormField { .. }
                                | StructuredValue::RecognizedText { .. }
                        )
                })
            }
        };
    if invalid_role {
        return Err(Failure::backend(
            "native response exceeds its acquisition role",
        ));
    }
    if value.flow_note.is_some() && request_is_flowless(job) {
        return Err(Failure::backend(
            "native response carries flow status it was not asked for",
        ));
    }
    Ok(())
}

/// Whether this job never requests flow candidates.
const fn request_is_flowless(job: Job) -> bool {
    matches!(job, Job::Metadata { .. })
}

/// Reads one framed request after installing process limits and writes a bounded
/// neutral result. Passwords never appear in the response.
///
/// # Errors
/// Returns exit code 2 for invalid framing or I/O, 3 for byte limits, and 4 when
/// process restrictions cannot be installed. Acquisition errors are typed replies.
pub fn worker() -> Result<(), u8> {
    let mut input = std::io::BufReader::new(std::io::stdin().lock());
    let mut header = Vec::new();
    input
        .by_ref()
        .take(MAX_HEADER as u64 + 1)
        .read_until(b'\n', &mut header)
        .map_err(|_| 2)?;
    if header.len() > MAX_HEADER {
        return Err(3);
    }
    if header.last() != Some(&b'\n') {
        return Err(2);
    }
    let request: Request = serde_json::from_slice(&header).map_err(|_| 2)?;
    // Only the content job extracts the document a flow candidate build reads.
    if request.flow.is_some() && matches!(request.job, Job::Metadata { .. }) {
        return Err(2);
    }
    // The job is known only after the bounded header, and the limits must be
    // installed before any untrusted body byte is read.
    install_limits(request.flow.is_some(), NATIVE_CPU_SECONDS)?;
    let mut bytes = Vec::new();
    let limit = ParseLimits::default().max_input_bytes;
    input
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| 2)?;
    if bytes.len() > limit {
        return Err(3);
    }
    let bytes: Arc<[u8]> = Arc::from(bytes);
    let response = acquire(bytes.clone(), &request)
        .and_then(|(acquisition, inputs)| attach_flow(acquisition, inputs, &bytes, &request))
        .and_then(wire::Acquisition::encode);
    let mut stdout = std::io::BufWriter::new(std::io::stdout().lock());
    let mut bounded = CeilingWriter::new(&mut stdout, MAX_RESPONSE);
    if serde_json::to_writer(&mut bounded, &response).is_err() {
        return Err(if bounded.oversized() { 3 } else { 2 });
    }
    stdout.flush().map_err(|_| 2)
}

/// Installs this worker's limits for its job.
///
/// A flow candidate build is allowed the flow CPU and address-space budgets on
/// top of the native acquisition budgets. Until the native acquisition is
/// complete the native budgets are the soft limits, so a native acquisition
/// that overruns them ends exactly as in a native-only worker; [`attach_flow`]
/// raises them to [`FLOW_LIMITS`], which the hard limits bound.
fn install_limits(flow: bool, native_cpu_seconds: u64) -> Result<(), u8> {
    // Equal CPU limits on Linux deliver SIGKILL instead of SIGXCPU. Keep
    // the native-only retry's soft budget unchanged and leave one second
    // before the hard stop so the parent can identify CPU exhaustion.
    let ceiling = if flow {
        FLOW_LIMITS
    } else {
        crate::render::LaterLimits {
            cpu_seconds: native_cpu_seconds.saturating_add(1),
            address_space: NATIVE_ADDRESS_SPACE_BYTES,
        }
    };
    crate::render::restrict_process_with(
        native_cpu_seconds,
        NATIVE_ADDRESS_SPACE_BYTES,
        Some(ceiling),
    )
    .map_err(u8::from)
}

/// Builds the requested flow candidates from an acquisition that is already
/// complete.
///
/// The native acquisition keeps its own CPU budget: the soft CPU limit already
/// stopped an overrunning acquisition, and the checkpoint here repeats that
/// measurement before the limit is raised, reporting the same failure class. A candidate build that fails for any other
/// reason leaves the evidence response intact; the parent then prepares the
/// side itself, which is what it does today.
fn attach_flow(
    mut acquisition: Acquisition,
    inputs: Option<FlowInputs>,
    bytes: &[u8],
    request: &Request,
) -> Result<Acquisition, Failure> {
    let (Some(flow), Some(inputs)) = (request.flow.as_ref(), inputs) else {
        return Ok(acquisition);
    };
    if crate::render::process_cpu_micros() > NATIVE_CPU_SECONDS * 1_000_000 {
        return Err(Failure {
            kind: EvidenceFailure::ResourceLimit,
            reason: crate::render::WORKER_CPU_LIMIT_REASON.into(),
            fatal: false,
        });
    }
    let page_refs = acquisition
        .page_refs
        .iter()
        .copied()
        .map(PageRef)
        .collect::<Vec<_>>();
    // The native evidence is complete, so the flow part may use the ceilings
    // the process installed for it.
    let outcome = crate::render::raise_to_later_limits(FLOW_LIMITS)
        .map_err(|error| error.to_string())
        .and_then(|()| {
            crate::flow_cmd::cache_side_from_extraction(
                &acquisition.store.native,
                &inputs.issues,
                &inputs.glyph_name_identity_pages,
                &CachedSideContext {
                    candidates: Path::new(&flow.candidates),
                    evidence: Path::new(&flow.evidence),
                    bytes,
                    page_refs: &page_refs,
                    limit_scale: flow.limit_scale,
                },
            )
            .map_err(|error| error.to_string())
        });
    acquisition.flow_note = outcome.err();
    Ok(acquisition)
}

/// Extraction evidence the content worker needs before its store consumes the
/// extraction.
struct FlowInputs {
    issues: Vec<ExtractionIssue>,
    glyph_name_identity_pages: BTreeSet<PageId>,
}

fn acquire(
    bytes: Arc<[u8]>,
    request: &Request,
) -> Result<(Acquisition, Option<FlowInputs>), Failure> {
    let limits = EvidenceLimits::default();
    if matches!(request.job, Job::Content { first_structure_id, .. } if first_structure_id > limits.max_items as u64)
    {
        return Err(Failure::backend(
            "native structure id exceeds the evidence budget",
        ));
    }
    let fonts = decode_font_identities(&request.font_identities).map_err(Failure::backend)?;
    let parsed = parse_lopdf(
        bytes.clone(),
        ParseLimits::default(),
        request.password.as_deref(),
    )
    .map_err(|error| {
        let mut failure = Failure::core(error);
        failure.fatal = failure.kind != EvidenceFailure::ResourceLimit;
        failure
    })?;
    let extractor = ContentStreamGlyphExtractor;
    let frames = extractor
        .page_frames(
            parsed.as_ref(),
            ExtractionLimits::default(),
            limits.max_pages,
        )
        .map_err(Failure::core)?;
    let pages = frames
        .iter()
        .enumerate()
        .map(|(index, frame)| PageEvidence {
            page: PageId(index as u32),
            bounds: frame.as_ref().ok().map(|frame| frame.canonical_bounds()),
        })
        .collect();
    let page_refs = parsed
        .pages()
        .map_err(Failure::core)?
        .into_iter()
        .map(|page| page.0)
        .collect();
    let extraction = match request.job {
        Job::Metadata { .. } => ExtractionOutcome::complete(Document::new(Vec::new())),
        Job::Content { .. } => match request.cache_dir.as_deref().map(Path::new) {
            Some(cache_dir) => {
                let cache = ExtractionCache::new(cache_dir);
                cache
                    .get_or_extract(
                        &bytes,
                        &ParseLimits::default(),
                        request.password.as_deref(),
                        &fonts,
                        || {
                            extractor
                                .extract_outcome_with_external_font_identities(
                                    parsed.as_ref(),
                                    ExtractionLimits::default(),
                                    &fonts,
                                )
                                .map_err(Failure::core)
                        },
                    )
                    .map(|(outcome, _)| outcome)?
            }
            None => extractor
                .extract_outcome_for_evidence(parsed.as_ref(), ExtractionLimits::default(), &fonts)
                .map_err(Failure::core)?,
        },
    };
    // A flow candidate build shares this extraction, so retain the evidence it
    // needs before the store consumes it.
    let flow_inputs = request.flow.as_ref().map(|_| FlowInputs {
        issues: extraction.issues().to_vec(),
        glyph_name_identity_pages: extraction.glyph_name_identity_pages().clone(),
    });
    let mut store =
        EvidenceStore::from_native(revision(&bytes), backend(), pages, extraction, limits)
            .map_err(Failure::core)?;
    match request.job {
        Job::Metadata { forms } => {
            store.inventories.clear();
            if forms {
                match pdfdelta_core::document::extract_form_evidence(
                    parsed.as_ref(),
                    0,
                    0,
                    Default::default(),
                ) {
                    Ok(forms) => {
                        store.structured = forms.fields;
                        store.issues.extend(forms.issues);
                        store.inventories.push(forms.inventory);
                        store.key_inventories.push(forms.key_inventory);
                    }
                    Err(error) => issue(&mut store, &Failure::core(error), &[Channel::Forms]),
                }
            }
        }
        Job::Content {
            structure,
            first_structure_id,
        } => {
            if structure {
                match pdfdelta_core::document::extract_structure_evidence(
                    parsed.as_ref(),
                    &store.native,
                    0,
                    first_structure_id,
                    Default::default(),
                ) {
                    Ok(structure) => {
                        store.structured = structure.elements;
                        store.issues.extend(structure.issues);
                        store.inventories.push(structure.inventory);
                        store.key_inventories.push(structure.key_inventory);
                        store.native_structures.push(structure.native_inventory);
                    }
                    Err(error) => issue(&mut store, &Failure::core(error), &[Channel::Relations]),
                }
            }
        }
    }
    store.validate(limits).map_err(Failure::core)?;
    Ok((
        Acquisition {
            store,
            page_refs,
            flow_note: None,
        },
        flow_inputs,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pdfdelta_core::model::{
        DecodedText, FontId, FontProgramHash, Glyph, GlyphCropStatus, GlyphId, GlyphPathClipStatus,
        GlyphProvenance, MarkedContent, Rect, TextRenderMode, Vec2, VectorLine, VectorLineId,
    };

    #[cfg(target_os = "linux")]
    #[test]
    fn native_only_cpu_exhaustion_remains_a_resource_limit() {
        const CHILD: &str = "PDFDELTA_NATIVE_CPU_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            install_limits(false, 1).expect("install native-only limits");
            loop {
                std::hint::spin_loop();
            }
        }
        let mut command = Command::new(std::env::current_exe().expect("test executable"));
        command
            .args([
                "--exact",
                "native_worker::tests::native_only_cpu_exhaustion_remains_a_resource_limit",
            ])
            .env(CHILD, "1");
        let error = crate::render::run_bounded(&mut command, &[], 4096, Duration::from_secs(30))
            .expect_err("native-only worker should exhaust its CPU budget");
        assert_eq!(error.0, EvidenceFailure::ResourceLimit, "{}", error.1);
        assert_eq!(error.1, crate::render::WORKER_CPU_LIMIT_REASON);
    }

    fn metadata() -> Acquisition {
        let mut store = EvidenceStore::from_native(
            "fixture".into(),
            backend(),
            vec![PageEvidence {
                page: PageId(0),
                bounds: None,
            }],
            ExtractionOutcome::complete(Document::new(Vec::new())),
            EvidenceLimits::default(),
        )
        .expect("metadata fixture");
        store.inventories.clear();
        Acquisition {
            store,
            page_refs: vec![ObjectRef {
                object_number: 1,
                generation: 0,
            }],
            flow_note: None,
        }
    }

    #[test]
    fn compact_transport_preserves_raw_glyphs_and_auxiliary_evidence_within_byte_budget() {
        let mut acquisition = metadata();
        let provenance = GlyphProvenance {
            content_stream: ObjectRef {
                object_number: 93,
                generation: 7,
            },
            operator_index: 27,
        };
        let glyphs = [
            TextRenderMode::Fill,
            TextRenderMode::Stroke,
            TextRenderMode::FillAndStroke,
            TextRenderMode::Invisible,
            TextRenderMode::FillAndClip,
            TextRenderMode::StrokeAndClip,
            TextRenderMode::FillStrokeAndClip,
            TextRenderMode::Clip,
        ]
        .into_iter()
        .enumerate()
        .flat_map(|(index, render_mode)| {
            (0..32).map(move |offset| Glyph {
                id: GlyphId((index as u64 * 32 + offset) * 3),
                text: if index % 2 == 0 {
                    DecodedText::Mapped("fiλ".into())
                } else {
                    DecodedText::Unmapped {
                        font_hash: FontProgramHash(vec![4, 8, 255]),
                        glyph_id: 513,
                    }
                },
                raw_code: vec![0, 255, 3].into(),
                page: PageId(0),
                bbox: Rect {
                    min: Vec2 {
                        x: if offset == 1 { 0.0 } else { -1.25 },
                        y: 8.5,
                    },
                    max: Vec2 { x: 3.5, y: 12.75 },
                },
                baseline: Vec2 {
                    x: match offset {
                        0 => -1.25,
                        1 => -0.0,
                        _ => 4.25,
                    },
                    y: if offset < 16 { 0.0 } else { -0.0 },
                },
                direction: Vec2 { x: 0.0, y: -1.0 },
                font_id: FontId(7),
                font_size: 8.25,
                render_order: 31 - index as u32,
                render_mode,
                crop_status: GlyphCropStatus::PartiallyOutside,
                path_clip_status: GlyphPathClipStatus::Outside,
                provenance,
            })
        })
        .collect();
        acquisition.store.native = Document::with_vector_lines(
            glyphs,
            vec![VectorLine {
                id: VectorLineId(8),
                page: PageId(0),
                from: Vec2 { x: 2.0, y: 3.0 },
                to: Vec2 { x: 4.0, y: 5.0 },
                width: 0.25,
                render_order: 10,
                provenance,
            }],
        )
        .with_marked_content(vec![MarkedContent {
            page: PageId(0),
            form: Some(provenance.content_stream),
            mcid: 4,
            glyph_range: 1..7,
            complete: false,
        }])
        .with_last_non_text_paint([(PageId(0), 41)].into());
        issue(
            &mut acquisition.store,
            &Failure::backend("retained source uncertainty"),
            &[Channel::Text],
        );
        let expected = serde_json::to_value(&acquisition).expect("named acquisition");
        let expected_baselines = acquisition
            .store
            .native
            .items()
            .iter()
            .map(|glyph| [glyph.baseline.x.to_bits(), glyph.baseline.y.to_bits()])
            .collect::<Vec<_>>();
        let named_size = serde_json::to_vec(&acquisition).expect("named bytes").len();
        let wire = wire::Acquisition::encode(acquisition).expect("bounded wire acquisition");
        let encoded = serde_json::to_vec(&wire).expect("compact bytes");
        assert!(
            encoded.len() < named_size / 3,
            "repeated source context must fit the existing byte ceiling more efficiently"
        );
        let mut retained = Vec::new();
        let mut bounded = CeilingWriter::new(&mut retained, encoded.len());
        serde_json::to_writer(&mut bounded, &wire).expect("compact response fits");
        let restored: wire::Acquisition = serde_json::from_slice(&retained).expect("wire response");
        let restored = restored.decode().expect("supported version");
        assert_eq!(
            restored
                .store
                .native
                .items()
                .iter()
                .map(|glyph| [glyph.baseline.x.to_bits(), glyph.baseline.y.to_bits()])
                .collect::<Vec<_>>(),
            expected_baselines
        );
        assert_eq!(
            serde_json::to_value(&restored).expect("restored evidence"),
            expected
        );
        assert!(
            serde_json::to_writer(
                &mut CeilingWriter::new(Vec::new(), encoded.len()),
                &restored
            )
            .is_err()
        );

        let mut unsupported = serde_json::to_value(wire).expect("wire fields");
        unsupported["version"] = serde_json::json!(255);
        assert!(
            serde_json::from_value::<wire::Acquisition>(unsupported)
                .expect("version field")
                .decode()
                .is_err()
        );
        assert!(
            serde_json::from_slice::<wire::Acquisition>(&encoded[..encoded.len() - 1]).is_err()
        );
    }

    #[test]
    fn responses_cannot_forge_input_page_or_acquisition_scope() {
        let job = Job::Metadata { forms: false };
        assert!(validate_response(&metadata(), job, "fixture").is_ok());
        for mutation in 0..4 {
            let mut response = metadata();
            match mutation {
                0 => response.store.revision = "other input".into(),
                1 => response.page_refs.clear(),
                2 => response.store.pages[0].page = PageId(1),
                3 => response
                    .store
                    .inventories
                    .push(pdfdelta_core::document::ChannelInventory {
                        page: None,
                        channel: Channel::Text,
                        backend: 0,
                        sources: Vec::new(),
                        complete: true,
                    }),
                _ => unreachable!(),
            }
            assert!(validate_response(&response, job, "fixture").is_err());
        }
    }

    #[test]
    fn inconsistent_workers_do_not_attach_content_to_different_pages() {
        let mut content = metadata();
        content.page_refs[0].object_number = 2;
        let (store, pages) = combine("fixture".into(), Some(Ok(metadata())), Ok(content), false)
            .expect("independent metadata remains available");
        assert_eq!(pages[0].0.object_number, 1);
        assert!(!store.inventory_complete(Some(PageId(0)), Channel::Text));
        assert!(
            store
                .issues
                .iter()
                .any(|issue| issue.reason.contains("disagree on page identity"))
        );
    }
}
