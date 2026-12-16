//! Bounded local rendering in a child of this executable. PDF bytes stay local;
//! the core receives only neutral raster evidence, never renderer-library types.

use std::{
    io::{Read, Write},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use hayro::hayro_syntax::{
    object::{Dict, Name, Stream},
    page::Resources,
};
use pdfdelta_core::{
    document::{
        BackendIdentity, BackendKind, Channel, ChannelInventory, EvidenceFailure, EvidenceIssue,
        EvidenceLimits, EvidenceStore, PageEvidence, Raster, RenderedEvidence, SourceRef,
    },
    model::{Rect, Vec2},
    pdf::{ObjectRef, PageRef, ParseLimits},
};

const MAX_PIXELS: usize = 8_000_000;

/// Upper bound on one image `XObject`'s declared pixel count before rendering.
///
/// Hayro 0.7.1 expands an image to an RGBA buffer before downscaling it to the
/// page. One 1-bit mask in the real-world corpus is 19,848 x 28,063 pixels
/// (556,994,424 pixels); the renderer requested a 2 GiB allocation and aborted
/// under the render child's 2 GiB address-space limit. The 64M-pixel bound
/// stays above the panel's ordinary images while keeping the worst-case RGBA
/// conversion (256 MiB) well inside the child's resource limits.
const MAX_RENDER_IMAGE_PIXELS: u64 = 64_000_000;

/// Bounds `XObject` scanning in the render preflight.
const MAX_PREFLIGHT_XOBJECTS: usize = 4_096;
const MAX_PREFLIGHT_DEPTH: usize = 8;

/// CPU seconds allowed to one page's render child.
///
/// Measured over 4,654 rendered pages of the 36-pair channel panel: median
/// about 0.032 s, p99 about 0.27 s, p99.9 about 1.35 s, and max about 2.9 s.
/// The maximum is two reproducible `ipcc-synthesis-ar5-to-ar6` pages at
/// 2.86-2.90 s. Ten seconds is about a 3.5x margin over the maximum and 37x
/// over p99.
pub(crate) const PAGE_CPU_BUDGET_SECONDS: u64 = 10;

/// Wall-clock safety stop for one page.
///
/// The deterministic budget is [`PAGE_CPU_BUDGET_SECONDS`]. This cap is 12
/// times that budget and only stops a page that is blocked or descheduled far
/// beyond the measured distribution. At a 25% CPU quota ten CPU seconds take
/// about 40 wall seconds, so the CPU budget still expires first. Its expiry is
/// reported as a distinct resource-limit reason because the outcome depends on
/// machine load.
const PAGE_WALL_SAFETY_SECONDS: u64 = 120;

/// Cumulative child CPU allowed to all rendered pages of one input document.
///
/// Measured per input over the 36-pair channel panel: max and p99 about 26.7 s
/// (with 72 documents the nearest-rank p99 is the maximum), and median about
/// 1.35 s. One hundred twenty seconds is about a 4.5x margin over the slowest
/// observed document and still bounds a hostile input that yields many cheap
/// pages. The page that pushes the cumulative total over the budget is
/// retained; the total is therefore at most this budget plus one page budget.
/// A parallel batch reserves one full page budget per launch from the child CPU
/// already spent, including CPU spent by children whose page evidence the
/// sequential replay discards, so the same bound applies to the CPU actually
/// spent.
pub(crate) const DOCUMENT_CPU_BUDGET_SECONDS: u64 = 120;
const DOCUMENT_CPU_BUDGET_REASON: &str =
    "document CPU budget exhausted; this outcome is deterministic for this input";

/// Wall-clock safety stop for one document's rendering loop.
///
/// Five times the document CPU budget. At a 25% CPU quota the full CPU budget
/// takes about 480 wall seconds, so the deterministic CPU budget still expires
/// before this cap. The CPU budget is the deterministic limit; this cap only
/// stops a page stream that is blocked or descheduled far beyond the measured
/// distribution. Its expiry is reported as a distinct resource-limit reason
/// that depends on machine load.
const DOCUMENT_WALL_SAFETY_SECONDS: u64 = 600;

/// Upper bound on page render children that run at once.
///
/// Each child is an independent process with its own address-space ceiling and
/// page CPU budget, so concurrency changes only how long a document takes, not
/// what any page reports: document-level accounting is replayed in page order
/// after a chunk finishes. The bound keeps concurrent child responses small
/// (one maximum-size raster is 24 MiB) and leaves the machine usable.
const MAX_PARALLEL_PAGE_RENDERS: usize = 8;

/// Child CPU and wall-clock budgets for channel rendering.
///
/// [`Self::for_limit_scale`] multiplies every value by the command's
/// `--limit-scale`, so a slower machine can raise the deterministic CPU budgets
/// and their load-dependent wall backstops together. Integer conversion
/// saturates instead of wrapping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RenderBudgets {
    pub(crate) page_cpu_seconds: u64,
    pub(crate) document_cpu_micros: u64,
    pub(crate) page_wall: Duration,
    pub(crate) document_wall: Duration,
}

impl RenderBudgets {
    /// Scales the measured defaults by a validated `--limit-scale` factor.
    ///
    /// The CLI rejects non-finite factors below one before this runs. Casting
    /// an out-of-range product through `f64` saturates at `u64::MAX`.
    pub(crate) fn for_limit_scale(limit_scale: f64) -> Self {
        let page_cpu_seconds = scale_seconds(PAGE_CPU_BUDGET_SECONDS, limit_scale);
        let document_cpu_seconds = scale_seconds(DOCUMENT_CPU_BUDGET_SECONDS, limit_scale);
        Self {
            page_cpu_seconds,
            document_cpu_micros: document_cpu_seconds.saturating_mul(1_000_000),
            page_wall: Duration::from_secs(scale_seconds(PAGE_WALL_SAFETY_SECONDS, limit_scale)),
            document_wall: Duration::from_secs(scale_seconds(
                DOCUMENT_WALL_SAFETY_SECONDS,
                limit_scale,
            )),
        }
    }
}

/// Multiplies a whole-second limit by `scale` without wrapping.
///
/// The caller validates that `scale` is finite and at least one. The cast
/// saturates at `u64::MAX` for products outside the representable range.
pub(crate) fn scale_seconds(seconds: u64, scale: f64) -> u64 {
    let scaled = seconds as f64 * scale;
    if scaled >= u64::MAX as f64 {
        u64::MAX
    } else if scaled <= 0.0 {
        0
    } else {
        scaled as u64
    }
}

/// Length of the complete render response: warning flag plus CPU micros.
const RESPONSE_HEADER: usize = 1 + 8;

/// Cumulative child CPU used by one input document's render pages.
///
/// `walk_micros` repeats the sequential walk and is charged only for pages that
/// walk keeps, so [`Self::exhausted`] reports exactly the retained-evidence
/// decisions of that walk. `spent_micros` is charged for every launched child,
/// including a child whose result the walk discards, and sizes later batches.
/// Successful pages report their own process CPU. A failed page still consumed
/// up to [`RenderBudgets::page_cpu_seconds`], so it is charged that full
/// budget; this keeps a stream of failed pages from bypassing the document
/// budget.
#[derive(Clone, Copy, Debug)]
struct DocumentCpu {
    walk_micros: u64,
    spent_micros: u64,
    budget_micros: u64,
    page_budget_micros: u64,
}

impl DocumentCpu {
    const fn new(budget_micros: u64, page_budget_micros: u64) -> Self {
        Self {
            walk_micros: 0,
            spent_micros: 0,
            budget_micros,
            page_budget_micros,
        }
    }

    const fn exhausted(&self) -> bool {
        self.walk_micros >= self.budget_micros
    }

    /// Charges a page the sequential walk keeps.
    fn charge_kept(&mut self, micros: u64) {
        self.walk_micros = self.walk_micros.saturating_add(micros);
    }

    fn charge_failed_page(&mut self) {
        self.charge_kept(self.page_budget_micros);
    }

    /// Charges CPU spent by any launched child, kept or discarded.
    fn charge_spent(&mut self, micros: u64) {
        self.spent_micros = self.spent_micros.saturating_add(micros);
    }

    fn charge_outcome(&mut self, outcome: &PageRenderOutcome) {
        self.charge_spent(outcome.consumed_micros(self.page_budget_micros));
    }

    /// Number of pages that may launch together, at most `concurrency`.
    ///
    /// The batch is sized from the child CPU already spent, including children
    /// whose page evidence was discarded, so a batch never runs more child CPU
    /// than the remaining document budget covers. When the remainder cannot
    /// cover even one page, a single page still launches: that is the final
    /// page the document budget allows to cross it.
    fn launch_batch(&self, concurrency: usize) -> usize {
        let remaining = self.budget_micros.saturating_sub(self.spent_micros);
        let covered = remaining
            .checked_div(self.page_budget_micros)
            .map_or(concurrency, |pages| {
                usize::try_from(pages).unwrap_or(usize::MAX)
            });
        covered.clamp(1, concurrency.max(1))
    }
}

/// Child CPU consumed while rendering one input document.
///
/// `used_micros` is the child CPU actually spent, including a launched child
/// whose page evidence a document budget discarded. `page_micros` retains one
/// measurement per retained page. A failed render attempt is charged the full
/// page budget in `used_micros` and counted in `failed_pages`, but is not added
/// to `page_micros`: the parent deliberately charges a budget rather than
/// measuring a missing response.
#[derive(Clone, Debug, Default)]
pub(crate) struct RenderCpuSummary {
    pub(crate) pages: usize,
    pub(crate) rendered_pages: usize,
    pub(crate) failed_pages: usize,
    pub(crate) used_micros: u64,
    pub(crate) page_micros: Vec<u64>,
}

impl RenderCpuSummary {
    pub(crate) fn max_page_micros(&self) -> u64 {
        self.page_micros.iter().copied().max().unwrap_or(0)
    }
}

/// Render-CPU evidence for both sides of one comparison.
#[derive(Clone, Debug, Default)]
pub(crate) struct RenderCpuReport {
    pub(crate) old: RenderCpuSummary,
    pub(crate) new: RenderCpuSummary,
}

/// Whether any requested output consumes page pixel content.
///
/// Page rasters are review context: nothing compares their pixels. The only
/// consumers are the review bundles that publish them and the form-widget crop
/// analysis, which samples them for field appearance evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PixelConsumers {
    /// At least one requested output publishes or samples pixel content.
    Present,
    /// No requested output reads page pixels, so no raster is produced.
    Absent,
}

/// Reason recorded for every page when page pixels were not produced.
pub(crate) const PAGE_PIXELS_NOT_REQUESTED_REASON: &str = "page pixels were not rendered because no requested output compares page rasters; page content is unexamined";

/// Retains partial page evidence without claiming renderer or annotation coverage.
///
/// `limit_scale` is the validated `--limit-scale` factor; it scales both the
/// deterministic CPU budgets and their wall-clock backstops.
pub fn collect(
    store: &mut EvidenceStore,
    bytes: &[u8],
    page_refs: &[PageRef],
    password_supplied: bool,
    limit_scale: f64,
    pixels: PixelConsumers,
) -> RenderCpuSummary {
    collect_with_budgets(
        store,
        bytes,
        page_refs,
        password_supplied,
        RenderBudgets::for_limit_scale(limit_scale),
        pixels,
    )
}

/// Collects rendered page evidence with explicit budgets.
fn collect_with_budgets(
    store: &mut EvidenceStore,
    bytes: &[u8],
    page_refs: &[PageRef],
    password_supplied: bool,
    budgets: RenderBudgets,
    pixels: PixelConsumers,
) -> RenderCpuSummary {
    let backend = store.backends.len();
    store.backends.push(BackendIdentity {
        kind: BackendKind::Renderer,
        name: "hayro".into(),
        version: "0.7.1".into(),
        profile: "page-rgb-white-72dpi-annotations-v1".into(),
        model: None,
    });
    let started = Instant::now();
    let mut retained_bytes = 0usize;
    let mut document_cpu = DocumentCpu::new(
        budgets.document_cpu_micros,
        budgets.page_cpu_seconds.saturating_mul(1_000_000),
    );
    let mut summary = RenderCpuSummary::default();
    // Page rendering dominates a multi-page comparison, and every page is an
    // independent child process. Pages are launched a chunk at a time and the
    // deterministic budgets are charged in page order afterwards, as in a
    // sequential walk. The wall-clock safety stop is sampled once per chunk.
    // Every launched child also charges the CPU it spent, which sizes later
    // batches even when the walk discards its result.
    let pages = store.pages.clone();
    if pixels == PixelConsumers::Absent {
        for page in &pages {
            record_unrendered_page(store, page, backend, password_supplied);
        }
        summary.pages = store.pages.len();
        return summary;
    }
    let concurrency = page_render_concurrency();
    let mut next = 0;
    while next < pages.len() {
        let end = raster_batch_end(
            &pages,
            next,
            (next + document_cpu.launch_batch(concurrency)).min(pages.len()),
            retained_bytes,
        );
        let elapsed = started.elapsed();
        // Once the deterministic budgets are spent the remaining pages are
        // evidence-only rejections; do not start children for them.
        let launchable =
            !password_supplied && !document_cpu.exhausted() && elapsed < budgets.document_wall;
        // Page attempts block on child processes, so they run on dedicated OS
        // threads rather than rayon workers: a rayon worker parked on a pipe
        // would hold stolen jobs and stall the pool.
        let attempts: Vec<PageAttempt> = std::thread::scope(|scope| {
            let handles = pages[next..end]
                .iter()
                .map(|page| {
                    let launch = PageLaunch {
                        total_pages: pages.len(),
                        page_refs,
                        bytes,
                        password_supplied,
                        budgets,
                        elapsed,
                        launchable,
                        retained_bytes,
                    };
                    scope.spawn(move || prepare_page(page, &launch))
                })
                .collect::<Vec<_>>();
            handles
                .into_iter()
                .map(|handle| {
                    handle
                        .join()
                        .unwrap_or_else(|payload| std::panic::resume_unwind(payload))
                })
                .collect()
        });
        for (index, attempt) in (next..end).zip(attempts) {
            let page = pages[index].page;
            let mut sources = Vec::new();
            let (kind, reason) = match attempt {
                PageAttempt::Unrenderable(error) => error,
                PageAttempt::Launched {
                    bounds,
                    pixels,
                    elapsed,
                    outcome,
                } => {
                    // A launched child spent its CPU whether or not the walk
                    // keeps the result. Charge it before the retention checks
                    // so the next batch is sized from what was actually spent.
                    if let Some(outcome) = &outcome {
                        document_cpu.charge_outcome(outcome);
                    }
                    // Replay the raster and CPU checks in page order, but use
                    // the same wall-clock sample as the launch decision.
                    let retained = retained_bytes.saturating_add(pixels * 3)
                        <= EvidenceLimits::default().max_raster_bytes;
                    if !retained {
                        (
                            EvidenceFailure::ResourceLimit,
                            "retained raster budget exhausted".into(),
                        )
                    } else if document_cpu.exhausted() {
                        (
                            EvidenceFailure::ResourceLimit,
                            DOCUMENT_CPU_BUDGET_REASON.into(),
                        )
                    } else if budgets.document_wall <= elapsed {
                        (
                            EvidenceFailure::ResourceLimit,
                            "document wall-clock safety stop expired; this outcome depends on machine load".into(),
                        )
                    } else {
                        match outcome.expect("a page the walk keeps was launched") {
                            PageRenderOutcome::Rendered(raster, warned, page_cpu_micros) => {
                                summary.rendered_pages += 1;
                                summary.page_micros.push(page_cpu_micros);
                                document_cpu.charge_kept(page_cpu_micros);
                                let id = store.rendered.len() as u64;
                                retained_bytes += raster.rgb.len();
                                store.rendered.push(RenderedEvidence {
                                    id,
                                    page,
                                    backend,
                                    raster,
                                    composited_page: true,
                                    polygon: vec![
                                        Vec2 {
                                            x: bounds.min.x,
                                            y: bounds.max.y,
                                        },
                                        bounds.max,
                                        Vec2 {
                                            x: bounds.max.x,
                                            y: bounds.min.y,
                                        },
                                        bounds.min,
                                    ],
                                });
                                sources.push(SourceRef::Rendered { region: id });
                                (EvidenceFailure::Unresolved, if warned {
                                    "renderer reported interpretation warnings; retained pixels do not establish complete visible content"
                                } else {
                                    "page pixels retained; renderer feature coverage, annotation completeness, and content-region interpretation remain unverified"
                                }.into())
                            }
                            PageRenderOutcome::ChildFailed(error) => {
                                // A failed render attempt can consume up to the
                                // per-page CPU budget without returning a
                                // complete response, so charge the full page
                                // budget.
                                summary.failed_pages += 1;
                                document_cpu.charge_failed_page();
                                error
                            }
                            PageRenderOutcome::Unstarted(error) => {
                                // The attempt stopped before a child existed, so
                                // no child CPU is charged, but the page still
                                // counts as an attempted render.
                                summary.failed_pages += 1;
                                error
                            }
                        }
                    }
                }
            };
            store.inventories.push(ChannelInventory {
                page: Some(page),
                channel: Channel::Visual,
                backend,
                sources: sources.clone(),
                complete: false,
            });
            store.issues.push(EvidenceIssue {
                boundary: None,
                page: Some(page),
                channel: Channel::Visual,
                sources,
                kind,
                reason,
            });
        }
        next = end;
    }
    summary.pages = store.pages.len();
    summary.used_micros = document_cpu.spent_micros;
    summary
}

/// End of a launch batch whose retained rasters all fit the raster budget.
///
/// The replay discards a launched page whose raster no longer fits after the
/// earlier pages of its batch were retained, yet that child still spent CPU the
/// sequential walk never charges; the document CPU budget would then no longer
/// bound actual child CPU. The batch therefore ends before the first page that
/// would not fit if every earlier page of the batch were retained, so the
/// replay never discards a child on the raster budget. The first page always
/// stays in the batch: its own fit is decided against the exact retained bytes.
fn raster_batch_end(
    pages: &[PageEvidence],
    next: usize,
    end: usize,
    retained_bytes: usize,
) -> usize {
    let budget = EvidenceLimits::default().max_raster_bytes;
    let mut reserved = retained_bytes;
    for (index, page) in pages.iter().enumerate().take(end).skip(next) {
        let Ok(size) = raster_size(page) else {
            continue;
        };
        reserved = reserved.saturating_add(size.pixels * 3);
        if index > next && reserved > budget {
            return index;
        }
    }
    end
}

/// Records that one page's pixels were not produced.
///
/// The stateless pre-launch checks still run so a page that could never be
/// rendered keeps its exact rejection; every other page states that its content
/// was not examined because nothing compares page rasters.
fn record_unrendered_page(
    store: &mut EvidenceStore,
    page: &PageEvidence,
    backend: usize,
    password_supplied: bool,
) {
    let kind_reason = if password_supplied {
        (
            EvidenceFailure::Unsupported,
            "password-assisted rendering is not implemented".to_string(),
        )
    } else {
        raster_size(page).map_or_else(
            |error| error,
            |_| {
                (
                    EvidenceFailure::Unresolved,
                    PAGE_PIXELS_NOT_REQUESTED_REASON.to_string(),
                )
            },
        )
    };
    store.inventories.push(ChannelInventory {
        page: Some(page.page),
        channel: Channel::Visual,
        backend,
        sources: Vec::new(),
        complete: false,
    });
    store.issues.push(EvidenceIssue {
        boundary: None,
        page: Some(page.page),
        channel: Channel::Visual,
        sources: Vec::new(),
        kind: kind_reason.0,
        reason: kind_reason.1,
    });
}

/// Number of page render children allowed to run at once.
fn page_render_concurrency() -> usize {
    std::thread::available_parallelism()
        .map_or(1, std::num::NonZero::get)
        .clamp(1, MAX_PARALLEL_PAGE_RENDERS)
}

/// One page's render attempt, before document-level budgets are charged.
enum PageAttempt {
    /// The page cannot be rendered for a reason document state cannot change.
    Unrenderable((EvidenceFailure, String)),
    /// The page passed the stateless checks. `outcome` is `None` when the
    /// document budgets were already spent at chunk start, so no child ran; the
    /// replay then rejects the page with the budget reason it would have used.
    Launched {
        bounds: Rect,
        pixels: usize,
        elapsed: Duration,
        outcome: Option<PageRenderOutcome>,
    },
}

/// What one launched page attempt produced.
enum PageRenderOutcome {
    /// The child returned pixels, its interpretation-warning flag, and its CPU.
    Rendered(Raster, bool, u64),
    /// The child ran and failed, so the attempt charges the page CPU budget.
    ChildFailed((EvidenceFailure, String)),
    /// The attempt stopped before any child ran, for example because the page
    /// reference is unavailable; it charges no child CPU.
    Unstarted((EvidenceFailure, String)),
}

impl PageRenderOutcome {
    /// Child CPU this attempt spent; a failed child may have used its whole
    /// page budget.
    const fn consumed_micros(&self, page_budget_micros: u64) -> u64 {
        match self {
            Self::Rendered(_, _, micros) => *micros,
            Self::ChildFailed(_) => page_budget_micros,
            Self::Unstarted(_) => 0,
        }
    }
}

/// Inputs shared by every page attempt within one document.
#[derive(Clone, Copy)]
struct PageLaunch<'a> {
    total_pages: usize,
    page_refs: &'a [PageRef],
    bytes: &'a [u8],
    password_supplied: bool,
    budgets: RenderBudgets,
    /// Document elapsed time sampled before spawning the chunk's workers.
    /// Each relative timeout starts later, so replay can accept a raster
    /// completed after the document wall-clock budget expires.
    elapsed: Duration,
    launchable: bool,
    /// Raster bytes retained before this chunk started. Once a page cannot fit
    /// the remaining retained-raster budget, no later page can add to it, so
    /// the page is rejected without starting a child.
    retained_bytes: usize,
}

/// A page's raster dimensions after the stateless size checks.
#[derive(Clone, Copy)]
struct RasterSize {
    bounds: Rect,
    width: u16,
    height: u16,
    pixels: usize,
}

/// Runs the size checks that no document state can change.
///
/// A page that fails them could never be rendered, so the outcome is the same
/// whether or not any requested output reads page pixels.
fn raster_size(page: &PageEvidence) -> Result<RasterSize, (EvidenceFailure, String)> {
    let Some(bounds) = page.bounds else {
        return Err((
            EvidenceFailure::Unresolved,
            "native page geometry is unavailable".into(),
        ));
    };
    let width = bounds.max.x - bounds.min.x;
    let height = bounds.max.y - bounds.min.y;
    if !width.is_finite()
        || !height.is_finite()
        || width <= 0.0
        || height <= 0.0
        || width.ceil() > f64::from(u16::MAX)
        || height.ceil() > f64::from(u16::MAX)
    {
        return Err((
            EvidenceFailure::ResourceLimit,
            "page dimensions exceed the raster limit".into(),
        ));
    }
    let (width, height) = (width.ceil() as u16, height.ceil() as u16);
    let pixels = usize::from(width) * usize::from(height);
    if pixels > MAX_PIXELS {
        return Err((
            EvidenceFailure::ResourceLimit,
            "retained raster budget exhausted".into(),
        ));
    }
    Ok(RasterSize {
        bounds,
        width,
        height,
        pixels,
    })
}

/// Runs the stateless part of one page's render attempt.
fn prepare_page(page: &PageEvidence, launch: &PageLaunch<'_>) -> PageAttempt {
    let PageLaunch {
        total_pages,
        page_refs,
        bytes,
        password_supplied,
        budgets,
        elapsed,
        launchable,
        retained_bytes,
    } = *launch;
    if password_supplied {
        return PageAttempt::Unrenderable((
            EvidenceFailure::Unsupported,
            "password-assisted rendering is not implemented".into(),
        ));
    }
    let RasterSize {
        bounds,
        width,
        height,
        pixels,
    } = match raster_size(page) {
        Ok(size) => size,
        Err(error) => return PageAttempt::Unrenderable(error),
    };
    // A missing page reference stops the attempt after the budget checks but
    // before a child exists, so it is reported as an unstarted attempt rather
    // than a child failure.
    // The retained-raster budget only grows, so a page that cannot fit the
    // budget at chunk start could never fit later in the walk either; the
    // replay reports the same resource-limit outcome without a child.
    let fits_retained =
        retained_bytes.saturating_add(pixels * 3) <= EvidenceLimits::default().max_raster_bytes;
    let reference = page_refs
        .get(page.page.0 as usize)
        .map(|reference| reference.0);
    let outcome = if !launchable || !fits_retained {
        None
    } else if let Some(reference) = reference {
        let remaining = budgets.document_wall.saturating_sub(elapsed);
        Some(
            match render_page(
                bytes,
                PageRender {
                    page: page.page.0 as usize,
                    pages: total_pages,
                    reference,
                },
                width,
                height,
                remaining.min(budgets.page_wall),
                budgets,
            ) {
                Ok((raster, warned, page_cpu_micros)) => {
                    PageRenderOutcome::Rendered(raster, warned, page_cpu_micros)
                }
                Err(error) => PageRenderOutcome::ChildFailed(error),
            },
        )
    } else {
        Some(PageRenderOutcome::Unstarted((
            EvidenceFailure::Unresolved,
            "native page reference is unavailable".into(),
        )))
    };
    PageAttempt::Launched {
        bounds,
        pixels,
        elapsed,
        outcome,
    }
}

/// One page identity passed to the bounded render child.
#[derive(Clone, Copy, Debug)]
struct PageRender {
    page: usize,
    pages: usize,
    reference: ObjectRef,
}

fn render_page(
    bytes: &[u8],
    request: PageRender,
    width: u16,
    height: u16,
    timeout: Duration,
    budgets: RenderBudgets,
) -> Result<(Raster, bool, u64), (EvidenceFailure, String)> {
    let failure = |error: std::io::Error| {
        (
            EvidenceFailure::BackendFailure,
            format!("render process: {error}"),
        )
    };
    let mut command = Command::new(std::env::current_exe().map_err(failure)?);
    command.args([
        "render-page",
        &request.page.to_string(),
        &request.pages.to_string(),
        &width.to_string(),
        &height.to_string(),
        &request.reference.object_number.to_string(),
        &request.reference.generation.to_string(),
        "--cpu-seconds",
        &budgets.page_cpu_seconds.to_string(),
    ]);
    let max_output = RESPONSE_HEADER + usize::from(width) * usize::from(height) * 3;
    let output = run_bounded(&mut command, bytes, max_output, timeout)?;
    if output.len() != max_output || output[0] > 1 {
        return Err((
            EvidenceFailure::BackendFailure,
            "invalid render response".into(),
        ));
    }
    let cpu_micros = u64::from_le_bytes(
        output[1..RESPONSE_HEADER]
            .try_into()
            .expect("render response header has eight CPU bytes"),
    );
    Ok((
        Raster {
            width: u32::from(width),
            height: u32::from(height),
            rgb: output[RESPONSE_HEADER..].to_vec(),
        },
        output[0] != 0,
        cpu_micros,
    ))
}

/// Bytes of address space one bounded worker may use.
///
/// A worker that also builds flow candidates installs this as its initial soft
/// limit and raises it to the sum with the flow ceiling before that phase.
pub(crate) const WORKER_ADDRESS_SPACE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Reason reported when a worker exceeds the deterministic CPU budget.
///
/// A worker that trips `RLIMIT_CPU` is terminated by the kernel; a worker that
/// enforces the same budget at its own checkpoint reports this same text, so
/// both enforcement points produce one outcome.
pub(crate) const WORKER_CPU_LIMIT_REASON: &str =
    "evidence process exceeded its CPU budget; no complete response was retained";

/// Drains bounded output concurrently with input, then kills and reaps on timeout.
pub fn run_bounded(
    command: &mut Command,
    bytes: &[u8],
    max_output: usize,
    timeout: Duration,
) -> Result<Vec<u8>, (EvidenceFailure, String)> {
    let failure = |error: std::io::Error| {
        (
            EvidenceFailure::BackendFailure,
            format!("evidence process: {error}"),
        )
    };
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(failure)?;
    let stdin = child
        .stdin
        .take()
        .expect("render process was spawned with piped stdin");
    let stdout = child
        .stdout
        .take()
        .expect("render process was spawned with piped stdout");
    thread::scope(|scope| {
        let writer = scope.spawn(move || {
            let mut stdin = stdin;
            stdin.write_all(bytes)
        });
        let reader = scope.spawn(move || {
            let mut output = Vec::new();
            stdout
                .take((max_output + 1) as u64)
                .read_to_end(&mut output)
                .map(|_| output)
        });
        let started = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) if started.elapsed() < timeout => thread::sleep(Duration::from_millis(10)),
                Ok(None) => {
                    break Err((
                        EvidenceFailure::ResourceLimit,
                        "worker wall-clock safety stop expired; this outcome depends on machine load"
                            .into(),
                    ));
                }
                Err(error) => break Err(failure(error)),
            }
        };
        if status.is_err() {
            let _ = child.kill();
        }
        let _ = child.wait();
        let written = writer.join().map_err(|_| {
            (
                EvidenceFailure::BackendFailure,
                "render input thread failed".into(),
            )
        })?;
        let output = reader.join().map_err(|_| {
            (
                EvidenceFailure::BackendFailure,
                "render output thread failed".into(),
            )
        })?;
        let output = output.map_err(failure)?;
        // A blocking oversized writer would otherwise be killed at the parent
        // deadline and misreported as a deadline exhaustion.
        if output.len() > max_output {
            return Err((
                EvidenceFailure::BackendFailure,
                "oversized evidence response".into(),
            ));
        }
        let status = status?;
        if !status.success() {
            if status.code().is_none() && cpu_limit_termination(status) {
                return Err((
                    EvidenceFailure::ResourceLimit,
                    WORKER_CPU_LIMIT_REASON.into(),
                ));
            }
            let kind = match status.code() {
                Some(3) => EvidenceFailure::ResourceLimit,
                Some(4) => EvidenceFailure::Unsupported,
                _ => EvidenceFailure::BackendFailure,
            };
            return Err((
                kind,
                format!("evidence process failed ({status}); no complete response was retained"),
            ));
        }
        written.map_err(failure)?;
        Ok(output)
    })
}

/// Returns the calling process's consumed user and system CPU time in micros.
///
/// `CLOCK_PROCESS_CPUTIME_ID` is the safe POSIX process CPU clock; it measures
/// the same user+system work as `getrusage(RUSAGE_SELF)` without sampling
/// `/proc` and without an unsafe `wait4` binding. The render and image workers
/// report this value in their responses so the parent can enforce their CPU
/// budgets and record the measured headroom.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn process_cpu_micros() -> u64 {
    use rustix::time::{ClockId, clock_gettime};

    let timespec = clock_gettime(ClockId::ProcessCPUTime);
    let seconds = u64::try_from(timespec.tv_sec).unwrap_or(0);
    let nanos = u64::try_from(timespec.tv_nsec).unwrap_or(0);
    seconds
        .saturating_mul(1_000_000)
        .saturating_add(nanos / 1_000)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn process_cpu_micros() -> u64 {
    0
}

/// The CPU budget configured by [`restrict_process`] terminates an exhausted
/// child with `SIGXCPU`, which is a typed resource-limit outcome rather than a
/// backend failure.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn cpu_limit_termination(status: std::process::ExitStatus) -> bool {
    use std::os::unix::process::ExitStatusExt;

    const SIGXCPU: i32 = 24;
    status.signal() == Some(SIGXCPU)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn cpu_limit_termination(_status: std::process::ExitStatus) -> bool {
    false
}

/// Whether a page contains an image `XObject` above the render pixel bound.
///
/// The scan reads only image dictionaries; it never decodes a stream. Form
/// `XObject` resources are followed recursively with a depth and entry bound so
/// a self-referential or pathological resource tree cannot make the preflight
/// itself unbounded.
fn page_image_exceeds_render_bound(page: &hayro::hayro_syntax::page::Page<'_>) -> bool {
    if page.page_stream().is_some_and(content_exceeds_render_bound) {
        return true;
    }
    let mut remaining = MAX_PREFLIGHT_XOBJECTS;
    resources_exceed_render_bound(page.resources(), 0, &mut remaining)
}

/// Whether one decoded content stream declares an oversized inline image.
fn content_exceeds_render_bound(content: &[u8]) -> bool {
    pdfdelta_core::pdf::max_inline_image_pixels(content) > MAX_RENDER_IMAGE_PIXELS
}

fn resources_exceed_render_bound(
    resources: &Resources<'_>,
    depth: usize,
    remaining: &mut usize,
) -> bool {
    if depth > MAX_PREFLIGHT_DEPTH || *remaining == 0 {
        return false;
    }
    for (name, _) in resources.x_objects.entries() {
        if *remaining == 0 {
            return false;
        }
        *remaining -= 1;
        let Some(stream) = resources.x_objects.get::<Stream<'_>>(name) else {
            continue;
        };
        let dict = stream.dict();
        let width = dict.get::<u32>(b"Width" as &[u8]).unwrap_or(0);
        let height = dict.get::<u32>(b"Height" as &[u8]).unwrap_or(0);
        if u64::from(width).saturating_mul(u64::from(height)) > MAX_RENDER_IMAGE_PIXELS {
            return true;
        }
        let is_form = dict
            .get::<Name<'_>>(b"Subtype" as &[u8])
            .is_some_and(|subtype| subtype.as_ref() == b"Form");
        if is_form
            && let Ok(decoded) = stream.decoded()
            && content_exceeds_render_bound(decoded.as_ref())
        {
            return true;
        }
        if let Some(form_resources) = dict.get::<Dict<'_>>(b"Resources" as &[u8]) {
            let nested = Resources::from_parent(form_resources, resources.clone());
            if resources_exceed_render_bound(&nested, depth + 1, remaining) {
                return true;
            }
        }
    }
    resources
        .parent()
        .is_some_and(|parent| resources_exceed_render_bound(parent, depth + 1, remaining))
}

/// Binary response: one warning flag followed by exactly width × height RGB bytes.
/// Exit codes distinguish rejected input (2), limits (3), and unsupported (4).
pub fn worker(
    page: usize,
    pages: usize,
    width: u16,
    height: u16,
    object_number: u32,
    generation: u16,
    cpu_seconds: u64,
) -> Result<(), u8> {
    restrict_process(cpu_seconds)?;
    if width == 0 || height == 0 || usize::from(width) * usize::from(height) > MAX_PIXELS {
        return Err(3);
    }
    let input_limit = ParseLimits::default().max_input_bytes;
    let mut bytes = Vec::new();
    std::io::stdin()
        .take(input_limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| 2)?;
    if bytes.len() > input_limit {
        return Err(3);
    }
    let pdf = hayro::hayro_syntax::Pdf::new(bytes).map_err(|_| 2)?;
    if pdf.pages().len() != pages {
        return Err(2);
    }
    let page = pdf.pages().get(page).ok_or(2)?;
    let reference = page.raw().obj_id().ok_or(2)?;
    if u32::try_from(reference.obj_number).ok() != Some(object_number)
        || u16::try_from(reference.gen_number).ok() != Some(generation)
    {
        return Err(2);
    }
    let (actual_width, actual_height) = page.render_dimensions();
    if actual_width.ceil() != f32::from(width) || actual_height.ceil() != f32::from(height) {
        return Err(2);
    }
    if page_image_exceeds_render_bound(page) {
        return Err(3);
    }
    let warned = Arc::new(AtomicBool::new(false));
    let sink = Arc::clone(&warned);
    let settings = hayro::hayro_interpret::InterpreterSettings {
        warning_sink: Arc::new(move |_| {
            sink.store(true, Ordering::Relaxed);
        }),
        ..Default::default()
    };
    let pixmap = hayro::render(
        page,
        &hayro::RenderCache::new(),
        &settings,
        &hayro::RenderSettings {
            width: Some(width),
            height: Some(height),
            bg_color: hayro::vello_cpu::color::palette::css::WHITE,
            ..Default::default()
        },
    );
    let cpu_micros = process_cpu_micros();
    let mut stdout = std::io::BufWriter::new(std::io::stdout().lock());
    stdout
        .write_all(&[u8::from(warned.load(Ordering::Relaxed))])
        .map_err(|_| 2)?;
    stdout.write_all(&cpu_micros.to_le_bytes()).map_err(|_| 2)?;
    for pixel in pixmap.data_as_u8_slice().as_chunks::<4>().0 {
        stdout.write_all(&pixel[..3]).map_err(|_| 2)?;
    }
    stdout.flush().map_err(|_| 2)
}

/// A process limit the worker could not install.
///
/// The parent observes only the worker's exit status, so the resource name and
/// the operating system's error are reported on stderr as well as returned. A
/// failed limit is an execution error (exit 4), never a render result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestrictProcessError {
    resource: &'static str,
    detail: String,
}

impl RestrictProcessError {
    /// Exit code the worker uses for a limit it could not install.
    pub const EXIT_CODE: u8 = 4;

    fn new(resource: &'static str, detail: impl Into<String>) -> Self {
        Self {
            resource,
            detail: detail.into(),
        }
    }

    /// The limit that failed, for example `RLIMIT_CPU`.
    #[must_use]
    pub const fn resource(&self) -> &'static str {
        self.resource
    }

    /// The operating system's error text, including its errno.
    #[must_use]
    pub fn detail(&self) -> &str {
        &self.detail
    }
}

impl std::fmt::Display for RestrictProcessError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "cannot install {} for the worker: {}",
            self.resource, self.detail
        )
    }
}

impl std::error::Error for RestrictProcessError {}

impl From<RestrictProcessError> for u8 {
    fn from(error: RestrictProcessError) -> Self {
        // A worker's stderr is normally discarded by its parent, but a direct
        // invocation should still name the failing limit.
        eprintln!("pdfdelta: {error}");
        RestrictProcessError::EXIT_CODE
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn install_limit(
    resource: rustix::process::Resource,
    name: &'static str,
    soft: u64,
    hard: u64,
) -> Result<(), RestrictProcessError> {
    use rustix::process::{Rlimit, setrlimit};

    setrlimit(
        resource,
        Rlimit {
            current: Some(soft),
            maximum: Some(hard),
        },
    )
    .map_err(|error| RestrictProcessError::new(name, error.to_string()))
}

/// Installs the worker's CPU, core-dump, and (on Linux) address-space limits.
///
/// # Errors
/// Returns [`RestrictProcessError`] naming the limit and the operating
/// system's error when any limit cannot be installed.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn restrict_process(cpu_seconds: u64) -> Result<(), RestrictProcessError> {
    restrict_process_with(cpu_seconds, WORKER_ADDRESS_SPACE_BYTES, None)
}

/// Ceilings a worker may raise its limits to once, after its acquisition role.
#[derive(Clone, Copy, Debug)]
pub struct LaterLimits {
    /// CPU seconds the whole process may use, including the acquisition role.
    pub cpu_seconds: u64,
    /// Address-space ceiling for the later phase.
    pub address_space: u64,
}

/// Installs the worker's limits with CPU and address-space ceilings that may be
/// raised once.
///
/// `cpu_seconds` and `address_space` bound the worker while it processes
/// untrusted input with the limits of its acquisition role. `later` holds the
/// ceilings a worker may raise those bounds to with [`raise_to_later_limits`]
/// after finishing that role, for a phase that needs more; they are installed
/// as the hard limits, so nothing can exceed them. Until the raise, the CPU
/// bound is the soft limit, so an acquisition that overruns it is terminated
/// exactly as in a worker without a later phase. `None` keeps the initial
/// ceilings for the whole process.
///
/// # Errors
///
/// Returns [`RestrictProcessError`] naming the limit and the operating
/// system's error when any limit cannot be installed.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn restrict_process_with(
    cpu_seconds: u64,
    address_space: u64,
    later: Option<LaterLimits>,
) -> Result<(), RestrictProcessError> {
    use rustix::process::Resource;

    let later_address_space = later.map_or(address_space, |later| {
        later.address_space.max(address_space)
    });
    let later_cpu_seconds = later.map_or(cpu_seconds, |later| later.cpu_seconds.max(cpu_seconds));
    // macOS rejects `RLIMIT_AS` at 2 GiB, so skip it there and arm the
    // counting allocator before any input is read; Linux enforces `RLIMIT_AS`.
    #[cfg(target_os = "macos")]
    crate::worker_allocator::enforce(address_space, later_address_space);
    #[cfg(target_os = "linux")]
    install_limit(
        Resource::As,
        "RLIMIT_AS",
        address_space,
        later_address_space,
    )?;
    // The soft limit is the acquisition budget; the hard limit sits one
    // second past the latest budget, so a worker that exhausts either phase
    // still ends in SIGXCPU rather than SIGKILL.
    let (soft, _) = cpu_rlimit(cpu_seconds);
    let (_, hard) = cpu_rlimit(later_cpu_seconds);
    install_limit(Resource::Cpu, "RLIMIT_CPU", soft, hard)?;
    install_limit(Resource::Core, "RLIMIT_CORE", 0, 0)?;
    Ok(())
}

/// Soft and hard `RLIMIT_CPU` values for a CPU budget.
///
/// The soft limit delivers `SIGXCPU`, which [`cpu_limit_termination`] reports
/// as the CPU budget. The hard limit sits one second later and only kills a
/// worker that ignores `SIGXCPU`. Linux checks the hard limit first, so equal
/// limits would end every exhausted worker with an unclassified `SIGKILL`.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn cpu_rlimit(cpu_seconds: u64) -> (u64, u64) {
    (cpu_seconds, cpu_seconds.saturating_add(1))
}

/// Raises the worker's CPU and address-space limits to `later`.
///
/// `later` must not exceed the [`LaterLimits`] installed by
/// [`restrict_process_with`]; those are the hard limits.
///
/// # Errors
///
/// Returns [`RestrictProcessError`] when a limit cannot be raised, for example
/// because it was not installed as a raisable limit.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn raise_to_later_limits(later: LaterLimits) -> Result<(), RestrictProcessError> {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};

    #[cfg(target_os = "macos")]
    crate::worker_allocator::raise(later.address_space).map_err(|hard_limit| {
        RestrictProcessError::new(
            "worker allocation ceiling",
            format!(
                "cannot raise to {} bytes above the hard ceiling of {hard_limit}",
                later.address_space
            ),
        )
    })?;
    // `Rlimit`'s `None` means unlimited, so each installed hard limit must be
    // read back and passed explicitly instead of left unset.
    let raise = |resource: Resource, name: &'static str, current: u64| {
        setrlimit(
            resource,
            Rlimit {
                current: Some(current),
                maximum: getrlimit(resource).maximum,
            },
        )
        .map_err(|error| RestrictProcessError::new(name, error.to_string()))
    };
    #[cfg(target_os = "linux")]
    raise(Resource::As, "RLIMIT_AS", later.address_space)?;
    raise(Resource::Cpu, "RLIMIT_CPU", later.cpu_seconds)
}

/// Non-Unix platforms have no worker resource limits to install.
///
/// # Errors
/// Always returns [`RestrictProcessError`]: a worker must not run without the
/// limits the rest of the pipeline assumes.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn restrict_process(_cpu_seconds: u64) -> Result<(), RestrictProcessError> {
    Err(RestrictProcessError::new(
        "worker resource limits",
        "unsupported platform",
    ))
}

/// Non-Unix platforms cannot install a raisable ceiling either.
///
/// # Errors
///
/// Always returns [`RestrictProcessError`].
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn restrict_process_with(
    _cpu_seconds: u64,
    _address_space: u64,
    _later: Option<LaterLimits>,
) -> Result<(), RestrictProcessError> {
    restrict_process(0)
}

/// Non-Unix platforms cannot raise worker limits.
///
/// # Errors
///
/// Always returns [`RestrictProcessError`].
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn raise_to_later_limits(_later: LaterLimits) -> Result<(), RestrictProcessError> {
    restrict_process(0)
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;

    fn image_page_pdf(width: u32, height: u32) -> Vec<u8> {
        use lopdf::{Document, Object, Stream as LopdfStream, dictionary};

        let mut document = Document::with_version("1.5");
        let pages = document.new_object_id();
        let image = document.add_object(LopdfStream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => i64::from(width),
                "Height" => i64::from(height),
                "BitsPerComponent" => 1,
                "ColorSpace" => "DeviceGray",
                "ImageMask" => true,
            },
            vec![0_u8; 8],
        ));
        let contents = document.add_object(LopdfStream::new(
            dictionary! {},
            b"q 100 0 0 100 0 0 cm /Im0 Do Q".to_vec(),
        ));
        let page = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages,
            "MediaBox" => vec![Object::from(0), Object::from(0), Object::from(100), Object::from(100)],
            "Resources" => dictionary! { "XObject" => dictionary! { "Im0" => image } },
            "Contents" => contents,
        });
        document.objects.insert(
            pages,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page)],
                "Count" => 1,
            }),
        );
        let catalog = document.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages });
        document.trailer.set("Root", catalog);
        let mut bytes = Vec::new();
        document
            .save_to(&mut bytes)
            .expect("image fixture serializes");
        bytes
    }

    #[test]
    fn oversized_image_x_object_is_rejected_before_render() {
        let bytes = image_page_pdf(19_848, 28_063);
        let pdf = hayro::hayro_syntax::Pdf::new(bytes).expect("fixture parses");
        let page = pdf.pages().first().expect("fixture page");
        assert!(page_image_exceeds_render_bound(page));
    }

    #[test]
    fn ordinary_image_x_object_passes_the_render_preflight() {
        let bytes = image_page_pdf(100, 100);
        let pdf = hayro::hayro_syntax::Pdf::new(bytes).expect("fixture parses");
        let page = pdf.pages().first().expect("fixture page");
        assert!(!page_image_exceeds_render_bound(page));
    }

    #[test]
    fn document_cpu_exhaustion_is_a_resource_limit_with_no_raster() {
        use pdfdelta_core::{
            document::PageEvidence,
            model::{Document, Glyph, PageId, Rect},
        };

        let mut store = EvidenceStore {
            revision: String::new(),
            backends: Vec::new(),
            pages: vec![PageEvidence {
                page: PageId(0),
                bounds: Some(Rect {
                    min: Vec2 { x: 0.0, y: 0.0 },
                    max: Vec2 { x: 100.0, y: 100.0 },
                }),
            }],
            native: Document::<Glyph>::new(Vec::new()),
            rendered: Vec::new(),
            structured: Vec::new(),
            inventories: Vec::new(),
            key_inventories: Vec::new(),
            native_structures: Vec::new(),
            issues: Vec::new(),
        };
        collect_with_budgets(
            &mut store,
            &[],
            &[],
            false,
            RenderBudgets {
                page_cpu_seconds: PAGE_CPU_BUDGET_SECONDS,
                document_cpu_micros: 0,
                page_wall: Duration::from_secs(1),
                document_wall: Duration::from_secs(1),
            },
            PixelConsumers::Present,
        );
        assert!(store.rendered.is_empty(), "an exhausted page has no raster");
        assert_eq!(store.issues.len(), 1);
        assert_eq!(store.issues[0].kind, EvidenceFailure::ResourceLimit);
        assert_eq!(store.issues[0].reason, DOCUMENT_CPU_BUDGET_REASON);
    }

    #[test]
    fn unrequested_pixels_keep_the_stateless_size_rejections() {
        use pdfdelta_core::{
            document::PageEvidence,
            model::{Document, Glyph, PageId, Rect},
        };

        let page = |index: u32, width: f64, height: f64| PageEvidence {
            page: PageId(index),
            bounds: Some(Rect {
                min: Vec2 { x: 0.0, y: 0.0 },
                max: Vec2 {
                    x: width,
                    y: height,
                },
            }),
        };
        let mut store = EvidenceStore {
            revision: String::new(),
            backends: Vec::new(),
            pages: vec![
                page(0, 612.0, 792.0),
                page(1, 70_000.0, 10.0),
                page(2, 60_000.0, 60_000.0),
            ],
            native: Document::<Glyph>::new(Vec::new()),
            rendered: Vec::new(),
            structured: Vec::new(),
            inventories: Vec::new(),
            key_inventories: Vec::new(),
            native_structures: Vec::new(),
            issues: Vec::new(),
        };
        collect(&mut store, &[], &[], false, 1.0, PixelConsumers::Absent);
        let outcomes = store
            .issues
            .iter()
            .map(|issue| (issue.kind, issue.reason.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(
            outcomes,
            [
                (
                    EvidenceFailure::Unresolved,
                    PAGE_PIXELS_NOT_REQUESTED_REASON
                ),
                (
                    EvidenceFailure::ResourceLimit,
                    "page dimensions exceed the raster limit"
                ),
                (
                    EvidenceFailure::ResourceLimit,
                    "retained raster budget exhausted"
                ),
            ]
        );
    }

    #[test]
    fn render_batches_end_before_a_raster_the_replay_would_discard() {
        use pdfdelta_core::model::{PageId, Rect};

        let page = |index: u32, side: f64| PageEvidence {
            page: PageId(index),
            bounds: Some(Rect {
                min: Vec2 { x: 0.0, y: 0.0 },
                max: Vec2 { x: side, y: side },
            }),
        };
        // 2,000 x 2,000 pixels retain 12,000,000 RGB bytes each.
        let pages = (0..8).map(|index| page(index, 2_000.0)).collect::<Vec<_>>();
        let budget = EvidenceLimits::default().max_raster_bytes;
        assert_eq!(raster_batch_end(&pages, 0, 8, 0), 8);
        // Room for two more rasters: the third page would be discarded.
        assert_eq!(raster_batch_end(&pages, 0, 8, budget - 24_000_000), 2);
        assert_eq!(raster_batch_end(&pages, 3, 8, budget - 24_000_000), 5);
        // The first page decides its own fit against the exact retained bytes.
        assert_eq!(raster_batch_end(&pages, 0, 8, budget), 1);
        // Pages that cannot be rendered at all reserve nothing.
        let mut mixed = pages.clone();
        mixed[1].bounds = None;
        assert_eq!(raster_batch_end(&mixed, 0, 8, budget - 24_000_000), 3);
    }

    #[test]
    fn document_cpu_budget_charges_pages_and_failed_pages() {
        let page_micros = PAGE_CPU_BUDGET_SECONDS * 1_000_000;
        let mut cpu = DocumentCpu::new(2 * page_micros, page_micros);
        assert!(!cpu.exhausted());
        cpu.charge_kept(page_micros - 1);
        assert!(!cpu.exhausted());
        cpu.charge_failed_page();
        assert!(!cpu.exhausted());
        cpu.charge_kept(1);
        assert!(cpu.exhausted());
        cpu.charge_kept(1);
        assert!(cpu.exhausted());
    }

    #[test]
    fn document_cpu_batches_reserve_a_page_budget_per_launch() {
        let page_micros = PAGE_CPU_BUDGET_SECONDS * 1_000_000;
        let mut cpu = DocumentCpu::new(10 * page_micros, page_micros);
        assert_eq!(cpu.launch_batch(8), 8);
        cpu.charge_kept(3 * page_micros);
        cpu.charge_spent(3 * page_micros);
        assert_eq!(cpu.launch_batch(8), 7);
        cpu.charge_kept(6 * page_micros + 1);
        cpu.charge_spent(6 * page_micros + 1);
        assert_eq!(cpu.launch_batch(8), 1);
        cpu.charge_kept(page_micros);
        cpu.charge_spent(page_micros);
        assert!(cpu.exhausted());
        assert_eq!(cpu.launch_batch(8), 1);
    }

    #[test]
    fn document_cpu_batches_count_discarded_children() {
        let page_micros = PAGE_CPU_BUDGET_SECONDS * 1_000_000;
        let mut cpu = DocumentCpu::new(10 * page_micros, page_micros);
        // One batch of eight children ran. The replay kept one page and
        // discarded the other seven on the retained-raster budget.
        cpu.charge_kept(page_micros);
        cpu.charge_spent(8 * page_micros);
        assert!(!cpu.exhausted(), "the walk kept one page");
        assert_eq!(
            cpu.launch_batch(8),
            2,
            "later batches are sized from the discarded children's CPU"
        );
    }

    #[test]
    fn render_budgets_scale_with_the_limit_factor() {
        let base = RenderBudgets::for_limit_scale(1.0);
        assert_eq!(base.page_cpu_seconds, 10);
        assert_eq!(base.document_cpu_micros, 120_000_000);
        assert_eq!(base.page_wall, Duration::from_mins(2));
        assert_eq!(base.document_wall, Duration::from_mins(10));

        let scaled = RenderBudgets::for_limit_scale(2.5);
        assert_eq!(scaled.page_cpu_seconds, 25);
        assert_eq!(scaled.document_cpu_micros, 300_000_000);
        assert_eq!(scaled.page_wall, Duration::from_mins(5));
        assert_eq!(scaled.document_wall, Duration::from_mins(25));

        let saturated = RenderBudgets::for_limit_scale(f64::MAX);
        assert_eq!(saturated.page_cpu_seconds, u64::MAX);
        assert_eq!(saturated.document_cpu_micros, u64::MAX);
        assert_eq!(saturated.page_wall, Duration::from_secs(u64::MAX));
        assert_eq!(saturated.document_wall, Duration::from_secs(u64::MAX));
    }

    #[test]
    fn document_cpu_budget_reason_is_explicit() {
        assert!(DOCUMENT_CPU_BUDGET_REASON.contains("document CPU budget"));
        assert!(DOCUMENT_CPU_BUDGET_REASON.contains("deterministic"));
    }

    #[test]
    fn worker_resource_limits_install_in_a_child() {
        const CHILD: &str = "PDFDELTA_RESTRICT_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            match restrict_process(5) {
                Ok(()) => std::process::exit(0),
                Err(error) => {
                    eprintln!("{error}");
                    std::process::exit(4);
                }
            }
        }
        let output = Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "render::tests::worker_resource_limits_install_in_a_child",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .expect("child test process");
        assert!(
            output.status.success(),
            "resource limits must install on this platform: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn later_cpu_limit_applies_only_after_the_raise() {
        const CHILD: &str = "PDFDELTA_LATER_CPU_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            use rustix::process::{Resource, getrlimit};

            let later = LaterLimits {
                cpu_seconds: 4,
                address_space: WORKER_ADDRESS_SPACE_BYTES,
            };
            restrict_process_with(1, WORKER_ADDRESS_SPACE_BYTES, Some(later))
                .expect("install worker resource limits");
            // Signal delivery need not coincide with a process CPU clock sample
            // on macOS. Inspect the kernel limits on each side of the checkpoint.
            let before = getrlimit(Resource::Cpu);
            assert_eq!(before.current, Some(1));
            // The hard limit keeps one second of headroom past the later
            // budget so exhausting it still ends in SIGXCPU.
            assert_eq!(before.maximum, Some(5));
            raise_to_later_limits(later).expect("raise to the installed later limits");
            let after = getrlimit(Resource::Cpu);
            assert_eq!(after.current, Some(4));
            assert_eq!(after.maximum, before.maximum);
            return;
        }
        let output = Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "render::tests::later_cpu_limit_applies_only_after_the_raise",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .expect("child test process");
        assert!(
            output.status.success(),
            "worker limit transition failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn worker_memory_limit_terminates_or_rejects_an_excess_reservation() {
        const CHILD: &str = "PDFDELTA_LIMIT_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            restrict_process(3).expect("install worker resource limits");
            let mut bytes = Vec::<u8>::new();
            // Linux enforces RLIMIT_AS here and returns the allocation error.
            // macOS does not enforce RLIMIT_AS, so the worker allocator
            // terminates the process with the limits exit code before this
            // reservation can return. In both cases the parent must see the
            // same typed resource-limit outcome.
            assert!(bytes.try_reserve_exact(3 * 1024 * 1024 * 1024).is_err());
            std::process::exit(3);
        }
        let mut command = Command::new(std::env::current_exe().expect("test executable"));
        command
            .args([
                "--exact",
                "render::tests::worker_memory_limit_terminates_or_rejects_an_excess_reservation",
                "--nocapture",
            ])
            .env(CHILD, "1");
        let error = run_bounded(&mut command, &[], 16 * 1024, Duration::from_secs(5))
            .expect_err("the worker memory ceiling must terminate an excess reservation");
        assert_eq!(error.0, EvidenceFailure::ResourceLimit);
        assert!(error.1.contains("exit status: 3"), "{}", error.1);
    }

    #[test]
    fn worker_wall_safety_stop_is_distinct_from_the_cpu_budget() {
        let mut command = Command::new("sh");
        command.args(["-c", "exec sleep 30"]);
        let started = Instant::now();
        let error = run_bounded(
            &mut command,
            &vec![0; 512 * 1024],
            64,
            Duration::from_millis(50),
        )
        .expect_err("worker must not outlive its wall-clock safety stop");
        assert_eq!(error.0, EvidenceFailure::ResourceLimit);
        assert!(error.1.contains("wall-clock safety stop"), "{}", error.1);
        assert!(error.1.contains("machine load"), "{}", error.1);
        assert!(!error.1.contains("CPU budget"), "{}", error.1);
        // A missing kill would leave the scoped input writer waiting for sleep.
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn worker_output_limit_does_not_return_a_truncated_success() {
        let mut command = Command::new("sh");
        command.args(["-c", "printf 123456789"]);
        let error = run_bounded(&mut command, &[], 8, Duration::from_secs(5))
            .expect_err("the ninth byte exceeds the response budget");
        assert_eq!(error.0, EvidenceFailure::BackendFailure);

        let mut command = Command::new("cat");
        let output = run_bounded(&mut command, b"healthy", 8, Duration::from_secs(5))
            .expect("an independent bounded request remains usable");
        assert_eq!(output, b"healthy");
    }

    #[test]
    fn worker_cpu_exhaustion_reports_the_cpu_budget() {
        let mut command = Command::new("sh");
        // Only the soft limit is set so the child is terminated by SIGXCPU
        // instead of the shell's ignored-signal SIGKILL fallback.
        command.args(["-c", "ulimit -S -t 1; while :; do :; done"]);
        let error = run_bounded(&mut command, &[], 64, Duration::from_secs(5))
            .expect_err("a cpu-exhausted worker must not be reported as healthy");
        assert_eq!(error.0, EvidenceFailure::ResourceLimit);
        assert!(error.1.contains("CPU budget"), "{}", error.1);
        assert!(!error.1.contains("wall-clock safety"), "{}", error.1);
    }

    #[test]
    fn installed_cpu_limits_end_in_sigxcpu_not_sigkill() {
        // Linux checks the hard limit first, so a soft limit equal to the
        // hard one kills with SIGKILL and the CPU budget would be reported as
        // a backend failure.
        let (soft, hard) = cpu_rlimit(1);
        let mut command = Command::new("sh");
        command.args([
            "-c",
            &format!("ulimit -S -t {soft}; ulimit -H -t {hard}; while :; do :; done"),
        ]);
        let error = run_bounded(&mut command, &[], 64, Duration::from_secs(10))
            .expect_err("a cpu-exhausted worker must not be reported as healthy");
        assert_eq!(error.0, EvidenceFailure::ResourceLimit, "{}", error.1);
        assert!(error.1.contains("CPU budget"), "{}", error.1);
    }

    #[test]
    fn blocking_oversized_output_is_not_reported_as_a_deadline() {
        let mut command = Command::new("sh");
        command.args(["-c", "yes 1234567890"]);
        let started = Instant::now();
        let error = run_bounded(&mut command, &[], 8, Duration::from_secs(5))
            .expect_err("unbounded output must not be returned");
        assert_eq!(error.0, EvidenceFailure::BackendFailure);
        assert!(error.1.contains("oversized"), "{}", error.1);
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
