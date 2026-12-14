use std::{collections::BTreeMap, io::Write as _, sync::Arc};

use proptest::prelude::*;

use lopdf::{
    Document, EncryptionState, EncryptionVersion, Object, Permissions, Stream, dictionary,
    xref::XrefType,
};
use pdfdelta_core::{
    Error, Result,
    pdf::{
        DecodedStream, LopdfParser, ObjectRef, PageRef, ParseLimits, ParsedPdf, PdfDict, PdfIssue,
        PdfIssueLocation, PdfObject, PdfParser, PdfVersion, RawStream, decode_text_string,
    },
    source::{
        ContentStreamGlyphExtractor, ExtractionIssueKind, ExtractionLimits, ExtractionScope,
        GlyphExtractor, ParserBackedGlyphSource,
    },
};

const CONTENT: &[u8] = b"BT /F1 12 Tf 72 720 Td (Project archive) Tj ET\n\
BT /F1 12 Tf 72 700 Td (Quarterly summary) Tj ET\n\
BT /F1 12 Tf 72 680 Td (Project archive) Tj ET\n\
BT /F1 12 Tf 72 660 Td (Quarterly summary) Tj ET\n\
BT /F1 12 Tf 72 640 Td (Project archive) Tj ET\n\
BT /F1 12 Tf 72 620 Td (Quarterly summary) Tj ET\n";

#[derive(Clone)]
struct FixtureIds {
    catalog: lopdf::ObjectId,
    content: lopdf::ObjectId,
    marker: lopdf::ObjectId,
    page: lopdf::ObjectId,
    kids: Vec<lopdf::ObjectId>,
    pages: lopdf::ObjectId,
    resources: lopdf::ObjectId,
}

fn limits() -> ParseLimits {
    ParseLimits {
        max_input_bytes: 1024 * 1024,
        max_objects: 100,
        max_recursion_depth: 16,
        max_decoded_stream_bytes: 1024 * 1024,
        max_total_object_stream_bytes: 4 * 1024 * 1024,
        max_pages: 10,
    }
}

fn fixture_document(page_count: usize) -> (Document, FixtureIds) {
    fixture_document_with(page_count, "initial", 1, CONTENT, true)
}

/// Parameterized variant of [`fixture_document`] for property-generated inputs.
/// The marker dictionary shape and page tree stay fixed so expectations can be
/// built directly from the generated values.
fn fixture_document_with(
    page_count: usize,
    marker_value: &str,
    revision: i64,
    content: &[u8],
    compressed: bool,
) -> (Document, FixtureIds) {
    assert!(page_count >= 1, "fixtures require at least one page");
    let mut document = Document::with_version("1.4");
    let pages = document.new_object_id();
    let font = document.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => "Helvetica",
    });
    let resources = document.add_object(dictionary! {
        "Font" => dictionary! { "F1" => font },
    });

    let mut content_stream = Stream::new(dictionary! {}, content.to_vec());
    if compressed {
        content_stream
            .compress()
            .expect("fixture content should compress");
    }
    let content = document.add_object(content_stream);
    let marker = document.add_object(dictionary! {
        "Kind" => "ArchiveEntry",
        "Value" => Object::string_literal(marker_value),
        "Details" => dictionary! { "Revision" => revision },
    });

    let mut kids = Vec::new();
    for _ in 0..page_count {
        kids.push(document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages,
            "Contents" => content,
        }));
    }
    document.objects.insert(
        pages,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => kids.iter().copied().map(Object::Reference).collect::<Vec<_>>(),
            "Count" => page_count as i64,
            "Resources" => resources,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        }),
    );
    let catalog = document.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages,
    });
    document.trailer.set("Root", catalog);

    (
        document,
        FixtureIds {
            catalog,
            content,
            marker,
            page: kids[0],
            kids,
            pages,
            resources,
        },
    )
}

fn classic_fixture(page_count: usize) -> (Vec<u8>, FixtureIds) {
    let (document, ids) = fixture_document(page_count);
    (serialize_classic(document), ids)
}

fn encrypted_fixture(user_password: &str) -> (Vec<u8>, FixtureIds) {
    encrypted_fixture_with(user_password, |_| {})
}

fn encrypted_fixture_with(
    user_password: &str,
    extend: impl FnOnce(&mut Document),
) -> (Vec<u8>, FixtureIds) {
    let (mut document, ids) = fixture_document(1);
    extend(&mut document);
    document.trailer.set(
        "ID",
        Object::Array(vec![
            Object::string_literal(vec![1_u8; 16]),
            Object::string_literal(vec![2_u8; 16]),
        ]),
    );
    let encryption = EncryptionState::try_from(EncryptionVersion::V1 {
        document: &document,
        owner_password: "owner",
        user_password,
        permissions: Permissions::all(),
    })
    .expect("fixture encryption state should build");
    document
        .encrypt(&encryption)
        .expect("fixture should encrypt");
    let mut bytes = Vec::new();
    document
        .save_to(&mut bytes)
        .expect("encrypted fixture should serialize");
    (bytes, ids)
}

fn serialize_classic(mut document: Document) -> Vec<u8> {
    document.reference_table.cross_reference_type = XrefType::CrossReferenceTable;
    let mut bytes = Vec::new();
    document
        .save_to(&mut bytes)
        .expect("classic fixture should serialize");
    bytes
}

fn parse(
    bytes: Vec<u8>,
    limits: ParseLimits,
) -> pdfdelta_core::Result<Box<dyn pdfdelta_core::pdf::ParsedPdf>> {
    LopdfParser.parse(Arc::from(bytes), limits)
}

fn handwritten_modern_fixture() -> Vec<u8> {
    handwritten_modern_fixture_with_stale(None, "initial")
}

fn handwritten_modern_fixture_with_stale(
    stale_value: Option<&str>,
    current_value: &str,
) -> Vec<u8> {
    let mut bytes = b"%PDF-1.5\n%\xFF\xFF\xFF\xFF\n".to_vec();
    let catalog = append_object(&mut bytes, 1, b"<< /Type /Catalog /Pages 2 0 R >>");
    let pages = append_object(
        &mut bytes,
        2,
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 /Resources << >> /MediaBox [0 0 612 792] >>",
    );
    let page = append_object(
        &mut bytes,
        3,
        b"<< /Type /Page /Parent 2 0 R /Contents 4 0 R >>",
    );
    let content = append_stream_object(&mut bytes, 4, b"<< /Length 6 >>", b"BT ET\n");
    let stale_object_stream = stale_value.map(|value| append_object_stream(&mut bytes, 6, value));
    let object_stream_id = if stale_object_stream.is_some() { 7 } else { 6 };
    let object_stream = append_object_stream(&mut bytes, object_stream_id, current_value);

    let xref_id = object_stream_id + 1;
    let xref_offset = bytes.len();
    let mut entries = vec![
        (0, 0, u16::MAX),
        (1, catalog, 0),
        (1, pages, 0),
        (1, page, 0),
        (1, content, 0),
        (2, object_stream_id as usize, 0),
    ];
    if let Some(stale_object_stream) = stale_object_stream {
        entries.push((1, stale_object_stream, 0));
    }
    entries.push((1, object_stream, 0));
    entries.push((1, xref_offset, 0));
    assert_eq!(entries.len(), xref_id as usize + 1);
    write!(
        bytes,
        "{xref_id} 0 obj\n<< /Type /XRef /Size {} /Root 1 0 R /W [1 4 2] /Index [0 {}] /Length {} >>\nstream\n",
        entries.len(),
        entries.len(),
        entries.len() * 7
    )
    .expect("xref stream header should serialize");
    for (kind, field_two, field_three) in entries {
        bytes.push(kind);
        bytes.extend_from_slice(
            &u32::try_from(field_two)
                .expect("fixture offset should fit in u32")
                .to_be_bytes(),
        );
        bytes.extend_from_slice(&field_three.to_be_bytes());
    }
    write!(
        bytes,
        "\nendstream\nendobj\nstartxref\n{xref_offset}\n%%EOF\n"
    )
    .expect("xref stream trailer should serialize");
    bytes
}

fn append_object_stream(bytes: &mut Vec<u8>, object_number: u32, value: &str) -> usize {
    let object_stream_content = format!(
        "5 0 << /Kind /ArchiveEntry /Value ({value}) /Padding ({}) >>",
        "a".repeat(256)
    );
    let mut stream = Stream::new(dictionary! {}, object_stream_content.into_bytes());
    stream
        .compress()
        .expect("object-stream fixture should compress");
    assert!(stream.dict.get(b"Filter").is_ok());
    let object_stream_dictionary = format!(
        "<< /Type /ObjStm /N 1 /First 4 /Filter /FlateDecode /Length {} >>",
        stream.content.len()
    );
    append_stream_object(
        bytes,
        object_number,
        object_stream_dictionary.as_bytes(),
        &stream.content,
    )
}

fn compressed_empty_object_stream(decoded_bytes: usize) -> Stream {
    let mut stream = Stream::new(
        dictionary! {
            "Type" => "ObjStm",
            "N" => 0,
            "First" => 0,
        },
        vec![b' '; decoded_bytes],
    );
    stream
        .compress()
        .expect("empty object-stream fixture should compress");
    assert!(stream.dict.get(b"Filter").is_ok());
    stream
}

fn handwritten_object_stream_budget_fixture(decoded_bytes: usize) -> Vec<u8> {
    let mut bytes = b"%PDF-1.5\n%\xFF\xFF\xFF\xFF\n".to_vec();
    let mut offsets = vec![
        append_object(&mut bytes, 1, b"<< /Type /Catalog /Pages 2 0 R >>"),
        append_object(
            &mut bytes,
            2,
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 /Resources << >> /MediaBox [0 0 612 792] >>",
        ),
        append_object(
            &mut bytes,
            3,
            b"<< /Type /Page /Parent 2 0 R /Contents 4 0 R >>",
        ),
        append_stream_object(&mut bytes, 4, b"<< /Length 6 >>", b"BT ET\n"),
    ];
    for object_number in 5..=6 {
        let stream = compressed_empty_object_stream(decoded_bytes);
        let dictionary = format!(
            "<< /Type /ObjStm /N 0 /First 0 /Filter /FlateDecode /Length {} >>",
            stream.content.len()
        );
        offsets.push(append_stream_object(
            &mut bytes,
            object_number,
            dictionary.as_bytes(),
            &stream.content,
        ));
    }

    let xref_offset = bytes.len();
    bytes.extend_from_slice(b"xref\n0 7\n0000000000 65535 f \n");
    for offset in offsets {
        writeln!(bytes, "{offset:010} 00000 n ").expect("xref entry should serialize");
    }
    write!(
        bytes,
        "trailer\n<< /Size 7 /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n"
    )
    .expect("xref trailer should serialize");
    bytes
}

fn malformed_xref_stream_fixture(field_width: i64, entry_count: i64) -> Vec<u8> {
    let mut bytes = b"%PDF-1.5\n".to_vec();
    let xref_offset = bytes.len();
    write!(
        bytes,
        "1 0 obj\n<< /Type /XRef /Size 2 /W [0 {field_width} 0] /Index [0 {entry_count}] /Length 0 >>\nstream\n\nendstream\nendobj\nstartxref\n{xref_offset}\n%%EOF\n"
    )
    .expect("malformed xref fixture should serialize");
    bytes
}

fn append_object(bytes: &mut Vec<u8>, object_number: u32, body: &[u8]) -> usize {
    let offset = bytes.len();
    writeln!(bytes, "{object_number} 0 obj").expect("object header should serialize");
    bytes.extend_from_slice(body);
    bytes.extend_from_slice(b"\nendobj\n");
    offset
}

fn append_stream_object(
    bytes: &mut Vec<u8>,
    object_number: u32,
    dictionary: &[u8],
    content: &[u8],
) -> usize {
    let offset = bytes.len();
    writeln!(bytes, "{object_number} 0 obj").expect("stream header should serialize");
    bytes.extend_from_slice(dictionary);
    bytes.extend_from_slice(b"\nstream\n");
    bytes.extend_from_slice(content);
    bytes.extend_from_slice(b"\nendstream\nendobj\n");
    offset
}

fn append_incremental_update(mut bytes: Vec<u8>, ids: &FixtureIds) -> Vec<u8> {
    let previous_xref = last_startxref(&bytes);
    bytes.push(b'\n');
    let object_offset = append_object(
        &mut bytes,
        ids.marker.0,
        b"<< /Kind /ArchiveEntry /Value (latest) >>",
    );
    let xref_offset = bytes.len();
    write!(
        bytes,
        "xref\n{} 1\n{object_offset:010} 00000 n \ntrailer\n<< /Size {} /Root {} 0 R /Prev {previous_xref} >>\nstartxref\n{xref_offset}\n%%EOF\n",
        ids.marker.0,
        ids.catalog.0 + 1,
        ids.catalog.0,
    )
    .expect("incremental revision should serialize");
    bytes
}

fn last_startxref(bytes: &[u8]) -> usize {
    let marker = b"startxref\n";
    let marker_offset = bytes
        .windows(marker.len())
        .rposition(|window| window == marker)
        .expect("fixture should contain startxref");
    let value = &bytes[marker_offset + marker.len()..];
    let digit_count = value
        .iter()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    std::str::from_utf8(&value[..digit_count])
        .expect("startxref should be ASCII")
        .parse()
        .expect("startxref should contain an offset")
}

#[test]
fn parses_classic_xref_and_preserves_stream_evidence_and_page_inheritance() {
    let (bytes, ids) = classic_fixture(1);
    assert!(bytes.windows(b"xref".len()).any(|window| window == b"xref"));

    let pdf = parse(bytes, limits()).expect("classic PDF should parse");
    assert_eq!(pdf.version(), PdfVersion { major: 1, minor: 4 });
    assert_eq!(
        pdf.pages().expect("page tree should resolve"),
        vec![pdfdelta_core::pdf::PageRef(object_ref(ids.page))]
    );

    let page = pdf
        .page_dict(pdfdelta_core::pdf::PageRef(object_ref(ids.page)))
        .expect("page dictionary should resolve");
    assert_eq!(
        page.get(b"Resources".as_slice()),
        Some(&PdfObject::Reference(object_ref(ids.resources)))
    );
    assert!(matches!(
        page.get(b"MediaBox".as_slice()),
        Some(PdfObject::Array(_))
    ));

    let raw = pdf
        .raw_stream(object_ref(ids.content))
        .expect("raw stream should be available");
    let decoded = pdf
        .decoded_stream(object_ref(ids.content))
        .expect("FlateDecode stream should decode");
    assert_ne!(raw.bytes, CONTENT);
    assert_eq!(decoded.bytes, CONTENT);
    assert_eq!(
        raw.dictionary.get(b"Filter".as_slice()),
        Some(&PdfObject::Name(b"FlateDecode".to_vec()))
    );

    let marker = pdf
        .resolve(object_ref(ids.marker))
        .expect("indirect object should resolve");
    assert!(matches!(marker, PdfObject::Dictionary(_)));
    assert!(matches!(
        pdf.trailer()
            .expect("trailer should convert")
            .get(b"Root".as_slice()),
        Some(PdfObject::Reference(_))
    ));
}

#[test]
fn shares_inherited_page_resources_without_changing_page_dict() {
    let (mut document, ids) = fixture_document(3);
    let page_ids = document
        .objects
        .get(&ids.pages)
        .expect("Pages root should exist")
        .as_dict()
        .expect("Pages root should be a dictionary")
        .get(b"Kids")
        .expect("Pages root should contain Kids")
        .as_array()
        .expect("Kids should be an array")
        .iter()
        .map(|object| object.as_reference().expect("Kid should be a reference"))
        .collect::<Vec<_>>();
    document
        .objects
        .get_mut(&ids.pages)
        .expect("Pages root should exist")
        .as_dict_mut()
        .expect("Pages root should be a dictionary")
        .set(
            "Resources",
            dictionary! { "Large" => vec![Object::Integer(7); 128] },
        );
    document
        .objects
        .get_mut(&page_ids[2])
        .expect("leaf page should exist")
        .as_dict_mut()
        .expect("leaf page should be a dictionary")
        .set("Resources", dictionary! { "Marker" => "Leaf" });

    let pdf = parse(serialize_classic(document), limits()).expect("fixture should parse");
    let pages = pdf.pages().expect("page tree should resolve");
    let first = pdf
        .page_snapshot(pages[0])
        .expect("first page snapshot should resolve");
    let second = pdf
        .page_snapshot(pages[1])
        .expect("second page snapshot should resolve");
    let leaf = pdf
        .page_snapshot(pages[2])
        .expect("leaf page snapshot should resolve");
    let first_resources = first.resources.as_ref().expect("resources should inherit");
    let second_resources = second.resources.as_ref().expect("resources should inherit");
    let leaf_resources = leaf
        .resources
        .as_ref()
        .expect("leaf resources should resolve");

    assert!(Arc::ptr_eq(first_resources, second_resources));
    assert!(!Arc::ptr_eq(first_resources, leaf_resources));
    assert!(!first.dictionary.contains_key(b"Resources".as_slice()));
    assert!(!second.dictionary.contains_key(b"Resources".as_slice()));
    assert!(!leaf.dictionary.contains_key(b"Resources".as_slice()));
    assert_eq!(
        pdf.page_dict(pages[0])
            .expect("page dictionary should resolve")
            .get(b"Resources".as_slice()),
        Some(first_resources.as_ref())
    );
    assert!(matches!(
        leaf_resources.as_ref(),
        PdfObject::Dictionary(dictionary)
            if dictionary.get(b"Marker".as_slice())
                == Some(&PdfObject::Name(b"Leaf".to_vec()))
    ));
}

#[test]
fn rejects_page_snapshots_outside_the_page_tree() {
    let (bytes, ids) = classic_fixture(1);
    let pdf = parse(bytes, limits()).expect("fixture should parse");

    assert!(matches!(
        pdf.page_snapshot(pdfdelta_core::pdf::PageRef(object_ref(ids.marker))),
        Err(Error::Backend(message)) if message.contains("page is not in the page tree")
    ));
}

#[test]
fn parses_xref_and_object_streams() {
    let bytes = handwritten_modern_fixture();
    assert!(
        bytes
            .windows(b"ObjStm".len())
            .any(|window| window == b"ObjStm")
    );
    assert!(
        bytes
            .windows(b"/XRef".len())
            .any(|window| window == b"/XRef")
    );

    let pdf = parse(bytes, limits()).expect("modern PDF should parse");
    assert_eq!(pdf.version(), PdfVersion { major: 1, minor: 5 });
    let marker = pdf
        .resolve(object_ref((5, 0)))
        .expect("object-stream entry should resolve");
    let PdfObject::Dictionary(marker) = marker else {
        panic!("marker should remain a dictionary");
    };
    assert_eq!(
        marker.get(b"Value".as_slice()),
        Some(&PdfObject::String(b"initial".to_vec()))
    );
    assert_eq!(
        pdf.decoded_stream(object_ref((4, 0)))
            .expect("modern content stream should decode")
            .bytes,
        b"BT ET\n"
    );

    let raw = pdf
        .raw_stream(object_ref((6, 0)))
        .expect("encoded object stream should remain available");
    assert_eq!(
        raw.dictionary.get(b"Filter".as_slice()),
        Some(&PdfObject::Name(b"FlateDecode".to_vec()))
    );
    let decoded = pdf
        .decoded_stream(object_ref((6, 0)))
        .expect("object stream should decode on demand");
    assert_ne!(raw.bytes, decoded.bytes);
}

#[test]
fn reports_the_terminal_reference_after_resolving_an_alias_chain() {
    let (mut document, _) = fixture_document(1);
    let terminal = document.add_object(dictionary! {
        "Kind" => "SharedResource",
    });
    let second_alias = document.add_object(Object::Reference(terminal));
    let first_alias = document.add_object(Object::Reference(second_alias));
    let pdf = parse(serialize_classic(document), limits()).expect("fixture should parse");

    assert_eq!(
        pdf.terminal_reference(object_ref(first_alias))
            .expect("terminal reference should resolve"),
        object_ref(terminal)
    );
    let resolved = pdf
        .resolve_with_terminal(object_ref(first_alias))
        .expect("alias chain should resolve");
    assert_eq!(resolved.reference, object_ref(terminal));
    assert!(matches!(resolved.object, PdfObject::Dictionary(_)));
}

#[test]
fn accepts_stale_and_current_object_streams_with_the_same_embedded_id() {
    let pdf = parse(
        handwritten_modern_fixture_with_stale(Some("stale"), "current"),
        limits(),
    )
    .expect("stale object-stream entries should not invalidate the current revision");
    let marker = pdf
        .resolve(object_ref((5, 0)))
        .expect("current object-stream entry should resolve");
    let PdfObject::Dictionary(marker) = marker else {
        panic!("marker should remain a dictionary");
    };
    assert_eq!(
        marker.get(b"Value".as_slice()),
        Some(&PdfObject::String(b"current".to_vec()))
    );
}

#[test]
fn resolves_the_latest_incremental_revision() {
    let (bytes, ids) = classic_fixture(1);
    let bytes = append_incremental_update(bytes, &ids);

    let pdf = parse(bytes, limits()).expect("incremental PDF should parse");
    let marker = pdf
        .resolve(object_ref(ids.marker))
        .expect("latest object should resolve");
    let PdfObject::Dictionary(marker) = marker else {
        panic!("marker should remain a dictionary");
    };
    assert_eq!(
        marker.get(b"Value".as_slice()),
        Some(&PdfObject::String(b"latest".to_vec()))
    );
}

#[test]
fn rejects_password_required_documents_as_unsupported() {
    let (bytes, _) = encrypted_fixture("user");

    let Err(error) = parse(bytes, limits()) else {
        panic!("password-required PDF should be unsupported");
    };
    assert!(matches!(error, Error::Unsupported(_)));
}

#[test]
fn accepts_a_configured_user_password_without_retaining_it() {
    let (bytes, ids) = encrypted_fixture("user");

    let pdf = LopdfParser
        .parse_with_password(Arc::from(bytes), limits(), "user")
        .expect("configured user password should decrypt the PDF");
    let marker = pdf
        .resolve(object_ref(ids.marker))
        .expect("decrypted marker should resolve");
    let PdfObject::Dictionary(marker) = marker else {
        panic!("marker should remain a dictionary");
    };
    assert_eq!(
        marker.get(b"Value".as_slice()),
        Some(&PdfObject::String(b"initial".to_vec()))
    );

    let (bytes, _) = encrypted_fixture("user");
    assert!(matches!(
        LopdfParser.parse_with_password(Arc::from(bytes), limits(), "wrong"),
        Err(Error::Unsupported(_))
    ));
}

#[test]
fn parser_backed_source_propagates_passwords_and_classifies_failures() -> Result<()> {
    let source = ParserBackedGlyphSource::new(LopdfParser, ContentStreamGlyphExtractor);

    let (bytes, _) = encrypted_fixture("user");
    let outcome = source.extract_outcome_with_password(
        Arc::from(bytes),
        limits(),
        ExtractionLimits::default(),
        "user",
    )?;
    assert!(outcome.is_complete());
    assert!(!outcome.document().items().is_empty());
    assert!(outcome.document().items().iter().any(|glyph| {
        matches!(&glyph.text, pdfdelta_core::model::DecodedText::Mapped(text) if text == "P")
    }));

    let (bytes, _) = encrypted_fixture("user");
    let outcome = source.extract_outcome_with_password(
        Arc::from(bytes),
        limits(),
        ExtractionLimits::default(),
        "wrong",
    )?;
    assert!(!outcome.is_complete());
    assert!(outcome.document().items().is_empty());
    assert_eq!(outcome.issues().len(), 1);
    assert_eq!(outcome.issues()[0].kind(), ExtractionIssueKind::Unsupported);
    assert!(outcome.issues()[0].description().contains("password"));
    Ok(())
}

#[test]
fn accepts_documents_decrypted_with_an_empty_user_password() {
    let (bytes, ids) = encrypted_fixture("");

    let pdf = parse(bytes, limits()).expect("empty-password PDF should be decrypted");
    let marker = pdf
        .resolve(object_ref(ids.marker))
        .expect("decrypted marker should resolve");
    let PdfObject::Dictionary(marker) = marker else {
        panic!("marker should remain a dictionary");
    };
    assert_eq!(
        marker.get(b"Value".as_slice()),
        Some(&PdfObject::String(b"initial".to_vec()))
    );
}

#[test]
fn enforces_input_object_page_and_decode_limits() {
    let (bytes, ids) = classic_fixture(2);

    let mut constrained = limits();
    constrained.max_input_bytes = bytes.len() - 1;
    assert!(matches!(
        parse(bytes.clone(), constrained),
        Err(Error::LimitExceeded {
            resource: "PDF input bytes",
            ..
        })
    ));

    constrained = limits();
    constrained.max_objects = 1;
    assert!(matches!(
        parse(bytes.clone(), constrained),
        Err(Error::LimitExceeded {
            resource: "PDF object count",
            ..
        })
    ));

    constrained = limits();
    constrained.max_pages = 1;
    assert!(matches!(
        parse(bytes.clone(), constrained),
        Err(Error::LimitExceeded {
            resource: "PDF page count",
            ..
        })
    ));

    constrained = limits();
    constrained.max_decoded_stream_bytes = CONTENT.len() - 1;
    let pdf = parse(bytes, constrained).expect("content decoding should remain lazy");
    assert!(matches!(
        pdf.decoded_stream(object_ref(ids.content)),
        Err(Error::LimitExceeded {
            resource: "PDF decoded stream bytes",
            ..
        })
    ));
}

#[test]
fn rejects_invalid_zero_limits() {
    let (bytes, _) = classic_fixture(1);
    let mut constrained = limits();
    constrained.max_recursion_depth = 0;

    assert!(matches!(
        parse(bytes, constrained),
        Err(Error::InvalidConfiguration(_))
    ));
}

#[test]
fn applies_a_higher_catalog_version() {
    let (mut document, ids) = fixture_document(1);
    document
        .objects
        .get_mut(&ids.catalog)
        .expect("catalog should exist")
        .as_dict_mut()
        .expect("catalog should be a dictionary")
        .set("Version", "1.7");

    let pdf = parse(serialize_classic(document), limits()).expect("fixture should parse");
    assert_eq!(pdf.version(), PdfVersion { major: 1, minor: 7 });
}

#[test]
fn recovers_valid_page_tree_branches_and_reports_inconsistent_parents() {
    let (mut document, ids) = fixture_document(2);
    let invalid_page = document
        .objects
        .get(&ids.pages)
        .expect("Pages root should exist")
        .as_dict()
        .expect("Pages root should be a dictionary")
        .get(b"Kids")
        .expect("Pages root should contain Kids")
        .as_array()
        .expect("Kids should be an array")[1]
        .as_reference()
        .expect("Kid should be a reference");
    let unrelated_pages = document.add_object(dictionary! {
        "Type" => "Pages",
        "Kids" => Vec::<Object>::new(),
        "Count" => 0,
        "Resources" => dictionary! {},
        "MediaBox" => vec![0.into(), 0.into(), 300.into(), 300.into()],
    });
    document
        .objects
        .get_mut(&invalid_page)
        .expect("page should exist")
        .as_dict_mut()
        .expect("page should be a dictionary")
        .set("Parent", unrelated_pages);

    let pdf = parse(serialize_classic(document), limits())
        .expect("invalid page branch should produce a partial parsed PDF");
    assert_eq!(
        pdf.pages().expect("pages should remain available"),
        vec![pdfdelta_core::pdf::PageRef(object_ref(ids.page))]
    );
    assert!(
        pdf.issues()
            .iter()
            .any(|issue| issue.description().contains("inconsistent Parent"))
    );
    assert_eq!(pdf.issues().len(), 1);
    assert_eq!(
        pdf.issues()[0].location(),
        PdfIssueLocation::PageTreeGap { retained_before: 1 }
    );
}

#[test]
fn recovers_valid_branches_when_a_page_tree_child_is_unresolvable() {
    let (mut document, ids) = fixture_document(2);
    let second_page = document
        .objects
        .get(&ids.pages)
        .expect("Pages root should exist")
        .as_dict()
        .expect("Pages root should be a dictionary")
        .get(b"Kids")
        .expect("Pages root should contain Kids")
        .as_array()
        .expect("Kids should be an array")[1]
        .as_reference()
        .expect("Kid should be a reference");
    document.objects.remove(&second_page);

    let pdf = parse(serialize_classic(document), limits())
        .expect("a missing page branch should produce a partial parsed PDF");
    assert_eq!(
        pdf.pages().expect("pages should remain available"),
        vec![pdfdelta_core::pdf::PageRef(object_ref(ids.page))]
    );
    assert!(
        pdf.issues()
            .iter()
            .any(|issue| issue.description().contains("could not be resolved"))
    );
}

#[test]
fn skips_page_tree_nodes_with_an_unexpected_type() {
    let (mut document, ids) = fixture_document(2);
    let invalid_page = document
        .objects
        .get(&ids.pages)
        .expect("Pages root should exist")
        .as_dict()
        .expect("Pages root should be a dictionary")
        .get(b"Kids")
        .expect("Pages root should contain Kids")
        .as_array()
        .expect("Kids should be an array")[1]
        .as_reference()
        .expect("Kid should be a reference");
    document
        .objects
        .get_mut(&invalid_page)
        .expect("page should exist")
        .as_dict_mut()
        .expect("page should be a dictionary")
        .set("Type", "XYZ");

    let pdf = parse(serialize_classic(document), limits())
        .expect("an unexpected node type should produce a partial parsed PDF");
    assert_eq!(
        pdf.pages().expect("pages should remain available"),
        vec![pdfdelta_core::pdf::PageRef(object_ref(ids.page))]
    );
    assert!(
        pdf.issues()
            .iter()
            .any(|issue| issue.description().contains("unexpected node type"))
    );
}

#[test]
fn bounds_page_tree_width_before_queueing_all_kids() {
    let (mut document, ids) = fixture_document(1);
    document
        .objects
        .get_mut(&ids.pages)
        .expect("Pages root should exist")
        .as_dict_mut()
        .expect("Pages root should be a dictionary")
        .set("Kids", vec![Object::Reference(ids.page); 200]);
    let mut constrained = limits();
    constrained.max_objects = 1_000;
    constrained.max_pages = 1;

    assert!(matches!(
        parse(serialize_classic(document), constrained),
        Err(Error::LimitExceeded {
            resource: "PDF page tree node count",
            ..
        })
    ));
}

#[test]
fn bounds_retained_objects_to_the_configured_limit() {
    let mut constrained = limits();
    constrained.max_objects = 5;

    assert!(matches!(
        parse(handwritten_modern_fixture(), constrained),
        Err(Error::LimitExceeded {
            resource: "PDF object count",
            limit: 5,
        })
    ));
}

#[test]
fn bounds_aggregate_object_stream_decoding() {
    let bytes = handwritten_object_stream_budget_fixture(256);
    let mut constrained = limits();
    constrained.max_decoded_stream_bytes = 300;
    constrained.max_total_object_stream_bytes = 400;

    match parse(bytes, constrained) {
        Err(Error::LimitExceeded {
            resource: "PDF decoded object stream bytes",
            limit: 400,
        }) => {}
        Err(other) => panic!("expected aggregate object-stream limit, got {other:?}"),
        Ok(_) => panic!("aggregate object-stream limit should reject the PDF"),
    }
}

/// An encrypted fixture carrying the given object streams.
///
/// The library's writer drops objects typed `ObjStm`, so they are written
/// under a same-length placeholder type and renamed in the saved bytes;
/// encryption leaves dictionary names in the clear.
fn encrypted_object_stream_fixture(streams: Vec<Stream>) -> Vec<u8> {
    let (bytes, _) = encrypted_fixture_with("", |document| {
        document.reference_table.cross_reference_type = XrefType::CrossReferenceTable;
        for mut stream in streams {
            stream.dict.set("Type", Object::Name(b"ObjStX".to_vec()));
            document.add_object(stream);
        }
    });
    let mut renamed = 0;
    let mut bytes = bytes;
    for index in 0..bytes.len().saturating_sub(6) {
        if &bytes[index..index + 7] == b"/ObjStX" {
            bytes[index + 6] = b'm';
            renamed += 1;
        }
    }
    assert!(renamed > 0, "fixture must contain the object streams");
    bytes
}

#[test]
fn encrypted_inputs_are_held_to_the_load_time_limits() {
    // The library skips the load filter for encrypted inputs, so every
    // load-time budget must still apply after decryption.
    let bytes = encrypted_object_stream_fixture(vec![
        compressed_empty_object_stream(256),
        compressed_empty_object_stream(256),
    ]);
    let mut constrained = limits();
    constrained.max_decoded_stream_bytes = 300;
    constrained.max_total_object_stream_bytes = 400;
    match parse(bytes.clone(), constrained) {
        Err(Error::LimitExceeded {
            resource: "PDF decoded object stream bytes",
            limit: 400,
        }) => {}
        Err(other) => panic!("expected aggregate object-stream limit, got {other:?}"),
        Ok(_) => panic!("an encrypted PDF must not bypass the object-stream budget"),
    }
    parse(bytes, limits()).expect("the same PDF fits the default fixture limits");

    let mut truncated = compressed_empty_object_stream(4096);
    truncated.content.truncate(truncated.content.len() / 2);
    let bytes = encrypted_object_stream_fixture(vec![truncated]);
    assert!(
        matches!(parse(bytes, limits()), Err(Error::Unresolved(_))),
        "a truncated encrypted object stream must be rejected"
    );
}

#[test]
fn rejects_an_object_stream_that_underreports_its_index_entries() {
    let mut bytes = handwritten_modern_fixture();
    let marker = b"/N 1 /First";
    let marker_offset = bytes
        .windows(marker.len())
        .position(|window| window == marker)
        .expect("fixture should declare one object-stream entry");
    bytes[marker_offset + 3] = b'0';

    assert!(matches!(
        parse(bytes, limits()),
        Err(Error::Backend(message)) if message.contains("N declares 0 entries")
    ));
}

#[test]
fn accepts_object_stream_indexes_annotated_with_comments() {
    // QDF-style writers append a `%`-to-EOL comment to the object-stream index
    // whose token count is arbitrary. Validation strips comments before pairing
    // tokens so the comment cannot shift or fabricate entries.
    let mut bytes = b"%PDF-1.5\n%\xFF\xFF\xFF\xFF\n".to_vec();
    let catalog = append_object(&mut bytes, 1, b"<< /Type /Catalog /Pages 2 0 R >>");
    let pages = append_object(&mut bytes, 2, b"<< /Type /Pages /Kids [] /Count 0 >>");
    let index = b"8 0 9 20 %% Object stream: object 8, index 0; original object ID: 12 0\n";
    let body = b"<< /Value (alpha) >><< /Value (beta) >>";
    let object_stream_dictionary = format!(
        "<< /Type /ObjStm /N 2 /First {} /Length {} >>",
        index.len(),
        index.len() + body.len()
    );
    let object_stream = append_stream_object(
        &mut bytes,
        3,
        object_stream_dictionary.as_bytes(),
        &[index.as_slice(), body.as_slice()].concat(),
    );

    let xref_offset = bytes.len();
    write!(
        bytes,
        "4 0 obj\n<< /Type /XRef /Size 10 /Root 1 0 R /W [1 4 2] /Index [0 4 8 2] /Length {} >>\nstream\n",
        6 * 7
    )
    .expect("xref stream header should serialize");
    let entries = [
        (0_u8, 0_usize, u16::MAX),
        (1, catalog, 0),
        (1, pages, 0),
        (1, object_stream, 0),
        (2, 3, 0),
        (2, 3, 1),
    ];
    for (kind, field_two, field_three) in entries {
        bytes.push(kind);
        bytes.extend_from_slice(
            &u32::try_from(field_two)
                .expect("fixture offset should fit in u32")
                .to_be_bytes(),
        );
        bytes.extend_from_slice(&field_three.to_be_bytes());
    }
    write!(
        bytes,
        "\nendstream\nendobj\nstartxref\n{xref_offset}\n%%EOF\n"
    )
    .expect("xref stream trailer should serialize");

    let pdf = parse(bytes, limits()).expect("commented object-stream index should parse");

    for (embedded, value) in [(8_u32, "alpha"), (9, "beta")] {
        let resolved = pdf
            .resolve(object_ref((embedded, 0)))
            .unwrap_or_else(|error| panic!("embedded object {embedded} should resolve: {error}"));
        let PdfObject::Dictionary(dict) = resolved else {
            panic!("embedded object {embedded} should be a dictionary");
        };
        assert_eq!(
            dict.get(b"Value".as_slice()),
            Some(&PdfObject::String(value.as_bytes().to_vec()))
        );
    }
}

/// A one-page xref-stream document whose object stream declares
/// `{declared_entries}` entries over `index`, followed by `body`.
fn handwritten_object_stream_fixture(
    index: &[u8],
    declared_entries: usize,
    body: &[u8],
) -> Vec<u8> {
    let mut bytes = b"%PDF-1.5\n%\xFF\xFF\xFF\xFF\n".to_vec();
    let catalog = append_object(&mut bytes, 1, b"<< /Type /Catalog /Pages 2 0 R >>");
    let pages = append_object(&mut bytes, 2, b"<< /Type /Pages /Kids [] /Count 0 >>");
    let object_stream_dictionary = format!(
        "<< /Type /ObjStm /N {declared_entries} /First {} /Length {} >>",
        index.len(),
        index.len() + body.len()
    );
    let object_stream = append_stream_object(
        &mut bytes,
        3,
        object_stream_dictionary.as_bytes(),
        &[index, body].concat(),
    );

    let xref_offset = bytes.len();
    write!(
        bytes,
        "4 0 obj\n<< /Type /XRef /Size 10 /Root 1 0 R /W [1 4 2] /Index [0 4 8 2] /Length {} >>\nstream\n",
        6 * 7
    )
    .expect("xref stream header should serialize");
    let entries = [
        (0_u8, 0_usize, u16::MAX),
        (1, catalog, 0),
        (1, pages, 0),
        (1, object_stream, 0),
        (2, 3, 0),
        (2, 3, 1),
    ];
    for (kind, field_two, field_three) in entries {
        bytes.push(kind);
        bytes.extend_from_slice(
            &u32::try_from(field_two)
                .expect("fixture offset should fit in u32")
                .to_be_bytes(),
        );
        bytes.extend_from_slice(&field_three.to_be_bytes());
    }
    write!(
        bytes,
        "\nendstream\nendobj\nstartxref\n{xref_offset}\n%%EOF\n"
    )
    .expect("xref stream trailer should serialize");
    bytes
}

#[test]
fn rejects_repeated_object_stream_entry_numbers() {
    let bytes = handwritten_object_stream_fixture(
        b"8 0 8 20\n",
        2,
        b"<< /Value (alpha) >><< /Value (beta) >>",
    );

    assert!(matches!(
        parse(bytes, limits()),
        Err(Error::Backend(message)) if message.contains("repeated embedded object number")
    ));
}

#[test]
fn bounds_declared_xref_entries_to_the_configured_limit() {
    // Six declared cross-reference entries exceed the object budget even though
    // they point past EOF and resolve to no objects at all.
    let mut constrained = limits();
    constrained.max_objects = 5;

    let mut bytes = b"%PDF-1.4\n".to_vec();
    append_object(&mut bytes, 1, b"<< /Type /Catalog /Pages 2 0 R >>");
    let xref_offset = bytes.len();
    bytes.extend_from_slice(b"xref\n0 6\n");
    for _ in 0..6 {
        bytes.extend_from_slice(b"0000999999 00000 n \n");
    }
    write!(
        bytes,
        "trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n"
    )
    .expect("classic trailer should serialize");

    assert!(matches!(
        parse(bytes, constrained),
        Err(Error::LimitExceeded {
            resource: "PDF cross-reference entries",
            limit: 5,
        })
    ));
}

#[test]
fn rejects_oversized_and_zero_width_xref_stream_records() {
    for bytes in [
        malformed_xref_stream_fixture(i64::MAX, 1),
        malformed_xref_stream_fixture(0, i64::MAX),
    ] {
        assert!(matches!(parse(bytes, limits()), Err(Error::Backend(_))));
    }
}

#[test]
fn rejects_a_page_count_that_cannot_fit_the_configured_limit() {
    let (mut document, ids) = fixture_document(1);
    document
        .objects
        .get_mut(&ids.pages)
        .expect("Pages root should exist")
        .as_dict_mut()
        .expect("Pages root should be a dictionary")
        .set("Count", i64::MAX);

    assert!(matches!(
        parse(serialize_classic(document), limits()),
        Err(Error::LimitExceeded {
            resource: "PDF page count",
            ..
        })
    ));
}

#[test]
fn enforces_neutral_object_nesting_limit() {
    let (bytes, ids) = classic_fixture(1);
    let mut constrained = limits();
    constrained.max_recursion_depth = 1;

    let pdf = parse(bytes, constrained).expect("shallow page tree should parse");
    assert!(matches!(
        pdf.resolve(object_ref(ids.marker)),
        Err(Error::LimitExceeded {
            resource: "PDF object nesting depth",
            ..
        })
    ));
}

#[test]
fn classifies_unknown_stream_filters_as_unsupported() {
    let (mut document, ids) = fixture_document(1);
    document.reference_table.cross_reference_type = XrefType::CrossReferenceTable;
    document.objects.insert(
        ids.content,
        Object::Stream(Stream::new(
            dictionary! { "Filter" => "ArchiveDecode" },
            b"encoded archive content".to_vec(),
        )),
    );
    let mut bytes = Vec::new();
    document
        .save_to(&mut bytes)
        .expect("unknown-filter fixture should serialize");

    let pdf = parse(bytes, limits()).expect("unknown content filter should decode lazily");
    assert!(matches!(
        pdf.decoded_stream(object_ref(ids.content)),
        Err(Error::Unsupported(_))
    ));
}

#[test]
fn degraded_page_tree_branches_stay_unresolved_through_extraction() {
    let (mut document, ids) = fixture_document(2);
    let second_page = document
        .objects
        .get(&ids.pages)
        .expect("Pages root should exist")
        .as_dict()
        .expect("Pages root should be a dictionary")
        .get(b"Kids")
        .expect("Pages root should contain Kids")
        .as_array()
        .expect("Kids should be an array")[1]
        .as_reference()
        .expect("Kid should be a reference");
    document.objects.remove(&second_page);

    let pdf = parse(serialize_classic(document), limits())
        .expect("a missing page branch should produce a partial parsed PDF");
    let outcome = ContentStreamGlyphExtractor
        .extract_outcome(pdf.as_ref(), ExtractionLimits::default())
        .expect("degraded page tree issues should become a partial outcome");

    assert!(!outcome.issues().is_empty());
    assert!(
        outcome
            .issues()
            .iter()
            .all(|issue| issue.kind() == ExtractionIssueKind::Unresolved
                && issue.scope() == ExtractionScope::PageGap { retained_before: 1 },)
    );
    // The surviving branch still yields glyph evidence.
    assert!(!outcome.document().items().is_empty());
}

#[test]
fn localizes_flat_page_tree_failures_in_tree_order() {
    for (broken_index, expected_boundary) in [(0, 0), (1, 1), (2, 2)] {
        let (mut document, ids) = fixture_document(3);
        document.objects.remove(&ids.kids[broken_index]);

        let pdf = parse(serialize_classic(document), limits())
            .expect("a broken flat branch should preserve valid siblings");

        assert_eq!(
            pdf.pages().expect("surviving pages should resolve").len(),
            2
        );
        assert_eq!(pdf.issues().len(), 1);
        assert_eq!(
            pdf.issues()[0].location(),
            PdfIssueLocation::PageTreeGap {
                retained_before: expected_boundary
            }
        );
    }
}

#[test]
fn defers_non_reference_children_until_their_tree_position() {
    let (mut document, ids) = fixture_document(2);
    let kids = document
        .objects
        .get_mut(&ids.pages)
        .expect("Pages root should exist")
        .as_dict_mut()
        .expect("Pages root should be a dictionary")
        .get_mut(b"Kids")
        .expect("Pages root should contain Kids")
        .as_array_mut()
        .expect("Kids should be an array");
    kids.insert(1, Object::Integer(7));
    document
        .objects
        .get_mut(&ids.pages)
        .expect("Pages root should exist")
        .as_dict_mut()
        .expect("Pages root should be a dictionary")
        .set("Count", 3);

    let pdf = parse(serialize_classic(document), limits())
        .expect("a non-reference child should preserve valid siblings");

    assert_eq!(pdf.issues().len(), 1);
    assert_eq!(
        pdf.issues()[0].location(),
        PdfIssueLocation::PageTreeGap { retained_before: 1 }
    );
}

#[test]
fn keeps_unexplained_root_count_mismatch_document_scoped() {
    for declared_count in [1, 3] {
        let (mut document, ids) = fixture_document(2);
        document
            .objects
            .get_mut(&ids.pages)
            .expect("Pages root should exist")
            .as_dict_mut()
            .expect("Pages root should be a dictionary")
            .set("Count", declared_count);

        let pdf = parse(serialize_classic(document), limits())
            .expect("a count mismatch should remain a parsed issue");

        assert_eq!(pdf.issues().len(), 1);
        assert_eq!(pdf.issues()[0].location(), PdfIssueLocation::Document);
    }
}

#[test]
fn malformed_subtree_count_does_not_localize_a_root_count_shortfall() {
    let (mut document, ids) = fixture_document(1);
    let subtree = document.new_object_id();
    let child = document.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => subtree,
        "Contents" => ids.content,
    });
    document.objects.insert(
        subtree,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Parent" => ids.pages,
            "Kids" => vec![Object::Reference(child)],
            "Count" => Object::Name(b"malformed".to_vec()),
        }),
    );
    let pages_root = document
        .objects
        .get_mut(&ids.pages)
        .expect("Pages root should exist")
        .as_dict_mut()
        .expect("Pages root should be a dictionary");
    pages_root
        .get_mut(b"Kids")
        .expect("Pages root should contain Kids")
        .as_array_mut()
        .expect("Kids should be an array")
        .push(Object::Reference(subtree));
    pages_root.set("Count", 3);

    let pdf = parse(serialize_classic(document), limits())
        .expect("malformed subtree metadata should retain recoverable children");
    assert_eq!(
        pdf.pages()
            .expect("both children should be recovered")
            .len(),
        2
    );
    assert_eq!(pdf.issues().len(), 2);
    assert!(pdf.issues().iter().all(|issue| {
        issue.location() == PdfIssueLocation::Document && !issue.description().trim().is_empty()
    }));
    assert!(
        pdf.issues()
            .iter()
            .any(|issue| issue.description().contains("reading page tree Count"))
    );
    assert!(pdf.issues().iter().any(|issue| {
        issue
            .description()
            .contains("root declares 3 pages but only 2 valid pages were recovered")
    }));

    let outcome = ContentStreamGlyphExtractor
        .extract_outcome(pdf.as_ref(), ExtractionLimits::default())
        .expect("document-scoped parser issues should survive extraction");
    assert!(
        outcome
            .issues()
            .iter()
            .all(|issue| issue.scope() == ExtractionScope::Document)
    );
    assert!(!outcome.document().items().is_empty());
}

struct UnsupportedIssuePdf {
    issues: Vec<PdfIssue>,
}

impl ParsedPdf for UnsupportedIssuePdf {
    fn version(&self) -> PdfVersion {
        PdfVersion { major: 1, minor: 4 }
    }

    fn trailer(&self) -> pdfdelta_core::Result<PdfDict> {
        Ok(BTreeMap::new())
    }

    fn resolve(&self, _reference: ObjectRef) -> pdfdelta_core::Result<PdfObject> {
        Ok(PdfObject::Null)
    }

    fn pages(&self) -> pdfdelta_core::Result<Vec<PageRef>> {
        Ok(Vec::new())
    }

    fn page_dict(&self, _page: PageRef) -> pdfdelta_core::Result<PdfDict> {
        Ok(BTreeMap::new())
    }

    fn raw_stream(&self, _reference: ObjectRef) -> pdfdelta_core::Result<RawStream> {
        Ok(RawStream {
            dictionary: BTreeMap::new(),
            bytes: Vec::new(),
        })
    }

    fn decoded_stream(&self, _reference: ObjectRef) -> pdfdelta_core::Result<DecodedStream> {
        Ok(DecodedStream {
            dictionary: BTreeMap::new(),
            bytes: Vec::new(),
        })
    }

    fn issues(&self) -> &[PdfIssue] {
        &self.issues
    }
}

#[test]
fn preserves_the_unsupported_taxonomy_of_degraded_document_issues() {
    let pdf = UnsupportedIssuePdf {
        issues: vec![
            PdfIssue::unsupported(
                "walking page tree: skipping object 9 0: branch requires unsupported features",
            )
            .expect("issue description should be valid"),
        ],
    };

    let outcome = ContentStreamGlyphExtractor
        .extract_outcome(&pdf, ExtractionLimits::default())
        .expect("document-scoped unsupported issues should become a partial outcome");
    assert_eq!(outcome.issues().len(), 1);
    assert_eq!(outcome.issues()[0].kind(), ExtractionIssueKind::Unsupported);
    assert_eq!(outcome.issues()[0].scope(), ExtractionScope::Document);
    assert!(matches!(
        outcome.into_complete(),
        Err(Error::Unsupported(message)) if message.contains("unsupported features")
    ));
}

#[test]
fn rejects_page_tree_gap_beyond_recovered_page_count() {
    let pdf = UnsupportedIssuePdf {
        issues: vec![
            PdfIssue::unresolved_page_tree_gap(1, "invalid parser boundary")
                .expect("issue description should be valid"),
        ],
    };

    assert!(matches!(
        ContentStreamGlyphExtractor.extract_outcome(&pdf, ExtractionLimits::default()),
        Err(Error::InvalidConfiguration(message))
            if message.contains("exceeds the recovered page count 0")
    ));
}

fn object_ref(id: lopdf::ObjectId) -> ObjectRef {
    ObjectRef {
        object_number: id.0,
        generation: id.1,
    }
}

/// Builds a neutral dictionary directly from generated values, mirroring no
/// adapter conversion logic.
fn neutral_dictionary(entries: Vec<(&[u8], PdfObject)>) -> PdfDict {
    entries
        .into_iter()
        .map(|(key, value)| (key.to_vec(), value))
        .collect()
}

proptest! {
    // Round-trip property: fixture object -> backend adapter -> equivalent neutral object.
    #[test]
    fn round_trips_generated_fixtures_through_the_adapter_neutrally(
        page_count in 1_usize..=4,
        marker_value in "[A-Za-z0-9 .]{1,32}",
        revision in -1_000_i64..=1_000,
        // lopdf only applies FlateDecode when compression saves more than 19
        // bytes (`Stream::compress`), so the payload repeats a random segment
        // to make compressed-mode filtering deterministic.
        content in "[A-Za-z0-9 ]{16,32}".prop_map(|segment| segment.repeat(6)),
        compressed in any::<bool>(),
    ) {
        let (document, ids) = fixture_document_with(
            page_count,
            &marker_value,
            revision,
            content.as_bytes(),
            compressed,
        );
        let pdf = parse(serialize_classic(document), limits())
            .expect("generated PDF should parse");
        prop_assert!(pdf.issues().is_empty());

        prop_assert_eq!(pdf.version(), PdfVersion { major: 1, minor: 4 });

        let expected_pages: Vec<PageRef> =
            ids.kids.iter().map(|id| PageRef(object_ref(*id))).collect();
        prop_assert_eq!(
            pdf.pages().expect("page tree should resolve"),
            expected_pages
        );

        let expected_marker = PdfObject::Dictionary(neutral_dictionary(vec![
            (
                b"Details",
                PdfObject::Dictionary(neutral_dictionary(vec![
                    (b"Revision", PdfObject::Integer(revision)),
                ])),
            ),
            (b"Kind", PdfObject::Name(b"ArchiveEntry".to_vec())),
            (
                b"Value",
                PdfObject::String(marker_value.as_bytes().to_vec()),
            ),
        ]));
        prop_assert_eq!(
            pdf.resolve(object_ref(ids.marker))
                .expect("marker should resolve"),
            expected_marker
        );

        let raw = pdf
            .raw_stream(object_ref(ids.content))
            .expect("raw stream should be available");
        let decoded = pdf
            .decoded_stream(object_ref(ids.content))
            .expect("content stream should decode");
        prop_assert_eq!(decoded.bytes, content.as_bytes());
        if compressed {
            prop_assert_eq!(
                raw.dictionary.get(b"Filter".as_slice()),
                Some(&PdfObject::Name(b"FlateDecode".to_vec()))
            );
            prop_assert_ne!(raw.bytes, content.as_bytes());
        } else {
            prop_assert!(!raw.dictionary.contains_key(b"Filter".as_slice()));
            prop_assert_eq!(raw.bytes, content.as_bytes());
        }

        let trailer = pdf.trailer().expect("trailer should convert");
        prop_assert_eq!(
            trailer.get(b"Root".as_slice()),
            Some(&PdfObject::Reference(object_ref(ids.catalog)))
        );
    }

    // Contract: a successful text-string decode never exceeds the caller's
    // byte ceiling. Without an encoding marker, each input byte maps to exactly
    // one character or the decode fails on an undefined entry.
    #[test]
    fn text_string_decoding_is_bounded_and_byte_preserving(
        bytes in proptest::collection::vec(any::<u8>(), 0..96),
        max_output_bytes in 0_usize..=128,
    ) {
        let Ok(text) = decode_text_string(&bytes, max_output_bytes) else {
            return Ok(());
        };
        prop_assert!(
            text.len() <= max_output_bytes,
            "decoded {} bytes above the {max_output_bytes}-byte ceiling",
            text.len()
        );
        if !bytes.starts_with(&[0xfe, 0xff]) && !bytes.starts_with(&[0xef, 0xbb, 0xbf]) {
            prop_assert_eq!(
                text.chars().count(),
                bytes.len(),
                "unmarked PDFDocEncoding must map one character per input byte"
            );
        }
    }

    // Contract: a UTF-8-BOM string is either rejected for malformed UTF-8 or
    // returned exactly, with the marker itself never becoming content.
    #[test]
    fn text_string_utf8_bom_decodes_to_the_exact_payload(
        payload in proptest::collection::vec(any::<u8>(), 0..64),
        max_output_bytes in 0_usize..=128,
    ) {
        let mut bytes = vec![0xef, 0xbb, 0xbf];
        bytes.extend_from_slice(&payload);
        let decoded = decode_text_string(&bytes, max_output_bytes);
        match std::str::from_utf8(&payload) {
            Ok(expected) if expected.len() <= max_output_bytes => {
                prop_assert_eq!(decoded.ok(), Some(expected.to_owned()));
            }
            Ok(_) => prop_assert!(decoded.is_err(), "over-ceiling payload decoded"),
            Err(_) => prop_assert!(decoded.is_err(), "malformed UTF-8 decoded"),
        }
    }
}

fn fixture_with_replaced_content(stream: Stream) -> (Vec<u8>, FixtureIds) {
    let (mut document, ids) = fixture_document(1);
    document.reference_table.cross_reference_type = XrefType::CrossReferenceTable;
    document.objects.insert(ids.content, Object::Stream(stream));
    let mut bytes = Vec::new();
    document
        .save_to(&mut bytes)
        .expect("fixture should serialize");
    (bytes, ids)
}

fn flate_fixture(content: Vec<u8>) -> (Vec<u8>, FixtureIds) {
    fixture_with_replaced_content(Stream::new(
        dictionary! { "Filter" => "FlateDecode" },
        content,
    ))
}

fn compressed_fixture_bytes() -> Vec<u8> {
    let mut stream = Stream::new(dictionary! {}, CONTENT.to_vec());
    stream.compress().expect("fixture should compress");
    assert!(stream.dict.get(b"Filter").is_ok());
    stream.content
}

fn ascii85_encode(bytes: &[u8]) -> Vec<u8> {
    let mut encoded = Vec::new();
    for chunk in bytes.chunks(4) {
        let mut group = [0_u8; 4];
        group[..chunk.len()].copy_from_slice(chunk);
        let value = u32::from_be_bytes(group);
        if chunk.len() == 4 && value == 0 {
            encoded.push(b'z');
            continue;
        }
        let mut digits = [0_u8; 5];
        let mut remaining = value;
        for index in (0..5).rev() {
            digits[index] = b'!' + u8::try_from(remaining % 85).expect("digit fits");
            remaining /= 85;
        }
        encoded.extend_from_slice(&digits[..=chunk.len()]);
    }
    encoded.extend_from_slice(b"~>");
    encoded
}

#[test]
fn accepts_valid_flate_encodings_including_empty_plaintext() {
    // RFC 1950 zlib encoding of empty plaintext.
    let (bytes, ids) = flate_fixture(vec![0x78, 0x9c, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01]);
    let pdf = parse(bytes, limits()).expect("fixture should parse");
    let decoded = pdf
        .decoded_stream(object_ref(ids.content))
        .expect("valid empty FlateDecode plaintext should decode");
    assert!(decoded.bytes.is_empty());

    let (bytes, ids) = flate_fixture(compressed_fixture_bytes());
    let pdf = parse(bytes, limits()).expect("fixture should parse");
    assert_eq!(
        pdf.decoded_stream(object_ref(ids.content))
            .expect("valid FlateDecode stream should decode")
            .bytes,
        CONTENT
    );
}

#[test]
fn rejects_corrupt_flate_payloads_instead_of_returning_partial_bytes() {
    let valid = compressed_fixture_bytes();
    let mut checksum_failure = valid.clone();
    let last = checksum_failure.len() - 1;
    checksum_failure[last] ^= 0xff;
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("corrupt header", b"not a zlib stream".to_vec()),
        ("checksum failure", checksum_failure),
        (
            "truncated before completion",
            valid[..valid.len() / 2].to_vec(),
        ),
        ("missing final checksum", valid[..valid.len() - 4].to_vec()),
        ("empty encoded payload", Vec::new()),
    ];
    for (name, content) in cases {
        let (bytes, ids) = flate_fixture(content);
        let pdf = parse(bytes, limits()).expect("fixture should parse");
        let error = pdf.decoded_stream(object_ref(ids.content)).expect_err(name);
        assert!(matches!(error, Error::Unresolved(_)), "{name}: {error}");
        if name == "corrupt header" {
            assert!(error.to_string().contains("invalid zlib header"), "{error}");
        }
    }
}

#[test]
fn rejects_malformed_filter_declarations_instead_of_raw_bytes() {
    let (bytes, ids) = fixture_with_replaced_content(Stream::new(
        dictionary! { "Filter" => 5 },
        b"raw-looking bytes".to_vec(),
    ));
    let pdf = parse(bytes, limits()).expect("fixture should parse");
    let error = pdf
        .decoded_stream(object_ref(ids.content))
        .expect_err("malformed Filter must not fall back to raw bytes");
    assert!(matches!(error, Error::Unresolved(_)), "{error}");
}

#[test]
fn flate_decoded_output_limit_is_exact_and_bounded() {
    let (bytes, ids) = flate_fixture(compressed_fixture_bytes());
    let exact = ParseLimits {
        max_decoded_stream_bytes: CONTENT.len(),
        ..limits()
    };
    let pdf = parse(bytes.clone(), exact).expect("fixture should parse");
    assert_eq!(
        pdf.decoded_stream(object_ref(ids.content))
            .expect("output at the exact limit should decode")
            .bytes,
        CONTENT
    );

    let over = ParseLimits {
        max_decoded_stream_bytes: CONTENT.len() - 1,
        ..limits()
    };
    let pdf = parse(bytes, over).expect("fixture should parse");
    assert!(matches!(
        pdf.decoded_stream(object_ref(ids.content)),
        Err(Error::LimitExceeded {
            resource: "PDF decoded stream bytes",
            limit,
        }) if limit == CONTENT.len() - 1
    ));
}

#[test]
fn validates_and_decodes_valid_flate_filter_chains() {
    let encoded = ascii85_encode(&compressed_fixture_bytes());
    let (bytes, ids) = fixture_with_replaced_content(Stream::new(
        dictionary! {
            "Filter" => vec![
                Object::Name(b"ASCII85Decode".to_vec()),
                Object::Name(b"FlateDecode".to_vec()),
            ],
        },
        encoded,
    ));
    let pdf = parse(bytes, limits()).expect("fixture should parse");
    assert_eq!(
        pdf.decoded_stream(object_ref(ids.content))
            .expect("valid ASCII85+Flate chain should decode")
            .bytes,
        CONTENT
    );
}

#[test]
fn validates_and_decodes_valid_flate_predictor_streams() {
    // PNG Up predictor (12) over 64 rows of 8 columns; every row delta is one
    // byte so the decoded rows are constant counters.
    let columns = 8_usize;
    let mut encoded = Vec::new();
    for row in 0..64 {
        encoded.push(2);
        encoded.extend(std::iter::repeat_n(
            u8::try_from(row.min(1)).expect("row fits"),
            columns,
        ));
    }
    let mut stream = Stream::new(dictionary! {}, encoded);
    stream
        .compress()
        .expect("predictor fixture should compress");
    assert!(stream.dict.get(b"Filter").is_ok());
    stream.dict.set(
        "DecodeParms",
        dictionary! { "Predictor" => 12, "Columns" => i64::try_from(columns).expect("fits") },
    );
    let (bytes, ids) = fixture_with_replaced_content(stream);
    let pdf = parse(bytes, limits()).expect("fixture should parse");
    let decoded = pdf
        .decoded_stream(object_ref(ids.content))
        .expect("valid predictor stream should decode");
    let expected = (0..64_u8)
        .flat_map(|row| std::iter::repeat_n(row, columns))
        .collect::<Vec<_>>();
    assert_eq!(decoded.bytes, expected);
}

#[test]
fn refuses_per_filter_predictors_instead_of_skipping_them() {
    // The library reads /DecodeParms only in dictionary form, so the array
    // (per-filter) form would decode without its predictor: wrong bytes
    // with no error.
    let columns = 8_usize;
    let mut encoded = Vec::new();
    for row in 0..64 {
        encoded.push(2);
        encoded.extend(std::iter::repeat_n(u8::from(row > 0), columns));
    }
    let mut stream = Stream::new(dictionary! {}, encoded);
    stream
        .compress()
        .expect("predictor fixture should compress");
    assert!(stream.dict.get(b"Filter").is_ok());
    stream.dict.set(
        "DecodeParms",
        vec![Object::Dictionary(dictionary! {
            "Predictor" => 12,
            "Columns" => i64::try_from(columns).expect("fits"),
        })],
    );
    let (bytes, ids) = fixture_with_replaced_content(stream);
    let pdf = parse(bytes, limits()).expect("fixture should parse");
    let result = pdf.decoded_stream(object_ref(ids.content));
    assert!(
        matches!(result, Err(Error::Unsupported(_))),
        "{:?}",
        result.map(|decoded| decoded.bytes)
    );

    // A per-filter entry without a predictor changes nothing and decodes.
    let mut stream = Stream::new(dictionary! {}, CONTENT.to_vec());
    stream.compress().expect("fixture should compress");
    assert!(stream.dict.get(b"Filter").is_ok());
    stream.dict.set("DecodeParms", vec![Object::Null]);
    let (bytes, ids) = fixture_with_replaced_content(stream);
    let pdf = parse(bytes, limits()).expect("fixture should parse");
    assert_eq!(
        pdf.decoded_stream(object_ref(ids.content))
            .expect("null parameters decode")
            .bytes,
        CONTENT
    );
}

fn handwritten_truncated_object_stream_fixture() -> Vec<u8> {
    let mut bytes = b"%PDF-1.5\n%\xFF\xFF\xFF\xFF\n".to_vec();
    let mut offsets = vec![
        append_object(&mut bytes, 1, b"<< /Type /Catalog /Pages 2 0 R >>"),
        append_object(
            &mut bytes,
            2,
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 /Resources << >> /MediaBox [0 0 612 792] >>",
        ),
        append_object(
            &mut bytes,
            3,
            b"<< /Type /Page /Parent 2 0 R /Contents 4 0 R >>",
        ),
        append_stream_object(&mut bytes, 4, b"<< /Length 6 >>", b"BT ET\n"),
    ];
    let mut stream = compressed_empty_object_stream(4096);
    stream.content.truncate(stream.content.len() / 2);
    let dictionary = format!(
        "<< /Type /ObjStm /N 0 /First 0 /Filter /FlateDecode /Length {} >>",
        stream.content.len()
    );
    offsets.push(append_stream_object(
        &mut bytes,
        5,
        dictionary.as_bytes(),
        &stream.content,
    ));
    let xref_offset = bytes.len();
    bytes.extend_from_slice(b"xref\n0 6\n0000000000 65535 f \n");
    for offset in offsets {
        writeln!(bytes, "{offset:010} 00000 n ").expect("xref entry should serialize");
    }
    write!(
        bytes,
        "trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n"
    )
    .expect("xref trailer should serialize");
    bytes
}

#[test]
fn rejects_truncated_object_streams_at_parse() {
    let bytes = handwritten_truncated_object_stream_fixture();
    let Err(error) = parse(bytes, limits()) else {
        panic!("truncated object stream must be rejected");
    };
    assert!(matches!(error, Error::Unresolved(_)), "{error}");
}

fn double_flate_fixture(content: Vec<u8>) -> (Vec<u8>, FixtureIds) {
    fixture_with_replaced_content(Stream::new(
        dictionary! {
            "Filter" => vec![
                Object::Name(b"FlateDecode".to_vec()),
                Object::Name(b"FlateDecode".to_vec()),
            ],
        },
        content,
    ))
}

fn zlib_compress(bytes: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
    encoder.write_all(bytes).expect("fixture should encode");
    encoder.finish().expect("fixture should finish")
}

fn double_compressed_fixture_bytes() -> Vec<u8> {
    zlib_compress(&compressed_fixture_bytes())
}

#[test]
fn validates_and_decodes_valid_multistage_flate_chains() {
    let (bytes, ids) = double_flate_fixture(double_compressed_fixture_bytes());
    let pdf = parse(bytes, limits()).expect("fixture should parse");
    assert_eq!(
        pdf.decoded_stream(object_ref(ids.content))
            .expect("valid two-stage Flate chain should decode")
            .bytes,
        CONTENT
    );
}

#[test]
fn rejects_corruption_in_a_later_flate_stage() {
    let mut inner = compressed_fixture_bytes();
    let middle = inner.len() / 2;
    inner[middle] ^= 0xff;
    let (bytes, ids) = double_flate_fixture(zlib_compress(&inner));
    let pdf = parse(bytes, limits()).expect("fixture should parse");
    let error = pdf
        .decoded_stream(object_ref(ids.content))
        .expect_err("corruption in the second stage must be rejected");
    assert!(matches!(error, Error::Unresolved(_)), "{error}");
    assert!(error.to_string().contains("stage 1"), "{error}");
}

#[test]
fn validates_flate_stages_larger_than_the_validation_buffer() {
    let mut state = 0x1234_5678_u32;
    let mut payload = Vec::with_capacity(200_000);
    for _ in 0..200_000 {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        payload.push(u8::try_from(state >> 24).expect("byte fits"));
    }
    // Stored-block zlib keeps the intermediate zlib stream above 64 KiB, so the
    // ASCII85 prefix decode and the Flate validation both cross the fixed
    // validation buffer and the size-bounded prefix buffer.
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::none());
    encoder.write_all(&payload).expect("payload should encode");
    let large_zlib = encoder.finish().expect("payload should finish");
    assert!(large_zlib.len() > 64 * 1024);
    let (bytes, ids) = fixture_with_replaced_content(Stream::new(
        dictionary! {
            "Filter" => vec![
                Object::Name(b"ASCII85Decode".to_vec()),
                Object::Name(b"FlateDecode".to_vec()),
            ],
        },
        ascii85_encode(&large_zlib),
    ));
    let pdf = parse(bytes, limits()).expect("fixture should parse");
    let decoded = pdf
        .decoded_stream(object_ref(ids.content))
        .expect("large two-stage stream should decode");
    assert_eq!(decoded.bytes, payload);
}

#[test]
fn validates_and_decodes_a_four_stage_flate_chain() {
    let mut content = compressed_fixture_bytes();
    for _ in 0..3 {
        content = zlib_compress(&content);
    }
    let (bytes, ids) = fixture_with_replaced_content(Stream::new(
        dictionary! {
            "Filter" => vec![
                Object::Name(b"FlateDecode".to_vec()),
                Object::Name(b"FlateDecode".to_vec()),
                Object::Name(b"FlateDecode".to_vec()),
                Object::Name(b"FlateDecode".to_vec()),
            ],
        },
        content,
    ));
    let pdf = parse(bytes, limits()).expect("fixture should parse");
    assert_eq!(
        pdf.decoded_stream(object_ref(ids.content))
            .expect("valid four-stage Flate chain should decode")
            .bytes,
        CONTENT
    );
}

#[test]
fn flate_chain_output_limit_is_exact_and_bounded() {
    let (bytes, ids) = double_flate_fixture(double_compressed_fixture_bytes());
    let exact = ParseLimits {
        max_decoded_stream_bytes: CONTENT.len(),
        ..limits()
    };
    let pdf = parse(bytes.clone(), exact).expect("fixture should parse");
    assert_eq!(
        pdf.decoded_stream(object_ref(ids.content))
            .expect("chain output at the exact limit should decode")
            .bytes,
        CONTENT
    );

    let over = ParseLimits {
        max_decoded_stream_bytes: CONTENT.len() - 1,
        ..limits()
    };
    let pdf = parse(bytes, over).expect("fixture should parse");
    assert!(matches!(
        pdf.decoded_stream(object_ref(ids.content)),
        Err(Error::LimitExceeded {
            resource: "PDF decoded stream bytes",
            limit,
        }) if limit == CONTENT.len() - 1
    ));
}
