//! Opt-in stage timings for diagnosing slow comparisons.
//!
//! Set `PDFDELTA_TIMINGS=1` to trace how long each pipeline stage takes on
//! stderr. Timings are diagnostic only: they never change report content,
//! exit codes, or limits, and the cost when the variable is unset is one
//! environment lookup per process plus the elapsed-time bookkeeping of the
//! stages the caller records.

use std::{
    fmt,
    io::Write as _,
    sync::OnceLock,
    time::{Duration, Instant},
};

pub(crate) fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("PDFDELTA_TIMINGS").is_some_and(|value| value != "0"))
}

/// Records one stage's wall time and prints it when dropped.
pub(crate) struct Span {
    name: &'static str,
    detail: Option<String>,
    start: Instant,
}

impl Span {
    /// Adds an already formatted suffix to this span's line.
    pub(crate) fn with_detail(mut self, detail: impl FnOnce() -> String) -> Self {
        if enabled() {
            self.detail = Some(detail());
        }
        self
    }
}

impl Drop for Span {
    fn drop(&mut self) {
        if !enabled() {
            return;
        }
        let elapsed = self.start.elapsed();
        record(self.name, elapsed, self.detail.as_deref());
    }
}

fn record(name: &str, elapsed: Duration, detail: Option<&str>) {
    let millis = elapsed.as_secs_f64() * 1000.0;
    let memory = resident_kib().map_or_else(String::new, |(rss, peak)| {
        format!(
            " rss={:.0}MiB peak={:.0}MiB",
            rss as f64 / 1024.0,
            peak as f64 / 1024.0
        )
    });
    match detail {
        Some(detail) => emit(format_args!(
            "[timings] {name:<32} {millis:>10.1} ms{memory}  {detail}"
        )),
        None => emit(format_args!(
            "[timings] {name:<32} {millis:>10.1} ms{memory}"
        )),
    }
}

/// Writes one diagnostic line to stderr, ignoring write failures.
///
/// `eprintln!` panics when stderr cannot be written, and diagnostics must never
/// change a comparison's outcome or exit code.
fn emit(line: fmt::Arguments<'_>) {
    let _ = writeln!(std::io::stderr().lock(), "{line}");
}

/// Returns `(resident, peak resident)` KiB of this process on Linux.
///
/// Both values come from one read of `/proc/self/status`, which reports KiB
/// on every page size, unlike the page counts in `/proc/self/statm`.
#[cfg(target_os = "linux")]
fn resident_kib() -> Option<(u64, u64)> {
    parse_status_kib(&std::fs::read_to_string("/proc/self/status").ok()?)
}

/// Extracts `VmRSS` and `VmHWM` from `/proc/<pid>/status` text.
#[cfg(any(target_os = "linux", test))]
fn parse_status_kib(status: &str) -> Option<(u64, u64)> {
    let field = |name: &str| {
        status
            .lines()
            .find_map(|line| line.strip_prefix(name))
            .and_then(|value| value.split_whitespace().next())
            .and_then(|value| value.parse::<u64>().ok())
    };
    Some((field("VmRSS:")?, field("VmHWM:")?))
}

/// Other platforms have no portable resident-set probe.
#[cfg(not(target_os = "linux"))]
fn resident_kib() -> Option<(u64, u64)> {
    None
}

/// Prints one diagnostic note when stage timings are enabled.
pub(crate) fn note(name: &str, detail: &str) {
    if enabled() {
        emit(format_args!("[timings] {name:<32} {detail}"));
    }
}

/// Starts a stage timer; the stage is printed when the returned span drops.
pub(crate) fn span(name: &'static str) -> Span {
    Span {
        name,
        detail: None,
        start: Instant::now(),
    }
}

#[cfg(test)]
mod tests {
    use super::parse_status_kib;

    #[test]
    fn status_fields_are_read_in_kib() {
        let status = "Name:\tpdfdelta\nVmHWM:\t  524288 kB\nVmRSS:\t  262144 kB\n";
        assert_eq!(parse_status_kib(status), Some((262_144, 524_288)));
        assert_eq!(parse_status_kib("VmRSS:\t1 kB\n"), None);
    }
}
