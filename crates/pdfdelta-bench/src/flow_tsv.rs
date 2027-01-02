//! Token-stream TSV exchange format for cross-language diff harnesses.
//!
//! `dump` flattens one PDF into the comparison token stream exactly like the
//! flow engine does and writes one tab-separated line per token, so a
//! reimplementation of the diff engine can consume identical inputs without
//! linking the extraction stack. `diff` reads two dumps, runs
//! [`pdfdelta_diff::diff`], and prints a canonical script encoding that a
//! byte-for-byte comparison can validate against another implementation.
//!
//! Token texts never contain whitespace: mapped text is tokenized into
//! maximal alphanumeric runs and single punctuation characters, and unmapped
//! glyphs encode font hash and glyph id as hex and decimals. A tab-separated
//! row is therefore unambiguous without escaping.

use std::{fmt::Write as _, fs, path::Path, sync::Arc};

use pdfdelta_core::{
    model::{Document, Glyph, PageId, Rect, Vec2},
    pdf::{LopdfParser, ParseLimits},
    source::{ContentStreamGlyphExtractor, ExtractionLimits, ParserBackedGlyphSource},
};
use pdfdelta_diff::{Change, Token, diff, tokens};

use crate::{BenchError, Result};

/// First line of a token dump; versions the row layout.
pub const TOKENS_HEADER: &str = "#pdfdelta-tokens-v1";

/// First line of a canonical diff; versions the row layout.
pub const DIFF_HEADER: &str = "#pdfdelta-diff-v1";

/// Extracts the comparison document of one PDF with default limits.
fn extract_document(bytes: &[u8], password: Option<&str>) -> Result<Document<Glyph>> {
    let source = ParserBackedGlyphSource::new(LopdfParser, ContentStreamGlyphExtractor);
    let outcome = match password {
        Some(password) => source.extract_outcome_with_password(
            Arc::from(bytes),
            ParseLimits::default(),
            ExtractionLimits::default(),
            password,
        ),
        None => source.extract_outcome(
            Arc::from(bytes),
            ParseLimits::default(),
            ExtractionLimits::default(),
        ),
    }
    .map_err(|error| BenchError::core("tsv extraction", error))?;
    if !outcome.is_complete() {
        return Err(BenchError::InvalidInput(format!(
            "extraction is incomplete: {}",
            outcome
                .issues()
                .first()
                .map_or("unknown issue", |issue| issue.description())
        )));
    }
    Ok(outcome.document().clone())
}

/// Writes the token stream of one PDF in the exchange format.
pub fn dump_tokens(input: &Path) -> Result<String> {
    dump_tokens_with_password(input, None)
}

/// Writes the token stream of one PDF, optionally using a password.
pub fn dump_tokens_with_password(input: &Path, password: Option<&str>) -> Result<String> {
    let bytes = fs::read(input).map_err(|error| {
        BenchError::InvalidInput(format!("cannot read {}: {error}", input.display()))
    })?;
    let document = extract_document(&bytes, password)?;
    let stream = tokens(&document).map_err(|error| BenchError::core("tsv tokenization", error))?;
    let mut out = String::with_capacity(stream.tokens.len() * 24);
    out.push_str(TOKENS_HEADER);
    out.push('\n');
    for token in &stream.tokens {
        write_token(&mut out, token)?;
    }
    Ok(out)
}

fn write_token(out: &mut String, token: &Token) -> Result<()> {
    if token.text.contains('\t') || token.text.contains('\n') {
        return Err(BenchError::InvalidInput(format!(
            "token text cannot be represented in the exchange format: {:?}",
            token.text
        )));
    }
    out.push_str(&token.text);
    let _ = write!(
        out,
        "\t{}\t{}\t{}\t{}",
        token.page.0,
        token.block,
        u8::from(token.line_break_after),
        u8::from(token.page_break_after),
    );
    match token.bounds {
        Some(bounds) => {
            for coordinate in [bounds.min.x, bounds.min.y, bounds.max.x, bounds.max.y] {
                if !coordinate.is_finite() {
                    return Err(BenchError::InvalidInput(
                        "token bounds must be finite".to_owned(),
                    ));
                }
                let _ = write!(out, "\t{coordinate}");
            }
        }
        None => out.push_str("\t\t\t\t"),
    }
    out.push('\n');
    Ok(())
}

/// First line of a glyph dump; versions the row layout.
pub const GLYPHS_HEADER: &str = "#pdfdelta-glyphs-v1";

fn push_hex(out: &mut String, bytes: &[u8]) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
}

/// Writes the extracted glyph and vector-line inventory of one PDF.
///
/// This is the intermediate oracle for cross-language extraction ports: it
/// captures exactly the evidence the token pipeline consumes, before line or
/// block reconstruction. Text and raw codes are hex-encoded so rows stay
/// tab-separated even for whitespace or control scalars.
pub fn dump_glyphs(input: &Path) -> Result<String> {
    dump_glyphs_with_password(input, None)
}

/// Writes the extracted glyph and vector-line inventory of one PDF, optionally using a password.
pub fn dump_glyphs_with_password(input: &Path, password: Option<&str>) -> Result<String> {
    use pdfdelta_core::model::DecodedText;

    let bytes = fs::read(input).map_err(|error| {
        BenchError::InvalidInput(format!("cannot read {}: {error}", input.display()))
    })?;
    let document = extract_document(&bytes, password)?;
    let mut out = String::with_capacity(document.items().len() * 64);
    out.push_str(GLYPHS_HEADER);
    out.push('\n');
    for glyph in document.items() {
        out.push_str("glyph");
        let _ = write!(
            out,
            "\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            glyph.id.0,
            glyph.page.0,
            glyph.font_id.0,
            glyph.font_size,
            glyph.render_mode as u8,
            glyph.crop_status as u8,
            glyph.path_clip_status as u8,
            glyph.bbox.min.x,
            glyph.bbox.min.y,
            glyph.bbox.max.x,
            glyph.bbox.max.y,
            glyph.baseline.x,
            glyph.baseline.y,
            glyph.direction.x,
        );
        let _ = write!(out, "\t{}\t{}", glyph.direction.y, glyph.render_order);
        out.push('\t');
        push_hex(&mut out, &glyph.raw_code);
        out.push('\t');
        match &glyph.text {
            DecodedText::Mapped(text) => {
                out.push('M');
                push_hex(&mut out, text.as_bytes());
            }
            DecodedText::Unmapped {
                font_hash,
                glyph_id,
            } => {
                out.push('U');
                push_hex(&mut out, &font_hash.0);
                let _ = write!(out, "-{glyph_id}");
            }
        }
        out.push('\n');
    }
    for line in document.vector_lines() {
        let _ = writeln!(
            out,
            "vline\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            line.page.0,
            line.from.x,
            line.from.y,
            line.to.x,
            line.to.y,
            line.width,
            line.render_order
        );
    }
    Ok(out)
}

/// Parses one token dump back into tokens.
///
/// Presentation evidence that never influences the diff (`font_size`, `raw`,
/// `position`, `uncertain`, `normalization`) is not part of the exchange
/// format and is rebuilt as absent.
pub fn parse_tokens(text: &str) -> Result<Vec<Token>> {
    let mut lines = text.lines();
    if lines.next() != Some(TOKENS_HEADER) {
        return Err(BenchError::InvalidInput(
            "token dump is missing the v1 header".to_owned(),
        ));
    }
    let mut tokens = Vec::new();
    for (line_number, line) in lines.enumerate() {
        let fields = line.split('\t').collect::<Vec<_>>();
        if fields.len() != 9 {
            return Err(BenchError::InvalidInput(format!(
                "token line {} has {} fields, expected 9",
                line_number + 2,
                fields.len()
            )));
        }
        let parse_u64 = |field: &str| {
            field.parse::<u64>().map_err(|error| {
                BenchError::InvalidInput(format!("token line {}: {error}", line_number + 2))
            })
        };
        let parse_f64 = |field: &str| {
            field.parse::<f64>().map_err(|error| {
                BenchError::InvalidInput(format!("token line {}: {error}", line_number + 2))
            })
        };
        let page = u32::try_from(parse_u64(fields[1])?).map_err(|_| {
            BenchError::InvalidInput(format!(
                "token line {}: page id exceeds u32",
                line_number + 2
            ))
        })?;
        let block = usize::try_from(parse_u64(fields[2])?).map_err(|_| {
            BenchError::InvalidInput(format!(
                "token line {}: block index exceeds usize",
                line_number + 2
            ))
        })?;
        let bounds = if fields[5].is_empty() {
            if fields[6..].iter().any(|field| !field.is_empty()) {
                return Err(BenchError::InvalidInput(format!(
                    "token line {}: partial bounds",
                    line_number + 2
                )));
            }
            None
        } else {
            Some(Rect {
                min: Vec2 {
                    x: parse_f64(fields[5])?,
                    y: parse_f64(fields[6])?,
                },
                max: Vec2 {
                    x: parse_f64(fields[7])?,
                    y: parse_f64(fields[8])?,
                },
            })
        };
        tokens.push(Token {
            text: fields[0].into(),
            page: PageId(page),
            bounds,
            block,
            uncertain: false,
            line_break_after: parse_u64(fields[3])? != 0,
            font_size: None,
            raw: None,
            position: None,
            page_break_after: parse_u64(fields[4])? != 0,
            normalization: 0,
        });
    }
    Ok(tokens)
}

/// Reads one token dump file.
pub fn read_tokens(path: &Path) -> Result<Vec<Token>> {
    let text = fs::read_to_string(path).map_err(|error| {
        BenchError::InvalidInput(format!("cannot read {}: {error}", path.display()))
    })?;
    parse_tokens(&text)
}

/// Differs two token dumps and prints the canonical script encoding.
///
/// The diff engine verifies its own script before returning, so a printed
/// script is always a correct edit script; cross-implementation comparison
/// only has to compare bytes.
pub fn diff_tokens(old: &[Token], new: &[Token]) -> Result<String> {
    let diff = diff(old, new).map_err(|error| {
        BenchError::InvalidInput(format!("flow diff failed verification: {error}"))
    })?;
    Ok(render_diff(&diff))
}

/// Prints the canonical script encoding of a verified diff.
#[must_use]
pub fn render_diff(diff: &pdfdelta_diff::Diff) -> String {
    let mut out = String::new();
    out.push_str(DIFF_HEADER);
    out.push('\n');
    for change in &diff.changes {
        let (kind, old, new) = match change {
            Change::Delete { old } => ("delete", old.clone(), 0..0),
            Change::Insert { new } => ("insert", 0..0, new.clone()),
            Change::Replace { old, new } => ("replace", old.clone(), new.clone()),
            Change::Move { old, new } => ("move", old.clone(), new.clone()),
            Change::ReadingOrder { old, new } => ("reading-order", old.clone(), new.clone()),
            Change::LayoutOnly { old, new } => ("layout-only", old.clone(), new.clone()),
        };
        let _ = writeln!(
            out,
            "change\t{kind}\t{}\t{}\t{}\t{}",
            old.start, old.end, new.start, new.end
        );
    }
    let stats = diff.stats();
    let _ = writeln!(out, "stats\told_tokens\t{}", stats.old_tokens);
    let _ = writeln!(out, "stats\tnew_tokens\t{}", stats.new_tokens);
    let _ = writeln!(out, "stats\tequal_tokens\t{}", stats.equal_tokens);
    for (kind, kind_stats) in [
        ("delete", stats.delete),
        ("insert", stats.insert),
        ("replace", stats.replace),
        ("move", stats.moves),
        ("reading-order", stats.reading_order),
        ("layout-only", stats.layout_only),
    ] {
        let _ = writeln!(
            out,
            "stats\t{kind}\t{}\t{}\t{}",
            kind_stats.changes, kind_stats.old_tokens, kind_stats.new_tokens
        );
    }
    out
}
