//! Canonical object-level oracle dump for cross-language PDF parser ports.
//!
//! Loads one PDF through the exact lopdf configuration the comparison
//! pipeline uses and prints a deterministic serialization of every
//! materialized object, the trailer, and the reference-table size. A port
//! validates its object, xref, stream, and filter layers by byte-for-byte
//! comparison against this dump before extraction enters the picture.

use std::{fmt::Write as _, fs, path::Path};

use flate2::{Decompress, FlushDecompress, Status};
use lopdf::{Dictionary, Document, LoadOptions, Object, Stream};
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

fn strict_zlib_valid(input: &[u8], max_output: usize) -> bool {
    if input.len() < 2 {
        return false;
    }
    let (cmf, flg) = (input[0], input[1]);
    if cmf & 0x0f != 8 || cmf >> 4 > 7 || (u16::from(cmf) * 256 + u16::from(flg)) % 31 != 0 {
        return false;
    }
    let mut decoder = Decompress::new(true);
    let mut buffer = vec![0_u8; 64 * 1024];
    loop {
        let consumed_before = usize::try_from(decoder.total_in()).unwrap_or(input.len());
        if consumed_before > input.len() {
            return false;
        }
        let produced_before = decoder.total_out();
        let status = match decoder.decompress(
            &input[consumed_before..],
            &mut buffer,
            FlushDecompress::None,
        ) {
            Ok(status) => status,
            Err(_) => return false,
        };
        let consumed = usize::try_from(decoder.total_in()).unwrap_or(usize::MAX) - consumed_before;
        let produced = decoder.total_out() - produced_before;
        if decoder.total_out() > max_output as u64 {
            return false;
        }
        match status {
            Status::StreamEnd => return true,
            Status::Ok | Status::BufError => {
                if consumed == 0 && produced == 0 {
                    return false;
                }
            }
        }
    }
}

fn decode_intermediate_stage(stream: &Stream, filter: &[u8], input: &[u8]) -> Option<Vec<u8>> {
    let mut dictionary = Dictionary::new();
    dictionary.set("Filter", Object::Name(filter.to_vec()));
    if let Ok(parameters) = stream.dict.get(b"DecodeParms") {
        dictionary.set("DecodeParms", parameters.clone());
    }
    Stream::new(dictionary, input.to_vec())
        .decompressed_content()
        .ok()
}

fn validated_decode_oracle(stream: &Stream, max_output: usize) -> bool {
    let filters = match stream.dict.get(b"Filter") {
        Err(_) | Ok(Object::Null) => return true,
        Ok(_) => match stream.filters() {
            Ok(filters) => filters,
            Err(_) => return false,
        },
    };
    if !filters.iter().any(|filter| *filter == b"FlateDecode") {
        return true;
    }
    let mut decoded_prefix: Option<Vec<u8>> = None;
    for (index, filter) in filters.iter().enumerate() {
        let input = decoded_prefix
            .as_deref()
            .unwrap_or(stream.content.as_slice());
        if *filter == b"FlateDecode" && !strict_zlib_valid(input, max_output) {
            return false;
        }
        if !filters[index + 1..]
            .iter()
            .any(|later| *later == b"FlateDecode")
        {
            break;
        }
        decoded_prefix = match decode_intermediate_stage(stream, filter, input) {
            Some(decoded) => Some(decoded),
            None => return false,
        };
    }
    true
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
            let decoded_result =
                if validated_decode_oracle(stream, ParseLimits::default().max_decoded_stream_bytes)
                {
                    stream.decompressed_content()
                } else {
                    Err(lopdf::Error::InvalidStream(
                        "strict oracle validation failed".to_owned(),
                    ))
                };
            match decoded_result {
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
    dump_objects_with_password(input, None)
}

/// Writes the canonical object dump of one PDF, optionally using a password.
pub fn dump_objects_with_password(input: &Path, password: Option<&str>) -> Result<String> {
    let bytes = fs::read(input).map_err(|error| {
        BenchError::InvalidInput(format!("cannot read {}: {error}", input.display()))
    })?;
    let limits = ParseLimits::default();
    if bytes.len() > limits.max_input_bytes {
        return Err(BenchError::InvalidInput(
            "input exceeds parse limits".to_owned(),
        ));
    }
    let mut options = LoadOptions::with_max_decompressed_size(limits.max_decoded_stream_bytes);
    options.password = password.map(str::to_owned);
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
