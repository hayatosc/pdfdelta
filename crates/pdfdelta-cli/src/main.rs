use std::{
    collections::BTreeSet,
    io::{self, Write},
    process::ExitCode,
};

use clap::{CommandFactory, Parser};
use pdfdelta_diff::Error as DiffError;

mod agent_review;
mod allocator;
mod args;
mod compare;
mod evidence_compare;
mod evidence_text;
mod extraction_cache;
mod flow_cmd;
mod flow_exit;
mod flow_full;
mod flow_native;
mod flow_review;
mod flow_sources;
mod flow_trace;
mod fs;
mod image_hashes;
mod inspect;
mod native_worker;
mod prepared;
mod profile;
mod render;
mod review;
mod text_envelope;
mod widgets;
#[cfg(target_os = "macos")]
mod worker_allocator;

#[cfg(target_os = "macos")]
#[global_allocator]
static WORKER_ALLOCATOR: worker_allocator::WorkerAllocator = worker_allocator::WorkerAllocator;

/// Allocation-heavy normalization and matching run on several threads at once;
/// mimalloc recycles those short-lived blocks across threads without per-arena
/// contention. macOS keeps its counting allocator, which enforces the worker
/// memory ceiling there.
#[cfg(not(target_os = "macos"))]
#[global_allocator]
static GLOBAL_ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

use crate::{
    args::{Cli, Command, CompareCommand, resolve_color},
    compare::{ExitStatus, report_fatal_error},
    inspect::inspect_document,
};

/// Runs `pdfdelta flow`, the text-only comparison.
fn run_flow(flow: &args::FlowArgs, color: args::ColorChoice) -> Result<u8, DiffError> {
    if let Some(output) = std::env::var_os("PDFDELTA_FLOW_BUILD_OUTPUT") {
        let scale = std::env::var("PDFDELTA_FLOW_BUILD_SCALE")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(flow.limit_scale);
        return flow_cmd::build_candidate_cache(&flow.old, std::path::Path::new(&output), scale);
    }
    let old_password = crate::fs::read_side_password(flow.old_password_file.as_deref())?;
    let new_password = crate::fs::read_side_password(flow.new_password_file.as_deref())?;
    let old_fonts = crate::fs::parse_external_font_identities(&flow.old_font_identity)
        .map_err(DiffError::backend)?;
    let new_fonts = crate::fs::parse_external_font_identities(&flow.new_font_identity)
        .map_err(DiffError::backend)?;
    let cache = flow
        .extraction_cache_dir
        .as_deref()
        .map(crate::extraction_cache::ExtractionCache::new);
    // The text-only comparison writes the same report, text, trace, and
    // bundle destinations as the default command, so it applies the same
    // alias and collision checks before any PDF is read.
    compare::validate_destinations(CompareCommand {
        old_path: Some(&flow.old),
        new_path: Some(&flow.new),
        trace_path: flow.trace_json.as_deref(),
        old_password_file: flow.old_password_file.as_deref(),
        new_password_file: flow.new_password_file.as_deref(),
        old_font_identities: &flow.old_font_identity,
        new_font_identities: &flow.new_font_identity,
        limit_scale: flow.limit_scale,
        extraction_cache_dir: flow.extraction_cache_dir.as_deref(),
        options: args::ComparisonOptions {
            json_path: flow.json.as_deref(),
            review_dir: None,
            agent_review_dir: flow.agent_review.as_deref(),
            limit_scale: flow.limit_scale,
            output_path: flow.output.as_deref(),
            quiet: flow.quiet,
            color,
        },
    })?;
    if let Some(flow_json) = flow.flow_json.as_deref() {
        let sidecars = flow
            .tokens
            .then(|| flow_cmd::token_sidecar_paths(flow_json));
        let mut others = vec![
            flow.json.as_deref(),
            flow.output.as_deref(),
            flow.trace_json.as_deref(),
            flow.extraction_cache_dir.as_deref(),
            flow.old_password_file.as_deref(),
            flow.new_password_file.as_deref(),
            Some(flow.old.as_path()),
            Some(flow.new.as_path()),
        ];
        for path in std::iter::once(flow_json)
            .chain(sidecars.iter().flatten().map(std::path::PathBuf::as_path))
        {
            for other in others.iter().flatten() {
                if crate::fs::paths_refer_to_same_file(path, other, "flow output collision")
                    .map_err(DiffError::backend)?
                {
                    return Err(DiffError::backend(format!(
                        "refusing flow output {}: it names another input or output {}",
                        path.display(),
                        other.display()
                    )));
                }
            }
            if let Some(directory) = flow.agent_review.as_deref() {
                crate::review::bundle::validate_destination(directory, &[Some(path)])?;
            }
            others.push(Some(path));
        }
    }
    // A report written to a file has no terminal to inspect, so `auto` stays
    // plain there; stdout keeps the same auto/always/never contract.
    let color = if flow.output.is_some() {
        color == args::ColorChoice::Always
    } else {
        resolve_color(color)
    };
    flow_native::run(
        &flow.old,
        &flow.new,
        &flow_native::NativeFlowOptions {
            limit_scale: flow.limit_scale,
            old_password: old_password.as_deref(),
            new_password: new_password.as_deref(),
            old_font_identities: &old_fonts,
            new_font_identities: &new_fonts,
            cache: cache.as_ref(),
            json_path: flow.json.as_deref(),
            output_path: flow.output.as_deref(),
            quiet: flow.quiet,
            color,
            full_json: flow.full_json,
            flow_json_path: flow.flow_json.as_deref(),
            include_tokens: flow.tokens,
            include_geometry: flow.geometry,
            trace_json: flow.trace_json.as_deref(),
            agent_review_dir: flow.agent_review.as_deref(),
            agent_case_budget: flow.agent_case_budget,
        },
        &mut std::io::stdout(),
    )
}

/// Answers one bounded query against an existing bundle.
///
/// A successful read exits 0 whatever the original comparison concluded: the
/// engine's own status travels inside the payload, so a caller never confuses
/// "this bundle was readable" with "the comparison was complete".
fn review_query<W: Write>(action: args::ReviewCommand, diagnostics: &mut W) -> ExitCode {
    let answer = match action {
        args::ReviewCommand::List {
            directory,
            cursor,
            max_output_bytes,
        } => agent_review::list(&directory, cursor.as_deref(), max_output_bytes),
        args::ReviewCommand::Import {
            directory,
            decisions,
            output,
            max_output_bytes,
        } => agent_review::import(&directory, &decisions, &output, max_output_bytes),
        args::ReviewCommand::Render {
            directory,
            case,
            output,
            max_output_bytes,
        } => agent_review::render(&directory, &case, &output, max_output_bytes),
        args::ReviewCommand::Show {
            directory,
            case,
            detail,
            cursor,
            max_output_bytes,
        } => agent_review::show(
            &directory,
            &case,
            detail.into(),
            cursor.as_deref(),
            max_output_bytes,
        ),
    };
    match answer {
        Ok(payload) => match agent_review::emit(&payload) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                report_fatal_error(diagnostics, &error);
                ExitCode::from(ExitStatus::ExecutionError.code())
            }
        },
        Err(error) => {
            // The failure itself is a bounded JSON document, so a caller can
            // parse the refusal with the same reader it uses for answers.
            let encoded = serde_json::to_vec(&error)
                .unwrap_or_else(|_| br#"{"error":"encoding_failed"}"#.to_vec());
            let _ = agent_review::emit(&encoded);
            ExitCode::from(ExitStatus::ExecutionError.code())
        }
    }
}

/// Whether evidence collection runs while the flow engine compares text.
///
/// Prepared evidence no longer waits for a native worker child, so finishing
/// it can overlap a flow phase that reads only prepared candidates. When those
/// candidates are missing, the flow phase extracts both sides in process, and
/// the in-process memory gate `collect_together` applies as on the in-process
/// path.
const fn overlap_collection(
    prepared_evidence: bool,
    prepared_flow: bool,
    collect_together: bool,
) -> bool {
    (prepared_evidence && prepared_flow) || collect_together
}

fn main() -> ExitCode {
    allocator::configure();
    let cli = Cli::parse();
    // Hidden worker modes exist only to serve one bounded request; their
    // stderr is usually discarded, so timing them would add noise (or, for a
    // worker whose stderr is inherited, unrelated lines) without a reader.
    let _total = (!cli.command.as_ref().is_some_and(Command::is_worker))
        .then(|| profile::span("process_total"));
    // Each diagnostic takes the stderr lock for its own write and releases
    // it. Holding the guard for the lifetime of the command would block every
    // worker thread that writes a diagnostic while this thread waits to join
    // it, which deadlocks: the lock is only re-entrant for this thread.
    let mut stderr = io::stderr();
    match cli.command {
        Some(Command::TextEnvelope {
            input,
            max_work,
            max_cells,
            max_output_bytes,
        }) => match text_envelope::query(&input, max_work, max_cells, max_output_bytes) {
            Ok(payload) => match agent_review::emit(&payload) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    report_fatal_error(&mut stderr, &error);
                    ExitCode::from(ExitStatus::ExecutionError.code())
                }
            },
            Err(error) => {
                report_fatal_error(&mut stderr, &error);
                ExitCode::from(ExitStatus::ExecutionError.code())
            }
        },
        Some(Command::HashImages { cpu_seconds }) => match image_hashes::worker(cpu_seconds) {
            Ok(()) => ExitCode::SUCCESS,
            Err(code) => ExitCode::from(code),
        },
        Some(Command::HashImagePage { page, cpu_seconds }) => {
            match image_hashes::worker_page(page, cpu_seconds) {
                Ok(()) => ExitCode::SUCCESS,
                Err(code) => ExitCode::from(code),
            }
        }
        Some(Command::HashImagePageEncoded { page, cpu_seconds }) => {
            match image_hashes::worker_encoded_page(page, cpu_seconds) {
                Ok(()) => ExitCode::SUCCESS,
                Err(code) => ExitCode::from(code),
            }
        }
        Some(Command::AcquireNative) => match native_worker::worker() {
            Ok(()) => ExitCode::SUCCESS,
            Err(code) => ExitCode::from(code),
        },
        Some(Command::RenderPage {
            page,
            pages,
            width,
            height,
            object_number,
            generation,
            cpu_seconds,
        }) => match render::worker(
            page,
            pages,
            width,
            height,
            object_number,
            generation,
            cpu_seconds,
        ) {
            Ok(()) => ExitCode::SUCCESS,
            Err(code) => ExitCode::from(code),
        },
        Some(Command::Inspect {
            document,
            backend_info,
            glyphs,
            objects,
            svg,
            password_file,
            font_identity,
        }) => match inspect_document(
            &document,
            backend_info,
            glyphs,
            objects,
            svg.as_deref(),
            password_file.as_deref(),
            &font_identity,
        ) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                report_fatal_error(&mut stderr, &error);
                ExitCode::from(ExitStatus::ExecutionError.code())
            }
        },
        Some(Command::Flow(flow)) => match run_flow(&flow, cli.color) {
            Ok(code) => ExitCode::from(code),
            Err(error) => {
                report_fatal_error(&mut stderr, &error.to_string());
                ExitCode::from(ExitStatus::ExecutionError.code())
            }
        },
        Some(Command::Review { action }) => review_query(action, &mut stderr),
        Some(Command::Completions { shell }) => {
            let mut cmd = Cli::command();
            let name = cmd.get_name().to_string();
            let stdout = io::stdout();
            let mut stdout = stdout.lock();
            clap_complete::generate(shell, &mut cmd, name, &mut stdout);
            let _ = stdout.flush();
            ExitCode::SUCCESS
        }
        None => {
            let command = CompareCommand {
                old_path: cli.old.as_deref(),
                new_path: cli.new.as_deref(),
                trace_path: cli.trace_json.as_deref(),
                old_password_file: cli.old_password_file.as_deref(),
                new_password_file: cli.new_password_file.as_deref(),
                old_font_identities: &cli.old_font_identity,
                new_font_identities: &cli.new_font_identity,
                limit_scale: cli.limit_scale,
                extraction_cache_dir: cli.extraction_cache_dir.as_deref(),
                options: args::ComparisonOptions {
                    json_path: cli.json.as_deref(),
                    review_dir: cli.review.as_deref(),
                    agent_review_dir: cli.agent_review.as_deref(),
                    limit_scale: cli.limit_scale,
                    output_path: cli.output.as_deref(),
                    quiet: cli.quiet,
                    color: cli.color,
                },
            };
            let result = (|| -> Result<u8, DiffError> {
                let old = cli.old.as_deref().ok_or_else(|| {
                    DiffError::backend("cannot compare PDFs: OLD_PDF is required")
                })?;
                let new = cli.new.as_deref().ok_or_else(|| {
                    DiffError::backend("cannot compare PDFs: NEW_PDF is required")
                })?;
                let old_password = crate::fs::read_side_password(cli.old_password_file.as_deref())?;
                let new_password = crate::fs::read_side_password(cli.new_password_file.as_deref())?;
                let old_fonts = crate::fs::parse_external_font_identities(&cli.old_font_identity)
                    .map_err(DiffError::backend)?;
                let new_fonts = crate::fs::parse_external_font_identities(&cli.new_font_identity)
                    .map_err(DiffError::backend)?;
                let cache = cli
                    .extraction_cache_dir
                    .as_deref()
                    .map(crate::extraction_cache::ExtractionCache::new);
                // Both paths write the same report, text, trace, and bundle
                // destinations, so they apply the same alias and collision
                // checks, before any PDF is read.
                compare::validate_destinations(command)?;
                {
                    let channels: BTreeSet<_> =
                        cli.channels.iter().copied().map(Into::into).collect();
                    if let Some(path) = cli.trace_json.as_deref()
                        && path.exists()
                    {
                        return Err(DiffError::backend(format!(
                            "refusing to overwrite existing flow trace report {}: output path already exists",
                            path.display()
                        )));
                    }
                    let mut flow_trace = cli
                        .trace_json
                        .as_deref()
                        .map(|_| crate::flow_trace::FlowTrace::new(old, new, cli.limit_scale));
                    let flow_span = profile::span("main_flow_comparison");
                    // Shared-evidence collection and the flow text engine are
                    // independent, and the collection spends most of its time
                    // waiting for bounded child processes while the flow engine
                    // is CPU-bound in this process. Both run on separate OS
                    // threads; only the collection thread starts children, so
                    // process creation stays single-source.
                    // The flow peak and the evidence-collection peak have
                    // separate budgets: large inputs may still prepare both
                    // flow sides at once, but finish evidence afterwards so
                    // image and render workers do not overlap the flow documents.
                    let preparation = channels
                        .contains(&pdfdelta_core::document::Channel::Text)
                        .then(|| {
                            flow_cmd::PreparationEstimate::measure(
                                std::path::Path::new(old),
                                std::path::Path::new(new),
                            )
                        });
                    let serial_sides = preparation
                        .as_ref()
                        .is_some_and(flow_cmd::PreparationEstimate::needs_serial_sides);
                    // A per-side child holds its own extraction, candidates, and
                    // evidence, so the pair budget differs from the in-process
                    // flow budget.
                    let serial_prepared_sides = preparation
                        .as_ref()
                        .is_some_and(flow_cmd::PreparationEstimate::needs_serial_prepared_sides);
                    let collect_together = channels
                        .contains(&pdfdelta_core::document::Channel::Text)
                        && !preparation
                            .as_ref()
                            .is_some_and(flow_cmd::PreparationEstimate::needs_serial_collection);
                    // One bounded child per side extracts once for both products:
                    // the reading-order candidates the text channel needs and the
                    // native evidence every channel reads. The parent then holds
                    // only the compact candidates and the evidence stores, never a
                    // raw extraction.
                    let prepared_pair =
                        prepared::eligible(&command, &channels, flow_trace.is_some())
                            .then(|| {
                                prepared::prepare_pair(
                                    std::path::Path::new(old),
                                    std::path::Path::new(new),
                                    &command,
                                    &channels,
                                    serial_prepared_sides,
                                )
                            })
                            .transpose()?
                            .flatten();
                    let (prepared_flow, mut prepared_evidence) = match prepared_pair {
                        Some((mut old_side, mut new_side)) => {
                            // Order selection reads one candidate state per side, so
                            // a side whose child could not build candidates prepares
                            // both flow sides in process instead.
                            let flow = match (old_side.flow.take(), new_side.flow.take()) {
                                (Some(old_flow), Some(new_flow)) => {
                                    Some(flow_cmd::FlowSides::cached(old_flow, new_flow))
                                }
                                _ => None,
                            };
                            (flow, Some((old_side, new_side)))
                        }
                        None => (None, None),
                    };
                    let overlap_collection = overlap_collection(
                        prepared_evidence.is_some(),
                        prepared_flow.is_some(),
                        collect_together,
                    );
                    let (flow, collected) = std::thread::scope(|scope| {
                        let collection = overlap_collection.then(|| {
                            let prepared_evidence = prepared_evidence.take();
                            let channels = &channels;
                            scope.spawn(move || match prepared_evidence {
                                Some((old_side, new_side)) => {
                                    prepared::finish_evidence(old_side, new_side, channels)
                                }
                                None => compare::collect_evidence(command, channels),
                            })
                        });
                        let flow = if channels.contains(&pdfdelta_core::document::Channel::Text) {
                            let prepared_flow = prepared_flow.map(|sides| {
                                flow_cmd::compare_prepared(
                                    sides,
                                    &flow_cmd::FlowComparisonOptions {
                                        limit_scale: cli.limit_scale,
                                        prepare_sides_parallel: !serial_sides,
                                        retain_sources: false,
                                        retain_source_glyphs: false,
                                        retain_input: false,
                                        old_password: None,
                                        new_password: None,
                                        old_font_identities: &old_fonts,
                                        new_font_identities: &new_fonts,
                                        cache: None,
                                    },
                                    flow_trace.as_mut(),
                                )
                            });
                            let result = match prepared_flow {
                                Some(result) => result,
                                None => flow_cmd::compare_flow(
                                    old,
                                    new,
                                    &flow_cmd::FlowComparisonOptions {
                                        limit_scale: cli.limit_scale,
                                        prepare_sides_parallel: !serial_sides,
                                        // The agent bundle cites exact glyph sources
                                        // and publishes the input bytes; the HTML
                                        // bundle publishes the bytes but reads
                                        // geometry from tokens. A full report needs
                                        // the glyph records themselves.
                                        retain_sources: cli.agent_review.is_some(),
                                        retain_source_glyphs: false,
                                        retain_input: cli.review.is_some()
                                            || cli.agent_review.is_some(),
                                        old_password: old_password.as_deref(),
                                        new_password: new_password.as_deref(),
                                        old_font_identities: &old_fonts,
                                        new_font_identities: &new_fonts,
                                        cache: cache.as_ref(),
                                    },
                                    flow_trace.as_mut(),
                                ),
                            };
                            match result {
                                Ok(flow) => Some(flow),
                                Err(error) => {
                                    if let Some(trace) = flow_trace.as_mut() {
                                        trace.finish(2, false, true);
                                        crate::flow_trace::write_atomically(
                                            cli.trace_json.as_deref().expect("trace exists"),
                                            trace,
                                        )?;
                                    }
                                    return Err(error);
                                }
                            }
                        } else {
                            None
                        };
                        let collected =
                            match collection {
                                Some(handle) => Some(handle.join().unwrap_or_else(|payload| {
                                    std::panic::resume_unwind(payload)
                                })?),
                                None => None,
                            };
                        Ok::<_, DiffError>((flow, collected))
                    })?;
                    drop(flow_span);
                    let channel_start = std::time::Instant::now();
                    let channel_count = channels.len();
                    // The flow trace is written here; the shared evidence
                    // path must not also emit a trace for the same path.
                    let mut flow_command = command;
                    flow_command.trace_path = None;
                    if preparation
                        .as_ref()
                        .is_some_and(flow_cmd::PreparationEstimate::needs_serial_collection)
                    {
                        allocator::release_free_memory();
                    }
                    // Missing candidates can defer collection without invalidating
                    // the native stores. Finish them after releasing flow memory.
                    let collected = match prepared_evidence {
                        Some((old_side, new_side)) => {
                            Some(prepared::finish_evidence(old_side, new_side, &channels)?)
                        }
                        None => collected,
                    };
                    let result = compare::compare_documents_with_evidence(
                        flow_command,
                        &evidence_compare::EvidenceOptions {
                            channels,
                            flow_text: flow.as_ref(),
                            agent_case_budget: cli.agent_case_budget,
                        },
                        collected,
                    );
                    if let Some(trace) = flow_trace.as_mut() {
                        match &result {
                            Ok((status, render_cpu, image_cpu)) => {
                                trace.record_render_cpu(
                                    crate::flow_trace::TraceSide::Old,
                                    &render_cpu.old,
                                );
                                trace.record_render_cpu(
                                    crate::flow_trace::TraceSide::New,
                                    &render_cpu.new,
                                );
                                trace.record_image_cpu(
                                    crate::flow_trace::TraceSide::Old,
                                    "document",
                                    &image_cpu.old,
                                );
                                trace.record_image_cpu(
                                    crate::flow_trace::TraceSide::New,
                                    "document",
                                    &image_cpu.new,
                                );
                                let render_pages =
                                    render_cpu.old.pages.saturating_add(render_cpu.new.pages);
                                let rendered_pages = render_cpu
                                    .old
                                    .rendered_pages
                                    .saturating_add(render_cpu.new.rendered_pages);
                                let failed_pages = render_cpu
                                    .old
                                    .failed_pages
                                    .saturating_add(render_cpu.new.failed_pages);
                                let cpu_micros = render_cpu
                                    .old
                                    .used_micros
                                    .saturating_add(render_cpu.new.used_micros);
                                let max_page_micros = render_cpu
                                    .old
                                    .max_page_micros()
                                    .max(render_cpu.new.max_page_micros());
                                trace.complete(
                                    "channel_comparison",
                                    None,
                                    [
                                        ("channels", channel_count),
                                        ("render_pages", render_pages),
                                        ("render_rendered_pages", rendered_pages),
                                        ("render_failed_pages", failed_pages),
                                        (
                                            "render_cpu_micros",
                                            usize::try_from(cpu_micros).unwrap_or(usize::MAX),
                                        ),
                                        (
                                            "render_page_cpu_max_micros",
                                            usize::try_from(max_page_micros).unwrap_or(usize::MAX),
                                        ),
                                    ],
                                    channel_start.elapsed(),
                                );
                                trace.complete(
                                    "report",
                                    None,
                                    [("json", usize::from(cli.json.is_some()))],
                                    std::time::Duration::ZERO,
                                );
                                trace.finish(*status, *status == 3, true);
                            }
                            Err(error) => {
                                trace.fail("channel_comparison", None, error);
                                trace.finish(2, false, true);
                            }
                        }
                        crate::flow_trace::write_atomically(
                            cli.trace_json.as_deref().expect("trace exists"),
                            trace,
                        )?;
                    }
                    result.map(|(status, _render_cpu, _image_cpu)| status)
                }
            })();
            match result {
                Ok(status) => ExitCode::from(status),
                Err(error) => {
                    report_fatal_error(&mut stderr, &error.to_string());
                    ExitCode::from(ExitStatus::ExecutionError.code())
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::overlap_collection;

    #[test]
    fn missing_prepared_flow_keeps_the_in_process_collection_gate() {
        assert!(overlap_collection(true, true, false));
        assert!(!overlap_collection(true, false, false));
        assert!(overlap_collection(true, false, true));
        assert!(!overlap_collection(false, false, false));
        assert!(overlap_collection(false, false, true));
    }
}
