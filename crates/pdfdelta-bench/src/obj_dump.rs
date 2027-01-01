//! Canonical object-level oracle dump for cross-language PDF parser ports.
//!
//! Loads one PDF through the exact lopdf configuration the comparison
//! pipeline uses and prints a deterministic serialization of every
//! materialized object, the trailer, and the reference-table size. A port
//! validates its object, xref, stream, and filter layers by byte-for-byte
//! comparison against this dump before extraction enters the picture.

use std::{fmt::Write as _, fs, path::Path};

use lopdf::{Document, LoadOptions, Object};
use pdfdelta_core::pdf::ParseLimits;
use sha2::{Digest, Sha256};

use crate::{BenchError, Result};

/// First line of an object dump; versions the row layout.
pub const OBJECTS_HEADER: &str = "#pdfdelta-objects-v1";

fn push_hex(out: &mut String, bytes: &[u8]) {
    for byte in bytes {
        write!(out, "{byte:02x}").expect("hex write");
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    push_hex(&mut out, &digest);
    out
}

/// Canonical serialization shared byte-for-byte with the Blood port.
fn serialize(object: &Object, depth: usize) -> String {
    if depth > 16 {
        return "deep".to_owned();
    }
    match object {
        Object::Null => "null".to_owned(),
        Object::Boolean(v) => v.to_string(),
        Object::Integer(v) => format!("i{v}"),
        Object::Real(v) => format!("f{:016x}", f64::from(*v).to_bits()),
        Object::Name(bytes) => {
            let mut out = "n".to_owned();
            push_hex(&mut out, bytes);
            out
        }
        Object::String(bytes, _format) => {
            let mut out = "s".to_owned();
            push_hex(&mut out, bytes);
            out
        }
        Object::Reference(id) => format!("r{}g{}", id.0, id.1),
        Object::Array(items) => {
            let mut out = "[".to_owned();
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&serialize(item, depth + 1));
            }
            out.push(']');
            out
        }
        Object::Dictionary(dict) => serialize_dict(dict, depth),
        Object::Stream(stream) => {
            let mut out = "t".to_owned();
            out.push_str(&serialize_dict(&stream.dict, depth + 1));
            write!(
                out,
                "raw{}:{}",
                stream.content.len(),
                sha256_hex(&stream.content)
            )
            .expect("stream write");
            match stream.decompressed_content() {
                Ok(decoded) => {
                    write!(out, "dec{}:{}", decoded.len(), sha256_hex(&decoded))
                        .expect("stream write");
                }
                Err(_) => out.push_str("decERR"),
            }
            out
        }
    }
}

fn serialize_dict(dict: &lopdf::Dictionary, depth: usize) -> String {
    let mut entries: Vec<(&Vec<u8>, &Object)> = dict.iter().collect();
    entries.sort_by(|a, b| a.0.as_slice().cmp(b.0.as_slice()));
    let mut out = "{".to_owned();
    for (index, (key, value)) in entries.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        push_hex(&mut out, key);
        out.push('=');
        out.push_str(&serialize(value, depth + 1));
    }
    out.push('}');
    out
}

/// Writes the canonical object dump of one PDF.
pub fn dump_objects(input: &Path) -> Result<String> {
    let bytes = fs::read(input).map_err(|error| {
        BenchError::InvalidInput(format!("cannot read {}: {error}", input.display()))
    })?;
    let limits = ParseLimits::default();
    if bytes.len() > limits.max_input_bytes {
        return Err(BenchError::InvalidInput(
            "input exceeds parse limits".to_owned(),
        ));
    }
    let options = LoadOptions::with_max_decompressed_size(limits.max_decoded_stream_bytes);
    let document = Document::load_mem_with_options(&bytes, options)
        .map_err(|error| BenchError::InvalidInput(format!("cannot load PDF: {error}")))?;

    let mut out = String::new();
    out.push_str(OBJECTS_HEADER);
    out.push('\n');
    writeln!(out, "max_id\t{}", document.max_id).expect("write");
    writeln!(out, "trailer\t{}", serialize_dict(&document.trailer, 0)).expect("write");
    let mut ids: Vec<lopdf::ObjectId> = document.objects.keys().copied().collect();
    ids.sort_unstable();
    for id in ids {
        let object = &document.objects[&id];
        writeln!(out, "obj\t{}\t{}\t{}", id.0, id.1, serialize(object, 0)).expect("write");
    }
    Ok(out)
}
