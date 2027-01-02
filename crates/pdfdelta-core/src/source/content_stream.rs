use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt::Write as _,
    sync::Arc,
};

use sha2::{Digest, Sha256};

use crate::{
    Error, Result,
    model::{
        DecodedText, Document, FontId, FontProgramHash, Glyph, GlyphCropStatus, GlyphDisplacement,
        GlyphId, GlyphIdentitySource, GlyphPathClipStatus, GlyphProvenance, MarkedContent,
        NonTextPaint, NonTextPaintKind, PageId, Rect, TextRenderMode, Vec2, VectorLine,
        VectorLineId, deterministic_hypot,
    },
    pdf::{
        ObjectRef, PageRef, ParsedPdf, PdfDict, PdfObject,
        content::{
            ContentBudget, ContentLimits, ContentParser, Matrix, Operand, OperandBudget, Operation,
            OperatorBudget,
        },
        font::cmap::CMapLimits,
        font::{
            DecodedGlyph as FontGlyph, FontDecoder, FontDecoderCache, FontDecoderLimits,
            FontIdentitySource, UnicodeMapping, WritingMode, load_font_identity,
        },
    },
};

use super::{
    ExternalFontIdentities, ExtractionIssue, ExtractionIssueKind, ExtractionLimits,
    ExtractionOutcome, ExtractionScope, GlyphExtractor,
};

mod clipping;
use clipping::{
    BoundaryEdge, ClipRegion, CurvedPolygonClip, FrozenPath, MAX_DEMAND_WORK, OrthogonalGrid,
    PathWitness, PendingOrthogonal, PolygonClip, Quad, RectangularCutout, SeparatedCutout,
    SourceOrigin, near_text_demand,
};

mod paint_bounds;

#[cfg(test)]
mod split_start_rectangle;
use paint_bounds::{MatrixBounds, image_paint_bounds, path_paint_bounds};

#[derive(Clone, Copy, Debug, Default)]
pub struct ContentStreamGlyphExtractor;

impl ContentStreamGlyphExtractor {
    /// Returns each page's bounds in the same cropped, rotated coordinate system
    /// as native glyphs. Individual geometry failures do not discard other pages.
    ///
    /// # Errors
    /// The outer result reports page-tree or page-count limits. Inner results
    /// retain each page's contextual backend, unsupported, or unresolved error.
    pub fn page_bounds(
        &self,
        pdf: &dyn ParsedPdf,
        limits: ExtractionLimits,
        max_pages: usize,
    ) -> Result<Vec<Result<Rect>>> {
        Ok(self
            .page_frames(pdf, limits, max_pages)?
            .into_iter()
            .map(|frame| frame.map(PageCoordinateFrame::canonical_bounds))
            .collect())
    }

    /// Returns source-to-canonical page frames using the native extraction
    /// transform, including inherited crop geometry and page rotation.
    ///
    /// # Errors
    /// Preserves individual page failures and enforces the requested page limit.
    pub fn page_frames(
        &self,
        pdf: &dyn ParsedPdf,
        limits: ExtractionLimits,
        max_pages: usize,
    ) -> Result<Vec<Result<PageCoordinateFrame>>> {
        let pages = pdf.pages()?;
        if pages.len() > max_pages {
            return Err(Error::LimitExceeded {
                resource: "evidence pages",
                limit: max_pages,
            });
        }
        let extraction = Extraction::new(pdf, limits);
        Ok(pages
            .into_iter()
            .map(|page| {
                let snapshot = pdf.page_snapshot(page)?;
                extraction
                    .page_geometry(&snapshot.dictionary)
                    .map(|geometry| PageCoordinateFrame { geometry })
            })
            .collect())
    }

    fn extract_outcome_inner(
        &self,
        pdf: &dyn ParsedPdf,
        limits: ExtractionLimits,
        external_font_identities: &ExternalFontIdentities,
        retain_displacements: bool,
        retain_marked_content: bool,
    ) -> Result<ExtractionOutcome> {
        let pages = match pdf.pages() {
            Ok(pages) => pages,
            Err(error) => return ExtractionOutcome::from_error(ExtractionScope::Document, error),
        };
        for issue in pdf.issues() {
            if let crate::pdf::PdfIssueLocation::PageTreeGap { retained_before } = issue.location()
                && retained_before > pages.len()
            {
                return Err(Error::InvalidConfiguration(format!(
                    "PDF issue page-tree gap boundary {retained_before} exceeds the recovered page count {}",
                    pages.len()
                )));
            }
        }
        let mut extraction =
            Extraction::new_with_external_font_identities(pdf, limits, external_font_identities);
        extraction.retain_displacements = retain_displacements;
        extraction.retain_marked_content = retain_marked_content;
        let mut issues = pdf
            .issues()
            .iter()
            .map(ExtractionIssue::from_pdf_issue)
            .collect::<Result<Vec<_>>>()?;
        for (index, page) in pages.into_iter().enumerate() {
            let page_id = u32::try_from(index)
                .map(PageId)
                .map_err(|_| Error::LimitExceeded {
                    resource: "PDF page count address space",
                    limit: u32::MAX as usize,
                })?;
            let glyph_start = extraction.glyphs.len();
            let vector_line_start = extraction.vector_lines.len();
            let marked_start = extraction.marked_content.len();
            let issue_start = extraction.issues.len();
            if let Err(error) = extraction.extract_page(page, page_id) {
                let issue = ExtractionIssue::from_error(ExtractionScope::Page(page_id), error)?;
                extraction.glyphs.truncate(glyph_start);
                extraction.vector_lines.truncate(vector_line_start);
                extraction.marked_content.truncate(marked_start);
                extraction.displacements.truncate(glyph_start);
                extraction.issues.truncate(issue_start);
                extraction.active_forms.clear();
                issues.push(issue);
            }
        }
        issues.extend(extraction.issues);
        let mut document = Document::with_vector_lines(extraction.glyphs, extraction.vector_lines)
            .with_non_text_paint_bounds(extraction.non_text_paint_bounds);
        if retain_marked_content {
            document = document.with_marked_content(extraction.marked_content);
        }
        if retain_displacements {
            document = document.with_displacements(extraction.displacements);
        }
        Ok(ExtractionOutcome::new(document, issues)?
            .with_glyph_name_identity_pages(extraction.glyph_name_identity_pages))
    }

    pub fn extract_outcome_with_external_font_identities(
        &self,
        pdf: &dyn ParsedPdf,
        limits: ExtractionLimits,
        external_font_identities: &ExternalFontIdentities,
    ) -> Result<ExtractionOutcome> {
        self.extract_outcome_inner(pdf, limits, external_font_identities, true, true)
    }

    /// Extracts glyphs and paint identities without layout sidecars.
    ///
    /// The flow tokenizer drops vector lines, marked content, and per-glyph
    /// displacement records before layout reconstruction. Omitting them here
    /// preserves the same glyph and paint evidence while avoiding a second
    /// full copy of those records during extraction.
    ///
    /// # Errors
    /// Matches [`Self::extract_outcome_with_external_font_identities`].
    pub fn extract_outcome_for_flow(
        &self,
        pdf: &dyn ParsedPdf,
        limits: ExtractionLimits,
        external_font_identities: &ExternalFontIdentities,
    ) -> Result<ExtractionOutcome> {
        self.extract_outcome_inner(pdf, limits, external_font_identities, false, false)
    }

    /// Extracts evidence without displacement records while retaining the
    /// marked-content membership structure evidence reads.
    ///
    /// # Errors
    /// Matches [`Self::extract_outcome_with_external_font_identities`].
    pub fn extract_outcome_for_evidence(
        &self,
        pdf: &dyn ParsedPdf,
        limits: ExtractionLimits,
        external_font_identities: &ExternalFontIdentities,
    ) -> Result<ExtractionOutcome> {
        self.extract_outcome_inner(pdf, limits, external_font_identities, false, true)
    }
}

impl GlyphExtractor for ContentStreamGlyphExtractor {
    fn extract(&self, pdf: &dyn ParsedPdf, limits: ExtractionLimits) -> Result<Document<Glyph>> {
        self.extract_outcome_inner(pdf, limits, &ExternalFontIdentities::default(), true, true)?
            .into_complete()
    }

    fn extract_outcome(
        &self,
        pdf: &dyn ParsedPdf,
        limits: ExtractionLimits,
    ) -> Result<ExtractionOutcome> {
        self.extract_outcome_inner(pdf, limits, &ExternalFontIdentities::default(), true, true)
    }
}

struct Extraction<'a> {
    pdf: &'a dyn ParsedPdf,
    external_font_identities: Option<&'a ExternalFontIdentities>,
    limits: ExtractionLimits,
    glyphs: Vec<Glyph>,
    vector_lines: Vec<VectorLine>,
    marked_content: Vec<MarkedContent>,
    displacements: Vec<GlyphDisplacement>,
    displacement_records: usize,
    /// Flow extraction omits displacement records; the native evidence worker
    /// also omits them but keeps marked content for structure evidence.
    retain_displacements: bool,
    retain_marked_content: bool,
    next_run: u32,
    run_overflow: bool,
    non_text_paint_bounds: Vec<NonTextPaint>,
    page_has_unexamined_image: bool,
    issues: Vec<ExtractionIssue>,
    glyph_name_identity_pages: std::collections::BTreeSet<PageId>,
    unsupported_clip_reported: HashSet<(PageId, String)>,
    consumed_glyphs: usize,
    /// Exact clip-classification work spent by the page being interpreted.
    ///
    /// Reset at the start of every page and capped at [`ExtractionLimits::max_operators`].
    /// Because clip work is charged only while interpreting a page, a page's
    /// classification cannot depend on how much work earlier pages consumed,
    /// and the document total stays bounded by page count times this limit.
    page_convex_clip_work: usize,
    font_cache: HashMap<FontCacheKey, CachedFont>,
    bound_fonts: HashMap<BoundFontKey, Arc<BoundFont>>,
    ext_gstate_selections: HashMap<ExtGStateKey, ExtGStateSelection>,
    page_resource_cache: HashMap<usize, (Arc<PdfObject>, Resources)>,
    resource_cache: HashMap<ObjectRef, Resources>,
    resource_map_cache: HashMap<ObjectRef, Arc<ScopedResourceMap>>,
    xobject_cache: HashMap<ObjectRef, Arc<CachedXObject>>,
    decoded_stream_cache: HashMap<ObjectRef, Arc<Vec<u8>>>,
    content_stream_cache: HashMap<ObjectRef, Arc<CachedContentNode>>,
    active_forms: HashSet<ObjectRef>,
    decoded_bytes: usize,
    stream_invocations: usize,
    operator_budget: OperatorBudget,
    operand_budget: OperandBudget,
    cmap_entries: usize,
    cid_width_entries: usize,
    font_decoder_cache: FontDecoderCache<'a>,
    next_font_id: u32,
    next_scope_id: u64,
    render_order: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct PageGeometry {
    transform: Matrix,
    crop_bounds: Rect,
    rotation: u16,
}

/// Deterministic byte writer used only for stable paint identities.
///
/// Every variable-length value is length-prefixed, and floating-point values
/// are hashed by their bit patterns so reserialization cannot change identity.
struct IdentityHasher(Sha256);

impl IdentityHasher {
    fn new() -> Self {
        Self(Sha256::new())
    }

    fn raw(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }

    fn bytes(&mut self, bytes: &[u8]) {
        self.0.update((bytes.len() as u64).to_le_bytes());
        self.0.update(bytes);
    }

    fn u8(&mut self, value: u8) {
        self.0.update([value]);
    }

    fn u16(&mut self, value: u16) {
        self.0.update(value.to_le_bytes());
    }

    fn u32(&mut self, value: u32) {
        self.0.update(value.to_le_bytes());
    }

    fn u64(&mut self, value: u64) {
        self.0.update(value.to_le_bytes());
    }

    fn f64(&mut self, value: f64) {
        self.0.update(value.to_bits().to_le_bytes());
    }

    fn vec2(&mut self, point: Vec2) {
        self.f64(point.x);
        self.f64(point.y);
    }

    fn rect(&mut self, bounds: Rect) {
        self.vec2(bounds.min);
        self.vec2(bounds.max);
    }

    fn finish_bytes(self) -> [u8; 32] {
        let digest = self.0.finalize();
        let mut bytes = [0u8; 32];
        bytes.copy_from_slice(&digest);
        bytes
    }

    fn finish_hex(self) -> String {
        let mut text = String::with_capacity(64);
        for byte in self.finish_bytes() {
            write!(text, "{byte:02x}").expect("writing to a String cannot fail");
        }
        text
    }
}

/// Tags a paint kind in the identity hash without depending on enum layout.
fn paint_kind_tag(kind: NonTextPaintKind) -> u8 {
    match kind {
        NonTextPaintKind::Path => 0,
        NonTextPaintKind::Image => 1,
        NonTextPaintKind::InlineImage => 2,
        NonTextPaintKind::Shading => 3,
        NonTextPaintKind::Opaque => 4,
    }
}

/// Exact geometry of one painted path, independent of its page number.
fn path_paint_payload(
    path: &CurrentPath,
    operation: &Operation,
    state: &InterpreterState,
    origin: Option<Vec2>,
) -> [u8; 32] {
    let mut hasher = IdentityHasher::new();
    hasher.bytes(b"path");
    hasher.bytes(&operation.operator);
    hasher.u32(path.drawn_subpaths as u32);
    hasher.u64(path.subpath_starts.len() as u64);
    for point in &path.subpath_starts {
        hasher.vec2(match origin {
            Some(origin) => Vec2 {
                x: point.x - origin.x,
                y: point.y - origin.y,
            },
            None => *point,
        });
    }
    if path.boundary.is_empty() {
        hasher.bytes(b"segments");
        hasher.u64(path.segments.len() as u64);
        for segment in &path.segments {
            for point in [segment.from, segment.to] {
                hasher.vec2(match origin {
                    Some(origin) => Vec2 {
                        x: point.x - origin.x,
                        y: point.y - origin.y,
                    },
                    None => point,
                });
            }
        }
    } else {
        hasher.bytes(b"edges");
        hasher.u64(path.boundary.len() as u64);
        for edge in &path.boundary {
            match edge {
                BoundaryEdge::Line(segment) => {
                    hasher.u8(0);
                    for point in [segment.from, segment.to] {
                        hasher.vec2(match origin {
                            Some(origin) => Vec2 {
                                x: point.x - origin.x,
                                y: point.y - origin.y,
                            },
                            None => point,
                        });
                    }
                }
                BoundaryEdge::Cubic(points) => {
                    hasher.u8(1);
                    for point in points {
                        hasher.vec2(match origin {
                            Some(origin) => Vec2 {
                                x: point.x - origin.x,
                                y: point.y - origin.y,
                            },
                            None => *point,
                        });
                    }
                }
            }
        }
    }
    hasher.f64(state.graphics.line_width);
    hasher.f64(state.graphics.miter_limit);
    hasher.u8(u8::from(state.graphics.stroke_adjustment));
    hasher.finish_bytes()
}

/// Combines page placement, operation, and a kind-specific payload into the
/// paint identity compared across documents.
fn paint_identity(
    kind: NonTextPaintKind,
    geometry: PageGeometry,
    operation: &Operation,
    bounds: Option<Rect>,
    payload: Option<&[u8]>,
) -> Option<String> {
    let payload = payload?;
    let mut hasher = IdentityHasher::new();
    hasher.raw(b"non-text-paint-v1");
    hasher.u8(paint_kind_tag(kind));
    hasher.rect(geometry.crop_bounds);
    hasher.u16(geometry.rotation);
    hasher.bytes(&operation.operator);
    hasher.u8(u8::from(bounds.is_some()));
    if let Some(bounds) = bounds {
        hasher.rect(bounds);
    }
    hasher.bytes(payload);
    Some(hasher.finish_hex())
}

/// Translation-invariant shape or image-data identity.
fn paint_shape(
    kind: NonTextPaintKind,
    operation: &Operation,
    payload: Option<&[u8]>,
) -> Option<String> {
    let payload = payload?;
    let mut hasher = IdentityHasher::new();
    hasher.raw(b"non-text-paint-shape-v1");
    hasher.u8(paint_kind_tag(kind));
    hasher.bytes(&operation.operator);
    hasher.bytes(payload);
    Some(hasher.finish_hex())
}

/// A native page transform constructed only from validated PDF page geometry.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PageCoordinateFrame {
    geometry: PageGeometry,
}

impl PageCoordinateFrame {
    #[must_use]
    pub fn canonical_bounds(self) -> Rect {
        self.geometry.crop_bounds
    }

    #[must_use]
    pub fn rotation(self) -> u16 {
        self.geometry.rotation
    }

    /// Maps an unrotated PDF-space rectangle into native glyph coordinates.
    ///
    /// # Errors
    /// Rejects non-finite, empty, inverted, or overflowing geometry.
    pub fn map_box(self, bounds: Rect) -> Result<Rect> {
        if ![bounds.min.x, bounds.min.y, bounds.max.x, bounds.max.y]
            .into_iter()
            .all(f64::is_finite)
            || bounds.min.x >= bounds.max.x
            || bounds.min.y >= bounds.max.y
        {
            return Err(Error::Unresolved("invalid rendered page box".into()));
        }
        transformed_rect(
            self.geometry.transform,
            bounds.min.x,
            bounds.min.y,
            bounds.max.x,
            bounds.max.y,
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct PathSegment {
    from: Vec2,
    to: Vec2,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct CurrentPath {
    segments: Vec<PathSegment>,
    current_point: Option<Vec2>,
    subpath_start: Option<Vec2>,
    drawn_subpaths: usize,
    current_subpath_has_segment: bool,
    clip_rectangle: Option<Rect>,
    primitive_certainty: ClipCertainty,
    has_unsupported_segments: bool,
    clip_pending: bool,
    clip_even_odd: bool,
    has_unclosed_prior_subpath: bool,
    /// Page-space starts of subpaths in paint order. Kept for the exact paint
    /// identity hash; geometry without subpath starts cannot distinguish
    /// connected and disjoint fills with the same edge list.
    subpath_starts: Vec<Vec2>,
    witness_source: Option<Arc<FrozenPath>>,
    /// Curve controls retained from the first cubic onward. Empty for
    /// line-only paths, which use `segments` directly.
    boundary: Vec<BoundaryEdge>,
    paint_bounds: paint_bounds::Bounds,
}

/// Strict native-geometry provenance for all retained clip constraints.
/// Approximate rectangle recognition does not create this witness.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ClipCertainty {
    #[default]
    Exact,
    Unproven,
}

/// Fixed upper charge for the optional split-edge rectangle certificate.
const SPLIT_START_RECTANGLE_WORK: usize = 256;

impl CurrentPath {
    fn reset(&mut self) {
        *self = Self::default();
    }

    fn finish_subpath_certificate(&mut self) {
        self.has_unclosed_prior_subpath |=
            self.current_subpath_has_segment && self.current_point != self.subpath_start;
    }

    fn orthogonal_subpaths_closed(&self) -> bool {
        !self.has_unsupported_segments
            && !self.has_unclosed_prior_subpath
            && (!self.current_subpath_has_segment || self.current_point == self.subpath_start)
            && self.drawn_subpaths != 0
    }

    fn move_to(&mut self, point: Vec2) {
        self.finish_subpath_certificate();
        if self.current_point.is_some() || !self.segments.is_empty() {
            self.clip_rectangle = None;
        }
        self.subpath_starts.push(point);
        self.current_point = Some(point);
        self.subpath_start = Some(point);
        self.current_subpath_has_segment = false;
    }

    fn line_to(&mut self, point: Vec2) -> Result<()> {
        let from = self.current_point.ok_or_else(|| {
            Error::Unresolved("path line segment has no current point".to_owned())
        })?;
        self.mark_current_subpath_drawn();
        let segment = PathSegment { from, to: point };
        self.segments.push(segment);
        if !self.boundary.is_empty() {
            self.boundary.push(BoundaryEdge::Line(segment));
        }
        self.current_point = Some(point);
        self.clip_rectangle = None;
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        let start = self.subpath_start.ok_or_else(|| {
            Error::Unresolved("path close operation has no current subpath".to_owned())
        })?;
        let current = self.current_point.ok_or_else(|| {
            Error::Unresolved("path close operation has no current point".to_owned())
        })?;
        if current != start {
            self.mark_current_subpath_drawn();
            let segment = PathSegment {
                from: current,
                to: start,
            };
            self.segments.push(segment);
            if !self.boundary.is_empty() {
                self.boundary.push(BoundaryEdge::Line(segment));
            }
        }
        self.current_point = Some(start);
        Ok(())
    }

    fn curve_to(&mut self, controls: [Vec2; 3]) -> Result<()> {
        let from = self
            .current_point
            .ok_or_else(|| Error::Unresolved("path curve has no current point".to_owned()))?;
        self.mark_current_subpath_drawn();
        if self.boundary.is_empty() {
            self.boundary
                .extend(self.segments.iter().copied().map(BoundaryEdge::Line));
        }
        self.boundary.push(BoundaryEdge::Cubic([
            from,
            controls[0],
            controls[1],
            controls[2],
        ]));
        self.current_point = Some(controls[2]);
        self.clip_rectangle = None;
        self.has_unsupported_segments = true;
        Ok(())
    }

    fn curved_clip(
        &self,
        even_odd: bool,
        bounds: Rect,
        reason: Arc<str>,
    ) -> Option<CurvedPolygonClip> {
        CurvedPolygonClip::new(self.boundary.clone(), even_odd, bounds, reason)
    }

    fn append_rectangle(
        &mut self,
        corners: [Vec2; 4],
        clip_rectangle: Option<Rect>,
        certainty: ClipCertainty,
    ) {
        self.finish_subpath_certificate();
        let was_empty = self.drawn_subpaths == 0 && !self.has_unsupported_segments;
        self.drawn_subpaths = self.drawn_subpaths.saturating_add(1);
        self.current_subpath_has_segment = true;
        let rectangle_segments = [
            PathSegment {
                from: corners[0],
                to: corners[1],
            },
            PathSegment {
                from: corners[1],
                to: corners[2],
            },
            PathSegment {
                from: corners[2],
                to: corners[3],
            },
            PathSegment {
                from: corners[3],
                to: corners[0],
            },
        ];
        self.segments.extend(rectangle_segments);
        if !self.boundary.is_empty() {
            self.boundary
                .extend(rectangle_segments.into_iter().map(BoundaryEdge::Line));
        }
        self.subpath_starts.push(corners[0]);
        self.current_point = Some(corners[0]);
        self.subpath_start = Some(corners[0]);
        self.clip_rectangle = was_empty.then_some(clip_rectangle).flatten();
        if certainty != ClipCertainty::Exact {
            self.primitive_certainty = ClipCertainty::Unproven;
        }
    }

    /// Outward control-point bound of the current path in page coordinates.
    /// Every path constructor, including all cubic control points, contributes
    /// to this retained interval; unknown arithmetic yields no bound.
    fn unsupported_clip_bounds(&self) -> Option<Rect> {
        self.paint_bounds.rectangle()
    }

    fn clipping_rectangle(&self) -> Option<(Rect, ClipCertainty)> {
        if let Some(rectangle) = self.clip_rectangle {
            return Some((rectangle, self.primitive_certainty));
        }
        self.line_built_clipping_rectangle()
            .map(|(rectangle, certainty)| {
                (
                    rectangle,
                    if self.primitive_certainty == ClipCertainty::Exact {
                        certainty
                    } else {
                        ClipCertainty::Unproven
                    },
                )
            })
    }

    fn line_built_clipping_rectangle(&self) -> Option<(Rect, ClipCertainty)> {
        if self.has_unsupported_segments || self.drawn_subpaths != 1 {
            return None;
        }

        let segments = match self.segments.as_slice() {
            [first, second, third] if !points_approximately_equal(third.to, first.from) => [
                *first,
                *second,
                *third,
                PathSegment {
                    from: third.to,
                    to: first.from,
                },
            ],
            [first, second, third, fourth] => [*first, *second, *third, *fourth],
            _ => return None,
        };
        rectangle_from_segments(segments)
    }

    fn clipping_quad(&self) -> Option<Quad> {
        if self.has_unsupported_segments || self.drawn_subpaths != 1 {
            return None;
        }
        let segments = self.segments.as_slice();
        if !matches!(segments.len(), 3 | 4)
            || !segments.windows(2).all(|pair| pair[0].to == pair[1].from)
            || (segments.len() == 4 && segments[3].to != segments[0].from)
        {
            return None;
        }
        Quad::new([
            segments[0].from,
            segments[0].to,
            segments[1].to,
            segments[2].to,
        ])
    }

    /// Certifies an implicitly closed rectangle starting inside one edge.
    ///
    /// The implicit closing edge and first explicit edge must be collinear,
    /// nonempty and directed the same way. Merging those two edges preserves
    /// the complete boundary under either fill rule; the existing strict
    /// rectangle check then certifies the four remaining corners. No path
    /// segment or stroke is changed, and no geometric tolerance is used.
    fn split_start_clipping_rectangle(&self) -> Option<Rect> {
        if self.has_unsupported_segments
            || self.drawn_subpaths != 1
            || self.has_unclosed_prior_subpath
            || self.primitive_certainty != ClipCertainty::Exact
        {
            return None;
        }
        let [first, second, third, last] = self.segments.as_slice() else {
            return None;
        };
        if self.current_point != Some(last.to)
            || self.subpath_start != Some(first.from)
            || !self
                .segments
                .windows(2)
                .all(|pair| pair[0].to == pair[1].from)
        {
            return None;
        }
        let between =
            |point: f64, a: f64, b: f64| (a < point && point < b) || (b < point && point < a);
        let vertical = first.from.x == first.to.x
            && first.from.x == last.to.x
            && between(first.from.y, first.to.y, last.to.y);
        let horizontal = first.from.y == first.to.y
            && first.from.y == last.to.y
            && between(first.from.x, first.to.x, last.to.x);
        if !vertical && !horizontal {
            return None;
        }
        Self::strict_rectangle(&[
            PathSegment {
                from: last.to,
                to: first.to,
            },
            *second,
            *third,
            *last,
        ])
    }

    /// Pays for a complete optional certificate or preserves the old refusal.
    /// Failed attempted geometry keeps its charge; unaffordable work is not
    /// started. Existing rectangle proofs are selected before this method.
    fn prepaid_split_start_rectangle(&self, used: &mut usize, limit: usize) -> Option<Rect> {
        if self.segments.len() != 4
            || self.drawn_subpaths != 1
            || self.has_unsupported_segments
            || self.primitive_certainty != ClipCertainty::Exact
        {
            return None;
        }
        let total = used
            .checked_add(SPLIT_START_RECTANGLE_WORK)
            .filter(|&n| n <= limit)?;
        *used = total;
        self.split_start_clipping_rectangle()
    }

    /// Two explicitly closed, strictly axis-aligned rectangular subpaths.
    /// Exact continuity and strict separation make both PDF fill rules agree;
    /// no rounded bounding box or implicit inter-subpath edge is introduced.
    fn clipping_rectangle_pair(&self) -> Option<[Rect; 2]> {
        if self.has_unsupported_segments || self.drawn_subpaths != 2 || self.segments.len() != 8 {
            return None;
        }
        let parts = [
            Self::strict_rectangle(&self.segments[..4])?,
            Self::strict_rectangle(&self.segments[4..])?,
        ];
        (parts[0].max.x < parts[1].min.x
            || parts[1].max.x < parts[0].min.x
            || parts[0].max.y < parts[1].min.y
            || parts[1].max.y < parts[0].min.y)
            .then_some(parts)
    }

    fn strict_rectangle(segments: &[PathSegment]) -> Option<Rect> {
        if segments.len() != 4 {
            return None;
        }
        if !segments.windows(2).all(|pair| pair[0].to == pair[1].from)
            || segments[3].to != segments[0].from
            || !segments
                .iter()
                .all(|segment| (segment.from.x == segment.to.x) != (segment.from.y == segment.to.y))
        {
            return None;
        }
        let points = [
            segments[0].from,
            segments[0].to,
            segments[1].to,
            segments[2].to,
        ];
        Quad::new(points)?;
        Some(bounding_rect(points))
    }

    fn corner_from_segments(segments: &[PathSegment]) -> Option<RectangularCutout> {
        if segments.len() != 6
            || !segments.windows(2).all(|pair| pair[0].to == pair[1].from)
            || segments[5].to != segments[0].from
        {
            return None;
        }
        RectangularCutout::from_l_shape(std::array::from_fn(|i| segments[i].from))
    }

    fn clipping_corner_cutout(&self) -> Option<RectangularCutout> {
        if self.has_unsupported_segments || self.drawn_subpaths != 1 {
            return None;
        }
        Self::corner_from_segments(&self.segments)
    }

    fn clipping_separated_cutout(&self) -> Option<SeparatedCutout> {
        if self.has_unsupported_segments || self.drawn_subpaths != 2 || self.segments.len() != 10 {
            return None;
        }
        // At most one six-edge proof: a valid simple L cannot begin with an
        // independently closed four-edge rectangle. No speculative second
        // L proof is attempted after a failed first one.
        if let Some(rectangle) = Self::strict_rectangle(&self.segments[..4]) {
            SeparatedCutout::new(rectangle, Self::corner_from_segments(&self.segments[4..])?)
        } else {
            SeparatedCutout::new(
                Self::strict_rectangle(&self.segments[6..])?,
                Self::corner_from_segments(&self.segments[..6])?,
            )
        }
    }

    fn clipping_edge_notch(&self) -> Option<RectangularCutout> {
        if self.has_unsupported_segments
            || self.drawn_subpaths != 1
            || self.segments.len() != 8
            || !self
                .segments
                .windows(2)
                .all(|pair| pair[0].to == pair[1].from)
            || self.segments[7].to != self.segments[0].from
        {
            return None;
        }
        RectangularCutout::from_edge_notch(std::array::from_fn(|i| self.segments[i].from))
    }

    fn mark_current_subpath_drawn(&mut self) {
        if !self.current_subpath_has_segment {
            self.drawn_subpaths = self.drawn_subpaths.saturating_add(1);
            self.current_subpath_has_segment = true;
        }
    }
}

impl<'a> Extraction<'a> {
    fn new(pdf: &'a dyn ParsedPdf, limits: ExtractionLimits) -> Self {
        let operator_budget = ContentBudget::for_operators(limits.max_operators);
        let operand_budget = ContentBudget::for_operands(limits.max_operand_nodes);
        Self {
            pdf,
            external_font_identities: None,
            limits,
            glyphs: Vec::new(),
            vector_lines: Vec::new(),
            marked_content: Vec::new(),
            displacements: Vec::new(),
            displacement_records: 0,
            retain_displacements: true,
            retain_marked_content: true,
            next_run: 1,
            run_overflow: false,
            non_text_paint_bounds: Vec::new(),
            page_has_unexamined_image: false,
            issues: Vec::new(),
            glyph_name_identity_pages: std::collections::BTreeSet::new(),
            unsupported_clip_reported: HashSet::new(),
            consumed_glyphs: 0,
            page_convex_clip_work: 0,
            font_cache: HashMap::new(),
            bound_fonts: HashMap::new(),
            ext_gstate_selections: HashMap::new(),
            page_resource_cache: HashMap::new(),
            resource_cache: HashMap::new(),
            resource_map_cache: HashMap::new(),
            xobject_cache: HashMap::new(),
            decoded_stream_cache: HashMap::new(),
            content_stream_cache: HashMap::new(),
            active_forms: HashSet::new(),
            decoded_bytes: 0,
            stream_invocations: 0,
            operator_budget,
            operand_budget,
            cmap_entries: 0,
            cid_width_entries: 0,
            font_decoder_cache: FontDecoderCache::new(pdf),
            next_font_id: 0,
            next_scope_id: 0,
            render_order: 0,
        }
    }

    fn new_with_external_font_identities(
        pdf: &'a dyn ParsedPdf,
        limits: ExtractionLimits,
        external_font_identities: &'a ExternalFontIdentities,
    ) -> Self {
        let mut extraction = Self::new(pdf, limits);
        extraction.external_font_identities = Some(external_font_identities);
        extraction
    }

    fn extract_page(&mut self, page: PageRef, page_id: PageId) -> Result<()> {
        // Every page starts with the full clip-classification budget, so an
        // edit elsewhere cannot turn this page's exact classification into a
        // conservative fallback. Each page receives the same independent limit.
        self.page_convex_clip_work = 0;
        self.page_has_unexamined_image = false;
        let glyph_start = self.glyphs.len();
        let snapshot = self.pdf.page_snapshot(page)?;
        let dictionary = snapshot.dictionary;
        let page_geometry = self.page_geometry(&dictionary)?;
        let resources = self.page_resources(snapshot.resources)?;
        let streams = self.content_streams(dictionary.get(b"Contents".as_slice()))?;
        let mut state = InterpreterState::default();
        let mut parser = ContentParser::with_budgets(
            self.content_limits(),
            self.operator_budget.clone(),
            self.operand_budget.clone(),
        );

        for stream in streams {
            self.interpret_stream(
                stream,
                page_id,
                page_geometry,
                &resources,
                &mut state,
                &mut parser,
                0,
            )?;
        }
        parser.finish()?;

        self.finish_marked_content(&state);

        if state.in_text {
            return Err(Error::Unresolved(format!(
                "page {} has an unterminated text object",
                page.0.object_number
            )));
        }
        if !state.graphics_stack.is_empty() {
            return Err(Error::Unresolved(format!(
                "page {} has an unbalanced graphics-state stack",
                page.0.object_number
            )));
        }
        if state.compatibility_depth != 0 {
            return Err(Error::Unresolved(format!(
                "page {} has an unterminated compatibility section",
                page.0.object_number
            )));
        }
        if self.page_has_unexamined_image
            && !self.glyphs[glyph_start..]
                .iter()
                .any(Glyph::is_comparison_visible)
        {
            let scope = if self.glyphs.len() == glyph_start {
                ExtractionScope::Page(page_id)
            } else {
                ExtractionScope::PageGlyphGap {
                    page: page_id,
                    retained_before: glyph_start,
                    paint_index: None,
                }
            };
            self.issues.push(ExtractionIssue::from_error(
                scope,
                Error::Unresolved(
                    "page has a potentially visible image and no comparison-visible native glyphs; image text presence is unexamined".into(),
                ),
            )?);
        }
        Ok(())
    }

    /// Images are not decoded for text. Only certified crop or clip exclusion
    /// can dismiss an invoked image on a page without comparison-visible glyphs.
    fn note_unexamined_image(
        &mut self,
        page_geometry: PageGeometry,
        state: &InterpreterState,
    ) -> Result<()> {
        if self.page_has_unexamined_image || matches!(state.graphics.clip_region, ClipRegion::Empty)
        {
            return Ok(());
        }
        let Some(bounds) = image_paint_bounds(page_geometry, state) else {
            self.page_has_unexamined_image = true;
            return Ok(());
        };
        let crop = page_geometry.crop_bounds;
        if bounds.max.x < crop.min.x
            || bounds.min.x > crop.max.x
            || bounds.max.y < crop.min.y
            || bounds.min.y > crop.max.y
        {
            return Ok(());
        }
        self.charge_convex_clip_work(state.graphics.clip_region.work())?;
        if !matches!(
            state.graphics.clip_region.glyph_status(bounds),
            Ok(GlyphPathClipStatus::Outside)
        ) {
            self.page_has_unexamined_image = true;
        }
        Ok(())
    }

    fn finish_marked_content(&mut self, state: &InterpreterState) {
        for index in state.marked_stack.iter().flatten() {
            self.marked_content[*index].glyph_range.end = self.glyphs.len();
            self.marked_content[*index].complete = false;
        }
    }

    fn page_resources(&mut self, resource: Option<Arc<PdfObject>>) -> Result<Resources> {
        let Some(resource) = resource else {
            return self.resources(None, None);
        };
        let key = Arc::as_ptr(&resource) as usize;
        if let Some((_, resources)) = self.page_resource_cache.get(&key) {
            return Ok(resources.clone());
        }

        let resources = self.resources(Some(resource.as_ref()), None)?;
        self.page_resource_cache
            .insert(key, (resource, resources.clone()));
        Ok(resources)
    }

    #[allow(clippy::too_many_arguments)]
    fn interpret_stream(
        &mut self,
        stream: ObjectRef,
        page: PageId,
        page_geometry: PageGeometry,
        resources: &Resources,
        state: &mut InterpreterState,
        parser: &mut ContentParser,
        form_depth: usize,
    ) -> Result<()> {
        self.account_stream_invocation()?;
        let bytes = self.decoded_stream_bytes(stream)?;
        let mut operations = parser.parse_fragment(bytes.as_slice())?;
        // Retain only the current pure path's typed operands. Completed runs
        // release buffers as before; a paid freeze moves its exact source run.
        let mut run: Option<(usize, Matrix)> = None;
        let mut released = 0;
        let invocation = self.stream_invocations;
        for index in 0..operations.len() {
            let operator = operations[index].operator.as_slice();
            let terminates = matches!(
                operator,
                b"n" | b"S" | b"s" | b"B" | b"B*" | b"b" | b"b*" | b"f" | b"F" | b"f*"
            );
            if matches!(operator, b"m" | b"re")
                && run.is_none()
                && state.current_path.drawn_subpaths == 0
                && state.current_path.segments.is_empty()
                && !state.current_path.has_unsupported_segments
                && !state.current_path.clip_pending
            {
                run = Some((index, state.graphics.ctm));
            } else if !matches!(
                operator,
                b"m" | b"l" | b"c" | b"v" | b"y" | b"h" | b"re" | b"W" | b"W*"
            ) && !terminates
            {
                run = None;
            }
            if operator == b"n"
                && operations[index].operands.is_empty()
                && state.current_path.drawn_subpaths != 0
                && state.current_path.clip_pending
                && state.current_path.primitive_certainty == ClipCertainty::Exact
                && state.graphics.clip_certainty == ClipCertainty::Exact
                && !state.current_path.has_unclosed_prior_subpath
                && state.current_path.current_point == state.current_path.subpath_start
                && (state.current_path.has_unsupported_segments
                    || matches!(state.graphics.clip_region, ClipRegion::Witness { .. }))
                && match &state.graphics.clip_region {
                    ClipRegion::Unbounded | ClipRegion::Rectangle(_) => {
                        self.limits.max_nesting_depth > 0
                    }
                    ClipRegion::Witness { node, .. } => {
                        node.depth() < self.limits.max_nesting_depth
                    }
                    _ => false,
                }
                && let Some((first, ctm)) = run
                // Do not spend on a demand hint when even source validation
                // cannot start. Preserve the ordinary low-budget refusal.
                && FrozenPath::validation_work(index - first)
                    .and_then(|work| work.checked_add(MAX_DEMAND_WORK))
                    .is_some_and(|work| {
                        work <= self.limits.max_operators.saturating_sub(self.page_convex_clip_work)
                    })
                && near_text_demand(
                    &operations[index + 1..],
                    &mut self.page_convex_clip_work,
                    self.limits.max_operators,
                )
            {
                let origin = SourceOrigin {
                    stream,
                    page,
                    invocation,
                    first_operator: operations[first].index,
                    terminator: operations[index].index,
                };
                state.current_path.witness_source = self.freeze_path_source(
                    &mut operations,
                    first..index,
                    ctm,
                    page_geometry,
                    origin,
                    state.current_path.clip_even_odd,
                )?;
            }
            let keep_from = run.map_or(index, |(start, _)| start);
            for operation in &mut operations[released..keep_from] {
                operation.operands = Vec::new();
                operation.operator = Vec::new();
            }
            released = keep_from;
            self.apply_operation(
                &operations[index],
                stream,
                page,
                page_geometry,
                resources,
                state,
                form_depth,
            )?;
            if terminates {
                run = None;
            }
            if run.is_none() {
                for operation in &mut operations[released..=index] {
                    operation.operands = Vec::new();
                    operation.operator = Vec::new();
                }
                released = index + 1;
            }
        }
        Ok(())
    }

    /// Moves one complete typed path run only after all storage and geometry
    /// work is prepaid. Unaffordable optional preparation keeps the refusal.
    ///
    /// # Errors
    /// Propagates rejection by the page's clipping-work ceiling. No source run
    /// is moved before its complete retention and normalization fees are paid.
    fn freeze_path_source(
        &mut self,
        operations: &mut [Operation],
        range: std::ops::Range<usize>,
        ctm: Matrix,
        page_geometry: PageGeometry,
        origin: SourceOrigin,
        even_odd: bool,
    ) -> Result<Option<Arc<FrozenPath>>> {
        let n = range.len();
        let Some(validation) = FrozenPath::validation_work(n).filter(|&n| {
            n <= self
                .limits
                .max_operators
                .saturating_sub(self.page_convex_clip_work)
        }) else {
            return Ok(None);
        };
        self.charge_convex_clip_work(validation)?;
        let work = FrozenPath::retention_work(&operations[range.clone()]).and_then(|retention| {
            retention.checked_add(FrozenPath::normalization_work(&operations[range.clone()])?)
        });
        let Some(work) = work.filter(|&n| {
            n <= self
                .limits
                .max_operators
                .saturating_sub(self.page_convex_clip_work)
        }) else {
            return Ok(None);
        };
        self.charge_convex_clip_work(work)?;
        let Ok(matrix) = page_geometry.transform.concatenate(ctm) else {
            return Ok(None);
        };
        let mut owned = Vec::with_capacity(n);
        for operation in &mut operations[range] {
            owned.push(Operation {
                operator: std::mem::take(&mut operation.operator),
                operands: std::mem::take(&mut operation.operands),
                index: operation.index,
                inline_image_digest: operation.inline_image_digest,
            });
        }
        Ok(FrozenPath::new(owned, matrix, origin, even_odd).map(Arc::new))
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_operation(
        &mut self,
        operation: &Operation,
        stream: ObjectRef,
        page: PageId,
        page_geometry: PageGeometry,
        resources: &Resources,
        state: &mut InterpreterState,
        form_depth: usize,
    ) -> Result<()> {
        match operation.operator.as_slice() {
            b"BI" => {
                self.note_unexamined_image(page_geometry, state)?;
                let bounds =
                    image_paint_bounds(page_geometry, state).or(state.graphics.form_paint_bounds);
                let payload = operation
                    .inline_image_digest
                    .as_ref()
                    .map(<[u8; 32]>::as_slice);
                let identity = paint_identity(
                    NonTextPaintKind::InlineImage,
                    page_geometry,
                    operation,
                    bounds,
                    payload,
                );
                let shape = paint_shape(NonTextPaintKind::InlineImage, operation, payload);
                self.record_non_text_paint(
                    page,
                    stream,
                    operation,
                    bounds,
                    NonTextPaintKind::InlineImage,
                    identity,
                    shape,
                );
            }
            b"sh" => {
                let bounds = state.graphics.form_paint_bounds;
                let payload = self.shading_paint_data_identity(resources, operation);
                let payload = payload.as_ref().map(<[u8; 32]>::as_slice);
                let identity = paint_identity(
                    NonTextPaintKind::Shading,
                    page_geometry,
                    operation,
                    bounds,
                    payload,
                );
                let shape = paint_shape(NonTextPaintKind::Shading, operation, payload);
                self.record_non_text_paint(
                    page,
                    stream,
                    operation,
                    bounds,
                    NonTextPaintKind::Shading,
                    identity,
                    shape,
                );
            }
            b"BMC" | b"BDC" => {
                if state.marked_stack.len() >= self.limits.max_nesting_depth
                    || state.marked_overflow > 0
                {
                    state.marked_overflow = state.marked_overflow.saturating_add(1);
                    for index in state.marked_stack.iter().flatten() {
                        self.marked_content[*index].complete = false;
                    }
                } else {
                    let mcid = match operation.operands.as_slice() {
                        [Operand::Name(_), Operand::Dictionary(properties)]
                            if operation.operator == b"BDC" =>
                        {
                            let mut values = properties.iter().filter(|(key, _)| key == b"MCID");
                            match (values.next(), values.next()) {
                                (Some((_, Operand::Number(value))), None)
                                    if value.is_finite()
                                        && *value >= 0.0
                                        && *value <= f64::from(u32::MAX)
                                        && value.fract() == 0.0 =>
                                {
                                    Some(*value as u32)
                                }
                                _ => None,
                            }
                        }
                        _ => None,
                    };
                    let index = mcid.and_then(|mcid| {
                        if !self.retain_marked_content {
                            return None;
                        }
                        let index = self.marked_content.len();
                        self.marked_content.push(MarkedContent {
                            page,
                            form: state.content_form,
                            mcid,
                            glyph_range: self.glyphs.len()..self.glyphs.len(),
                            complete: true,
                        });
                        Some(index)
                    });
                    state.marked_stack.push(index);
                }
            }
            b"EMC" => {
                if state.marked_overflow > 0 {
                    state.marked_overflow -= 1;
                } else if let Some(Some(index)) = state.marked_stack.pop() {
                    self.marked_content[index].glyph_range.end = self.glyphs.len();
                    self.marked_content[index].complete &= operation.operands.is_empty();
                }
            }
            b"q" => {
                no_operands(operation)?;
                self.start_text_run(state);
                if state.graphics_stack.len() >= self.limits.max_nesting_depth {
                    return Err(Error::LimitExceeded {
                        resource: "graphics-state stack depth",
                        limit: self.limits.max_nesting_depth,
                    });
                }
                state.graphics_stack.push(state.graphics.clone());
            }
            b"Q" => {
                no_operands(operation)?;
                self.start_text_run(state);
                state.graphics = state
                    .graphics_stack
                    .pop()
                    .ok_or_else(|| operation_error(operation, "graphics-state stack underflow"))?;
            }
            b"cm" => {
                self.start_text_run(state);
                let [a, b, c, d, e, f] = number_operands(operation)?;
                let matrix = Matrix::new(a, b, c, d, e, f)?;
                state.graphics.ctm = state.graphics.ctm.concatenate(matrix)?;
                state.graphics.paint_ctm =
                    state.graphics.paint_ctm.then(MatrixBounds::from(matrix));
            }
            b"w" => {
                let width = one_number(operation)?;
                if width < 0.0 {
                    return Err(operation_error(
                        operation,
                        "line width must be non-negative",
                    ));
                }
                state.graphics.line_width = width;
            }
            b"M" => {
                let limit = one_number(operation)?;
                if limit < 1.0 {
                    return Err(operation_error(
                        operation,
                        "miter limit must be at least one",
                    ));
                }
                state.graphics.miter_limit = limit;
            }
            b"J" | b"j" => {
                if ![0.0, 1.0, 2.0].contains(&one_number(operation)?) {
                    return Err(operation_error(
                        operation,
                        "invalid stroke cap or join style",
                    ));
                }
            }
            b"m" => {
                let [x, y] = number_operands(operation)?;
                state
                    .current_path
                    .paint_bounds
                    .include(paint_bounds::point_bounds(
                        page_geometry,
                        state.graphics.paint_ctm,
                        x,
                        y,
                    ));
                let point = path_point(page_geometry, state.graphics.ctm, x, y)?;
                state.current_path.move_to(point);
            }
            b"l" => {
                let [x, y] = number_operands(operation)?;
                state
                    .current_path
                    .paint_bounds
                    .include(paint_bounds::point_bounds(
                        page_geometry,
                        state.graphics.paint_ctm,
                        x,
                        y,
                    ));
                let point = path_point(page_geometry, state.graphics.ctm, x, y)?;
                self.ensure_path_segment_capacity(state, 1)?;
                state.current_path.line_to(point).map_err(|_| {
                    operation_error(operation, "path line segment has no current point")
                })?;
            }
            b"c" => {
                let [x1, y1, x2, y2, x, y] = number_operands(operation)?;
                // A cubic lies in its control-point hull. The current point is
                // already retained in page coordinates, even across CTM changes.
                for [x, y] in [[x1, y1], [x2, y2], [x, y]] {
                    state
                        .current_path
                        .paint_bounds
                        .include(paint_bounds::point_bounds(
                            page_geometry,
                            state.graphics.paint_ctm,
                            x,
                            y,
                        ));
                }
                let control1 = path_point(page_geometry, state.graphics.ctm, x1, y1)?;
                let control2 = path_point(page_geometry, state.graphics.ctm, x2, y2)?;
                let point = path_point(page_geometry, state.graphics.ctm, x, y)?;
                state
                    .current_path
                    .curve_to([control1, control2, point])
                    .map_err(|_| operation_error(operation, "path curve has no current point"))?;
            }
            b"v" | b"y" => {
                let [cx, cy, x, y] = number_operands(operation)?;
                // The omitted control is the retained start (v) or end (y).
                for [x, y] in [[cx, cy], [x, y]] {
                    state
                        .current_path
                        .paint_bounds
                        .include(paint_bounds::point_bounds(
                            page_geometry,
                            state.graphics.paint_ctm,
                            x,
                            y,
                        ));
                }
                let point = path_point(page_geometry, state.graphics.ctm, x, y)?;
                let control = path_point(page_geometry, state.graphics.ctm, cx, cy)?;
                let from = state.current_path.current_point.unwrap_or(control);
                let controls = if operation.operator == b"v" {
                    [from, control, point]
                } else {
                    [control, point, point]
                };
                state
                    .current_path
                    .curve_to(controls)
                    .map_err(|_| operation_error(operation, "path curve has no current point"))?;
            }
            b"h" => {
                no_operands(operation)?;
                self.ensure_path_segment_capacity(state, 1)?;
                state.current_path.close().map_err(|_| {
                    operation_error(operation, "path close operation has no current subpath")
                })?;
            }
            b"re" => {
                let [x, y, width, height] = number_operands(operation)?;
                state
                    .current_path
                    .paint_bounds
                    .include(paint_bounds::rectangle_bounds(
                        page_geometry,
                        state.graphics.paint_ctm,
                        x,
                        y,
                        width,
                        height,
                    ));
                let (corners, rectangle, certainty) = transformed_rectangle_path(
                    page_geometry,
                    state.graphics.ctm,
                    x,
                    y,
                    width,
                    height,
                )?;
                self.ensure_path_segment_capacity(state, 4)?;
                state
                    .current_path
                    .append_rectangle(corners, rectangle, certainty);
            }
            b"W" | b"W*" => {
                no_operands(operation)?;
                state.current_path.clip_pending = true;
                state.current_path.clip_even_odd = operation.operator == b"W*";
            }
            b"S" => {
                no_operands(operation)?;
                self.finish_path(operation, stream, page, page_geometry, state, true, false)?;
            }
            b"s" => {
                no_operands(operation)?;
                self.finish_path(operation, stream, page, page_geometry, state, true, true)?;
            }
            b"B" | b"B*" => {
                no_operands(operation)?;
                self.finish_path(operation, stream, page, page_geometry, state, true, false)?;
            }
            b"b" | b"b*" => {
                no_operands(operation)?;
                self.finish_path(operation, stream, page, page_geometry, state, true, true)?;
            }
            b"f" | b"F" | b"f*" | b"n" => {
                no_operands(operation)?;
                self.finish_path(operation, stream, page, page_geometry, state, false, false)?;
            }
            b"BT" => {
                no_operands(operation)?;
                self.start_text_run(state);
                if state.in_text {
                    return Err(operation_error(operation, "nested text object"));
                }
                state.in_text = true;
                state.text_matrix = Matrix::IDENTITY;
                state.text_line_matrix = Matrix::IDENTITY;
            }
            b"ET" => {
                no_operands(operation)?;
                self.start_text_run(state);
                require_text_object(operation, state)?;
                state.in_text = false;
            }
            b"Tf" => {
                let (name, size) = name_and_number(operation)?;
                if size != state.graphics.font_size {
                    self.start_text_run(state);
                }
                if size == 0.0 {
                    return Err(operation_error(operation, "font size must be non-zero"));
                }
                let font = resources.fonts.entries.get(name).ok_or_else(|| {
                    operation_error(
                        operation,
                        &format!(
                            "font resource /{} is not defined",
                            String::from_utf8_lossy(name)
                        ),
                    )
                })?;
                let key = BoundFontKey::Resource {
                    name: name.to_vec(),
                    scope_id: resources.fonts.scope_id,
                };
                state.graphics.font = Some(self.bind_font(key, Arc::clone(font))?);
                state.graphics.font_size = size;
            }
            b"Tm" => {
                require_text_object(operation, state)?;
                self.start_text_run(state);
                let [a, b, c, d, e, f] = number_operands(operation)?;
                let matrix = Matrix::new(a, b, c, d, e, f)?;
                state.text_matrix = matrix;
                state.text_line_matrix = matrix;
            }
            b"Td" => {
                require_text_object(operation, state)?;
                self.start_text_run(state);
                let [x, y] = number_operands(operation)?;
                move_text_line(state, x, y)?;
            }
            b"TD" => {
                require_text_object(operation, state)?;
                self.start_text_run(state);
                let [x, y] = number_operands(operation)?;
                state.graphics.leading = -y;
                move_text_line(state, x, y)?;
            }
            b"T*" => {
                require_text_object(operation, state)?;
                self.start_text_run(state);
                no_operands(operation)?;
                move_text_line(state, 0.0, -state.graphics.leading)?;
            }
            b"TL" => {
                state.graphics.leading = one_number(operation)?;
            }
            b"Tc" => {
                self.start_text_run(state);
                state.graphics.character_spacing = one_number(operation)?;
            }
            b"Tw" => {
                self.start_text_run(state);
                state.graphics.word_spacing = one_number(operation)?;
            }
            b"Tz" => {
                self.start_text_run(state);
                let percent = one_number(operation)?;
                state.graphics.horizontal_scale_percent = percent;
                state.graphics.horizontal_scale = percent / 100.0;
            }
            b"Ts" => {
                self.start_text_run(state);
                state.graphics.rise = one_number(operation)?;
            }
            b"Tr" => {
                state.graphics.render_mode = render_mode(one_number(operation)?, operation)?;
            }
            b"gs" => {
                self.start_text_run(state);
                self.apply_ext_gstate(operation, resources, state)?;
            }
            b"Tj" => {
                require_text_object(operation, state)?;
                let bytes = one_string(operation)?;
                self.show_text(
                    bytes,
                    operation,
                    stream,
                    page,
                    page_geometry,
                    resources,
                    state,
                )?;
            }
            b"TJ" => {
                require_text_object(operation, state)?;
                self.show_text_array(operation, stream, page, page_geometry, resources, state)?;
            }
            b"'" => {
                require_text_object(operation, state)?;
                self.start_text_run(state);
                let bytes = one_string(operation)?;
                move_text_line(state, 0.0, -state.graphics.leading)?;
                self.show_text(
                    bytes,
                    operation,
                    stream,
                    page,
                    page_geometry,
                    resources,
                    state,
                )?;
            }
            b"\"" => {
                require_text_object(operation, state)?;
                self.start_text_run(state);
                let (word_spacing, character_spacing, bytes) = quote_operands(operation)?;
                state.graphics.word_spacing = word_spacing;
                state.graphics.character_spacing = character_spacing;
                move_text_line(state, 0.0, -state.graphics.leading)?;
                self.show_text(
                    bytes,
                    operation,
                    stream,
                    page,
                    page_geometry,
                    resources,
                    state,
                )?;
            }
            b"Do" => {
                let name = one_name(operation)?;
                self.start_text_run(state);
                let glyph_start = self.glyphs.len();
                let vector_line_start = self.vector_lines.len();
                let marked_start = self.marked_content.len();
                let issue_start = self.issues.len();
                let paint_start = self.non_text_paint_bounds.len();
                let render_order = self.render_order;
                let result = self.invoke_xobject(
                    name,
                    operation,
                    stream,
                    page,
                    page_geometry,
                    resources,
                    state,
                    form_depth,
                );
                match result {
                    Ok(()) => {
                        self.start_text_run(state);
                    }
                    Err(XObjectFailure {
                        error: error @ (Error::Unsupported(_) | Error::Unresolved(_)),
                        bounds,
                    }) => {
                        self.glyphs.truncate(glyph_start);
                        self.vector_lines.truncate(vector_line_start);
                        self.marked_content.truncate(marked_start);
                        self.displacements.truncate(glyph_start);
                        for index in state.marked_stack.iter().flatten() {
                            self.marked_content[*index].complete = false;
                        }
                        // A clip gap reported inside the failed invocation is
                        // discarded with its issue, so the same clip later on
                        // the page must be able to report it again.
                        for issue in &self.issues[issue_start..] {
                            if let ExtractionScope::PageGlyphGap {
                                page: gap_page,
                                paint_index: None,
                                ..
                            } = issue.scope()
                            {
                                self.unsupported_clip_reported
                                    .remove(&(gap_page, issue.description().to_owned()));
                            }
                        }
                        self.issues.truncate(issue_start);
                        self.render_order = render_order;
                        // Partial effects of a failed invocation are replaced by
                        // one opaque operation, retaining its caller provenance.
                        self.non_text_paint_bounds.truncate(paint_start);
                        self.start_text_run(state);
                        self.record_non_text_paint(
                            page,
                            stream,
                            operation,
                            bounds,
                            NonTextPaintKind::Opaque,
                            None,
                            None,
                        );
                        self.issues.push(ExtractionIssue::from_error(
                            ExtractionScope::PageGlyphGap {
                                page,
                                retained_before: glyph_start,
                                paint_index: bounds.map(|_| paint_start),
                            },
                            error,
                        )?);
                    }
                    Err(failure) => return Err(failure.error),
                }
            }
            b"BX" => {
                no_operands(operation)?;
                state.compatibility_depth =
                    state
                        .compatibility_depth
                        .checked_add(1)
                        .ok_or(Error::LimitExceeded {
                            resource: "compatibility-section depth",
                            limit: self.limits.max_nesting_depth,
                        })?;
                if state.compatibility_depth > self.limits.max_nesting_depth {
                    return Err(Error::LimitExceeded {
                        resource: "compatibility-section depth",
                        limit: self.limits.max_nesting_depth,
                    });
                }
            }
            b"EX" => {
                no_operands(operation)?;
                state.compatibility_depth = state
                    .compatibility_depth
                    .checked_sub(1)
                    .ok_or_else(|| operation_error(operation, "compatibility-section underflow"))?;
            }
            operator if is_ignored_operator(operator) || state.compatibility_depth > 0 => {}
            _ => {
                return Err(Error::Unsupported(format!(
                    "content operator {} at index {}",
                    String::from_utf8_lossy(&operation.operator),
                    operation.index
                )));
            }
        }
        Ok(())
    }
}

/// Image dictionary keys that determine decoded image pixels and masks.
const IMAGE_IDENTITY_KEYS: &[&[u8]] = &[
    b"Width",
    b"Height",
    b"BitsPerComponent",
    b"ColorSpace",
    b"Decode",
    b"DecodeParms",
    b"Filter",
    b"ImageMask",
    b"Mask",
    b"SMask",
    b"Intent",
];

/// Bound on decoded bytes hashed for one paint identity.
const MAX_PAINT_HASH_BYTES: usize = 64 * 1024 * 1024;
const MAX_PAINT_HASH_DEPTH: usize = 16;

impl Extraction<'_> {
    #[allow(clippy::too_many_arguments)]
    fn record_non_text_paint(
        &mut self,
        page: PageId,
        stream: ObjectRef,
        operation: &Operation,
        bounds: Option<Rect>,
        kind: NonTextPaintKind,
        identity: Option<String>,
        shape: Option<String>,
    ) {
        // Every record is charged by the existing global operator budget.
        self.non_text_paint_bounds.push(NonTextPaint {
            page,
            render_order: self.render_order,
            bounds,
            content_stream: stream,
            operator_index: operation.index,
            kind,
            identity,
            shape,
        });
    }

    /// Hashes one resolved PDF value for a paint identity.
    ///
    /// References are resolved; streams contribute a bounded decoded byte
    /// sequence. Anything beyond the depth or byte bound makes the identity
    /// unavailable instead of guessing equality.
    fn hash_paint_object(
        &self,
        value: &PdfObject,
        hasher: &mut IdentityHasher,
        depth: usize,
        active: &mut HashSet<ObjectRef>,
        bytes: &mut usize,
    ) -> Option<()> {
        if depth > MAX_PAINT_HASH_DEPTH {
            return None;
        }
        match value {
            PdfObject::Null => hasher.u8(0),
            PdfObject::Boolean(value) => {
                hasher.u8(1);
                hasher.u8(u8::from(*value));
            }
            PdfObject::Integer(value) => {
                hasher.u8(2);
                hasher.f64(*value as f64);
            }
            PdfObject::Real(value) => {
                hasher.u8(3);
                hasher.f64(*value);
            }
            PdfObject::Name(value) => {
                hasher.u8(4);
                hasher.bytes(value);
            }
            PdfObject::String(value) => {
                hasher.u8(5);
                hasher.bytes(value);
            }
            PdfObject::Array(values) => {
                hasher.u8(6);
                hasher.u64(values.len() as u64);
                for value in values {
                    self.hash_paint_object(value, hasher, depth + 1, active, bytes)?;
                }
            }
            PdfObject::Dictionary(dictionary) => {
                hasher.u8(7);
                self.hash_paint_dictionary(dictionary, hasher, depth + 1, active, bytes)?;
            }
            PdfObject::Stream(dictionary) => {
                hasher.u8(8);
                self.hash_paint_dictionary(dictionary, hasher, depth + 1, active, bytes)?;
            }
            PdfObject::Reference(reference) => {
                if !active.insert(*reference) {
                    return None;
                }
                let result = (|| {
                    let resolved = self.pdf.resolve(*reference).ok()?;
                    if let PdfObject::Stream(dictionary) = &resolved {
                        hasher.u8(9);
                        self.hash_paint_dictionary(dictionary, hasher, depth + 1, active, bytes)?;
                        let decoded = self.pdf.decoded_stream(*reference).ok()?;
                        *bytes = bytes.checked_add(decoded.bytes.len())?;
                        if *bytes > MAX_PAINT_HASH_BYTES {
                            return None;
                        }
                        hasher.bytes(&decoded.bytes);
                    } else {
                        self.hash_paint_object(&resolved, hasher, depth + 1, active, bytes)?;
                    }
                    Some(())
                })();
                active.remove(reference);
                result?;
            }
        }
        Some(())
    }

    fn hash_paint_dictionary(
        &self,
        dictionary: &PdfDict,
        hasher: &mut IdentityHasher,
        depth: usize,
        active: &mut HashSet<ObjectRef>,
        bytes: &mut usize,
    ) -> Option<()> {
        if depth > MAX_PAINT_HASH_DEPTH {
            return None;
        }
        let image = dictionary
            .get(b"Subtype".as_slice())
            .and_then(|value| match value {
                PdfObject::Name(name) => Some(name.as_slice() == b"Image"),
                _ => None,
            })
            .unwrap_or(false);
        let selected = dictionary
            .iter()
            .filter(|(key, _)| !image || IMAGE_IDENTITY_KEYS.contains(&key.as_slice()))
            .collect::<Vec<_>>();
        hasher.u64(selected.len() as u64);
        for (key, value) in selected {
            hasher.bytes(key);
            self.hash_paint_object(value, hasher, depth + 1, active, bytes)?;
        }
        Some(())
    }

    fn image_paint_data_identity(&self, reference: ObjectRef) -> Option<[u8; 32]> {
        // Decoded bytes are stable across lossless recompression; when a
        // filter cannot be decoded, the raw stream is still an exact, if
        // stricter, identity.
        let (dictionary, data, decoded) = if let Ok(decoded) = self.pdf.decoded_stream(reference) {
            (decoded.dictionary, decoded.bytes, true)
        } else {
            let raw = self.pdf.raw_stream(reference).ok()?;
            (raw.dictionary, raw.bytes, false)
        };
        if data.len() > MAX_PAINT_HASH_BYTES {
            return None;
        }
        let mut hasher = IdentityHasher::new();
        hasher.raw(b"image-paint-v1");
        hasher.u8(u8::from(decoded));
        let mut active = HashSet::new();
        active.insert(reference);
        let mut bytes = data.len();
        self.hash_paint_dictionary(&dictionary, &mut hasher, 0, &mut active, &mut bytes)?;
        hasher.bytes(&data);
        Some(hasher.finish_bytes())
    }

    fn shading_paint_data_identity(
        &self,
        resources: &Resources,
        operation: &Operation,
    ) -> Option<[u8; 32]> {
        let name = one_name(operation).ok()?;
        let shading = resources.shadings.entries.get(name)?;
        let mut hasher = IdentityHasher::new();
        hasher.raw(b"shading-paint-v1");
        let mut active = HashSet::new();
        let mut bytes = 0;
        self.hash_paint_object(shading, &mut hasher, 0, &mut active, &mut bytes)?;
        Some(hasher.finish_bytes())
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_path(
        &mut self,
        operation: &Operation,
        stream: ObjectRef,
        page: PageId,
        page_geometry: PageGeometry,
        state: &mut InterpreterState,
        stroke: bool,
        close: bool,
    ) -> Result<()> {
        if close {
            self.ensure_path_segment_capacity(state, 1)?;
            state.current_path.close().map_err(|_| {
                operation_error(operation, "path close operation has no current subpath")
            })?;
        }

        if operation.operator != b"n" && state.current_path.drawn_subpaths != 0 {
            let bounds = path_paint_bounds(page_geometry, state, stroke)
                .or(state.graphics.form_paint_bounds);
            let payload = path_paint_payload(&state.current_path, operation, state, None);
            let identity = paint_identity(
                NonTextPaintKind::Path,
                page_geometry,
                operation,
                bounds,
                Some(&payload),
            );
            let origin = state.current_path.subpath_starts.first().copied();
            let shape_payload = path_paint_payload(&state.current_path, operation, state, origin);
            let shape = paint_shape(NonTextPaintKind::Path, operation, Some(&shape_payload));
            self.record_non_text_paint(
                page,
                stream,
                operation,
                bounds,
                NonTextPaintKind::Path,
                identity,
                shape,
            );
        }

        let mut incoming_certainty = ClipCertainty::Unproven;
        let mut legacy_rectangle_uncertain = false;
        // Keep the outward control-point bound for every unsupported path.
        // Exact witness and orthogonal upgrades below stay authoritative; a
        // remaining refusal still retains this sound superset.
        let unsupported_clip_bounds = state.current_path.unsupported_clip_bounds();
        let mut clip_update = if state.current_path.clip_pending {
            if state.current_path.has_unsupported_segments {
                Some(state.graphics.clip_region.intersect_unsupported(format!(
                    "curved clipping path at content operator index {}",
                    operation.index
                )))
            } else {
                state.graphics.clip_region.downgrade_unaffordable_polygon(
                    self.limits
                        .max_operators
                        .saturating_sub(self.page_convex_clip_work),
                );
                self.charge_convex_clip_work(state.graphics.clip_region.work())?;
                let rectangle = state.current_path.clipping_rectangle().or_else(|| {
                    state
                        .current_path
                        .prepaid_split_start_rectangle(
                            &mut self.page_convex_clip_work,
                            self.limits.max_operators,
                        )
                        .map(|rectangle| (rectangle, ClipCertainty::Exact))
                });
                if let Some((rectangle, certainty)) = rectangle {
                    // Only strict rectangle witnesses authorize a new concave
                    // intersection; approximate matches do not gain that witness.
                    incoming_certainty = certainty;
                    legacy_rectangle_uncertain = certainty != ClipCertainty::Exact;
                    Some(
                        state
                            .graphics
                            .rectangle_clip_update(rectangle, incoming_certainty),
                    )
                } else if state.current_path.drawn_subpaths == 2 {
                    // Two fixed-size proofs and their classification/copy cost
                    // share the same document-wide clipping work ceiling.
                    self.charge_convex_clip_work(32)?;
                    if state.current_path.segments.len() == 10
                        && state.graphics.clip_certainty == ClipCertainty::Exact
                        && state.current_path.primitive_certainty == ClipCertainty::Exact
                        && matches!(
                            &state.graphics.clip_region,
                            ClipRegion::Unbounded | ClipRegion::Rectangle(_)
                        )
                    {
                        self.charge_convex_clip_work(SeparatedCutout::PROOF_WORK)?;
                        Some(match state.current_path.clipping_separated_cutout() {
                            Some(clip) => {
                                incoming_certainty = ClipCertainty::Exact;
                                state.graphics.clip_region.intersect_separated_cutout(clip)
                            },
                            None => state.graphics.clip_region.intersect_unsupported(format!(
                                "non-rectangular clipping path is not a certified convex quadrilateral at content operator index {}", operation.index
                            )),
                        })
                    } else {
                        Some(match state.current_path.clipping_rectangle_pair() {
                        Some(parts) => {
                            incoming_certainty = state.current_path.primitive_certainty;
                            state.graphics.clip_region.intersect_rectangle_pair(parts)
                        },
                        None => state.graphics.clip_region.intersect_unsupported(format!(
                            "non-rectangular clipping path is not a certified convex quadrilateral at content operator index {}", operation.index
                        )),
                    })
                    }
                } else if state.current_path.drawn_subpaths == 1
                    && state.current_path.segments.len() == 6
                    && state.graphics.clip_certainty == ClipCertainty::Exact
                    && state.current_path.primitive_certainty == ClipCertainty::Exact
                    && matches!(
                        &state.graphics.clip_region,
                        ClipRegion::Unbounded | ClipRegion::Rectangle(_)
                    )
                {
                    // Only these prior regions can use the completed proof.
                    // Other compositions keep the ordinary refusal and fee.
                    self.charge_convex_clip_work(RectangularCutout::PROOF_WORK)?;
                    Some(match state.current_path.clipping_corner_cutout() {
                        Some(clip) => {
                            incoming_certainty = ClipCertainty::Exact;
                            state.graphics.clip_region.intersect_rectangular_cutout(clip)
                        },
                        None => state.graphics.clip_region.intersect_unsupported(format!(
                            "non-rectangular clipping path is not a certified convex quadrilateral at content operator index {}", operation.index
                        )),
                    })
                } else if state.current_path.drawn_subpaths == 1
                    && state.current_path.segments.len() == 8
                    && state.graphics.clip_certainty == ClipCertainty::Exact
                    && state.current_path.primitive_certainty == ClipCertainty::Exact
                    && matches!(
                        &state.graphics.clip_region,
                        ClipRegion::Unbounded | ClipRegion::Rectangle(_)
                    )
                {
                    // Retain the ordinary nonrectangular proof charge; the
                    // new fixed proof shares the same document-wide ceiling.
                    self.charge_convex_clip_work(16)?;
                    self.charge_convex_clip_work(RectangularCutout::EDGE_PROOF_WORK)?;
                    Some(match state.current_path.clipping_edge_notch() {
                        Some(clip)=>{
                            incoming_certainty=ClipCertainty::Exact;
                            state.graphics.clip_region.intersect_rectangular_cutout(clip)
                        },
                        None=>state.graphics.clip_region.intersect_unsupported(format!(
                            "non-rectangular clipping path is not a certified convex quadrilateral at content operator index {}",operation.index
                        )),
                    })
                } else {
                    self.charge_convex_clip_work(16)?;
                    Some(match state.current_path.clipping_quad() {
                        Some(quad) => {
                            incoming_certainty = state.current_path.primitive_certainty;
                            state.graphics.clip_region.intersect_quad(quad)
                        },
                        None => state.graphics.clip_region.intersect_unsupported(format!(
                            "non-rectangular clipping path is not a certified convex quadrilateral at content operator index {}",
                            operation.index
                        )),
                    })
                }
            }
        } else {
            None
        };

        // Existing specialized proofs and their fees remain authoritative.
        // Optional generalization cannot consume an unaffordable proof: no
        // source scan/allocation is performed when the complete bound does
        // not fit, and the original unsupported outcome is retained.
        if let Some(ClipRegion::Unsupported(reason)) = &clip_update
            && state.graphics.clip_certainty == ClipCertainty::Exact
            && state.current_path.primitive_certainty == ClipCertainty::Exact
            && state.current_path.orthogonal_subpaths_closed()
            && matches!(
                &state.graphics.clip_region,
                ClipRegion::Unbounded | ClipRegion::Rectangle(_)
            )
            && let Some(work) = PendingOrthogonal::retention_work(state.current_path.segments.len())
                .filter(|&w| {
                    w <= self
                        .limits
                        .max_operators
                        .saturating_sub(self.page_convex_clip_work)
                })
        {
            self.charge_convex_clip_work(work)?;
            let pending = PendingOrthogonal::new(
                &state.current_path.segments,
                state.current_path.clip_even_odd,
                Arc::clone(reason),
                unsupported_clip_bounds,
            );
            let crop = match state.graphics.clip_region {
                ClipRegion::Rectangle(rect) => Some(rect),
                _ => None,
            };
            clip_update = Some(ClipRegion::PendingOrthogonal {
                pending: Arc::new(pending),
                crop,
            });
            incoming_certainty = ClipCertainty::Exact;
        }

        if let Some(ClipRegion::Unsupported(reason)) = &clip_update
            && matches!(state.graphics.clip_region, ClipRegion::Unbounded)
            && state.current_path.has_unsupported_segments
            && let Some(bounds) = unsupported_clip_bounds
            && let Some(curved) = state.current_path.curved_clip(
                state.current_path.clip_even_odd,
                bounds,
                Arc::clone(reason),
            )
        {
            clip_update = Some(ClipRegion::CurvedPolygon(Arc::new(curved)));
        }
        if let Some(ClipRegion::Unsupported(reason)) = &clip_update
            && !legacy_rectangle_uncertain
            && let Some(source) = state.current_path.witness_source.take()
        {
            let prior = match &state.graphics.clip_region {
                ClipRegion::Unbounded => Some((None, None)),
                ClipRegion::Rectangle(rect) => Some((None, Some(*rect))),
                ClipRegion::UnsupportedBounded(_, bounds) => Some((None, Some(*bounds))),
                ClipRegion::Witness { node, crop, .. } => Some((Some(Arc::clone(node)), *crop)),
                _ => None,
            };
            if let Some((parent, crop)) = prior
                && let Some(node) = PathWitness::new(
                    source,
                    parent,
                    Arc::clone(reason),
                    self.limits.max_nesting_depth,
                )
            {
                let previous = state.graphics.clip_region.bounds();
                let bounds = match (previous, unsupported_clip_bounds) {
                    (Some(previous), Some(next)) => Some(clipping::intersection(previous, next)),
                    (previous, next) => previous.or(next),
                };
                clip_update = Some(ClipRegion::Witness {
                    node: Arc::new(node),
                    crop,
                    bounds,
                });
                incoming_certainty = ClipCertainty::Exact;
            }
        }

        if let Some(ClipRegion::Unsupported(reason)) = &clip_update
            && matches!(state.graphics.clip_region, ClipRegion::Unbounded)
            && !state.current_path.has_unsupported_segments
            && let Some(bounds) = unsupported_clip_bounds
            && let Some(polygon) = PolygonClip::new(
                &state.current_path.segments,
                state.current_path.clip_even_odd,
                Some(bounds),
                Arc::clone(reason),
            )
        {
            clip_update = Some(ClipRegion::Polygon(Arc::new(polygon)));
        }
        if let Some(ClipRegion::Unsupported(reason)) = &clip_update
            && let Some(bounds) = unsupported_clip_bounds
        {
            clip_update = Some(
                state
                    .graphics
                    .clip_region
                    .intersect_unsupported_with_bounds(reason.to_string(), Some(bounds)),
            );
        }

        if stroke && !state.current_path.has_unsupported_segments {
            let width = transformed_line_width(
                page_geometry,
                state.graphics.ctm,
                state.graphics.line_width,
            )?;
            for segment in state.current_path.segments.iter().copied() {
                state.graphics.clip_region.downgrade_unaffordable_polygon(
                    self.limits
                        .max_operators
                        .saturating_sub(self.page_convex_clip_work),
                );
                self.charge_convex_clip_work(state.graphics.clip_region.work())?;
                if state.graphics.clip_region.segment_is_visible(segment) {
                    self.emit_vector_line(segment, width, operation, stream, page)?;
                }
            }
        }

        if let Some(clip_region) = clip_update {
            state.graphics.clip_certainty = state
                .graphics
                .combined_clip_certainty(incoming_certainty, &clip_region);
            state.graphics.clip_region = clip_region;
        }
        state.current_path.reset();
        Ok(())
    }

    fn emit_vector_line(
        &mut self,
        segment: PathSegment,
        width: f64,
        operation: &Operation,
        stream: ObjectRef,
        page: PageId,
    ) -> Result<()> {
        let delta_x = segment.to.x - segment.from.x;
        let delta_y = segment.to.y - segment.from.y;
        if deterministic_hypot(delta_x, delta_y) <= f64::EPSILON {
            return Ok(());
        }
        if self.vector_lines.len() >= self.limits.max_vector_lines {
            return Err(Error::LimitExceeded {
                resource: "vector line count",
                limit: self.limits.max_vector_lines,
            });
        }
        let id = u64::try_from(self.vector_lines.len())
            .map(VectorLineId)
            .map_err(|_| Error::LimitExceeded {
                resource: "vector line identifier address space",
                limit: usize::MAX,
            })?;
        let render_order = self.allocate_render_order()?;
        self.vector_lines.push(VectorLine {
            id,
            page,
            from: segment.from,
            to: segment.to,
            width,
            render_order,
            provenance: GlyphProvenance {
                content_stream: stream,
                operator_index: operation.index,
            },
        });
        Ok(())
    }

    fn allocate_render_order(&mut self) -> Result<u32> {
        let render_order = self.render_order;
        self.render_order = self
            .render_order
            .checked_add(1)
            .ok_or(Error::LimitExceeded {
                resource: "render-order address space",
                limit: u32::MAX as usize,
            })?;
        Ok(render_order)
    }

    fn activate_orthogonal_clip(&mut self, graphics: &mut GraphicsState) -> Result<()> {
        let ClipRegion::PendingOrthogonal { pending, crop } = &graphics.clip_region else {
            return Ok(());
        };
        let pending = Arc::clone(pending);
        let crop = *crop;
        let mut result = None;
        if let Some(cached) = pending.cached() {
            self.charge_convex_clip_work(128)?;
            result.clone_from(cached);
        } else if let Some(work) = OrthogonalGrid::preparation_work(pending.segments().len())
            .filter(|&w| {
                w <= self
                    .limits
                    .max_operators
                    .saturating_sub(self.page_convex_clip_work)
            })
        {
            self.charge_convex_clip_work(work)?;
            if let Some(prepared) = OrthogonalGrid::prepare(pending.segments()) {
                if let Some(work) = prepared.finish_work().filter(|&w| {
                    w <= self
                        .limits
                        .max_operators
                        .saturating_sub(self.page_convex_clip_work)
                }) {
                    self.charge_convex_clip_work(work)?;
                    result = prepared.finish(pending.even_odd()).map(Arc::new);
                    pending.cache(result.clone());
                }
            } else {
                pending.cache(None);
            }
        }
        graphics.clip_region = if let Some(grid) = result {
            if grid.is_empty() {
                ClipRegion::Empty
            } else {
                let bounds = grid.bounds();
                let crop = crop.map_or(bounds, |rect| clipping::intersection(bounds, rect));
                if clipping::empty(crop) {
                    ClipRegion::Empty
                } else {
                    ClipRegion::Orthogonal { grid, crop }
                }
            }
        } else {
            let reason = pending.reason();
            if crop.is_none()
                && let Some(bounds) = pending.bounds()
                && let Some(polygon) = PolygonClip::new(
                    pending.segments(),
                    pending.even_odd(),
                    Some(bounds),
                    Arc::clone(&reason),
                )
            {
                ClipRegion::Polygon(Arc::new(polygon))
            } else {
                match pending.bounds() {
                    Some(bounds) => {
                        let bounds =
                            crop.map_or(bounds, |crop| clipping::intersection(bounds, crop));
                        if clipping::empty(bounds) {
                            ClipRegion::Empty
                        } else {
                            ClipRegion::UnsupportedBounded(reason, bounds)
                        }
                    }
                    None => crop.map_or(ClipRegion::Unsupported(reason.clone()), |crop| {
                        ClipRegion::UnsupportedBounded(reason, crop)
                    }),
                }
            }
        };
        Ok(())
    }

    fn charge_convex_clip_work(&mut self, work: usize) -> Result<()> {
        self.page_convex_clip_work = self
            .page_convex_clip_work
            .checked_add(work)
            .filter(|total| *total <= self.limits.max_operators)
            .ok_or(Error::LimitExceeded {
                resource: "convex clipping work",
                limit: self.limits.max_operators,
            })?;
        Ok(())
    }

    fn ensure_path_segment_capacity(
        &self,
        state: &InterpreterState,
        additional: usize,
    ) -> Result<()> {
        if state.current_path.segments.len().saturating_add(additional)
            > self.limits.max_vector_lines
        {
            return Err(Error::LimitExceeded {
                resource: "path segment count",
                limit: self.limits.max_vector_lines,
            });
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn show_text(
        &mut self,
        bytes: &[u8],
        operation: &Operation,
        stream: ObjectRef,
        page: PageId,
        page_geometry: PageGeometry,
        _resources: &Resources,
        state: &mut InterpreterState,
    ) -> Result<()> {
        let font =
            state.graphics.font.as_ref().ok_or_else(|| {
                operation_error(operation, "text is shown before selecting a font")
            })?;
        let run = self.decode_font(font, bytes)?;
        if run.glyph_name_identity {
            self.glyph_name_identity_pages.insert(page);
        }
        for glyph in run.glyphs {
            self.emit_glyph(
                glyph,
                run.font_id,
                run.ascent,
                run.descent,
                run.font_hash.as_ref(),
                operation,
                stream,
                page,
                page_geometry,
                state,
            )?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn show_text_array(
        &mut self,
        operation: &Operation,
        stream: ObjectRef,
        page: PageId,
        page_geometry: PageGeometry,
        resources: &Resources,
        state: &mut InterpreterState,
    ) -> Result<()> {
        let [Operand::Array(items)] = operation.operands.as_slice() else {
            return Err(operation_error(
                operation,
                "expected one text-array operand",
            ));
        };
        let font =
            state.graphics.font.clone().ok_or_else(|| {
                operation_error(operation, "text is shown before selecting a font")
            })?;
        let writing_mode = self.decode_font(&font, &[])?.writing_mode;
        for item in items {
            match item {
                Operand::String(bytes) => self.show_text(
                    bytes,
                    operation,
                    stream,
                    page,
                    page_geometry,
                    resources,
                    state,
                )?,
                Operand::Number(adjustment) if adjustment.is_finite() => {
                    if *adjustment != 0.0 {
                        self.start_text_run(state);
                    }
                    let (offset_x, offset_y) = match writing_mode {
                        WritingMode::Horizontal => (
                            -(adjustment / 1000.0)
                                * state.graphics.font_size
                                * state.graphics.horizontal_scale,
                            0.0,
                        ),
                        WritingMode::Vertical => {
                            (0.0, -(adjustment / 1000.0) * state.graphics.font_size)
                        }
                    };
                    state.text_matrix = state
                        .text_matrix
                        .concatenate(Matrix::translation(offset_x, offset_y)?)?;
                }
                _ => {
                    return Err(operation_error(
                        operation,
                        "text arrays may contain only strings and numbers",
                    ));
                }
            }
        }
        Ok(())
    }

    /// Starts a new continuous text-space run on a reset or an unsupported
    /// path. A state whose first glyph arrives without a preceding reset (a
    /// page start or a restored graphics state) receives its run lazily in
    /// [`Self::emit_glyph`]. Exhausting the run address space is a hard limit
    /// so no glyph ever reuses a run identifier.
    fn start_text_run(&mut self, state: &mut InterpreterState) {
        if self.next_run == u32::MAX {
            self.run_overflow = true;
            state.text_run = u32::MAX;
            return;
        }
        state.text_run = self.next_run;
        self.next_run += 1;
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_glyph(
        &mut self,
        glyph: FontGlyph,
        font_id: FontId,
        ascent: f64,
        descent: f64,
        font_hash: Option<&FontProgramHash>,
        operation: &Operation,
        stream: ObjectRef,
        page: PageId,
        page_geometry: PageGeometry,
        state: &mut InterpreterState,
    ) -> Result<()> {
        let glyph_id = glyph.glyph_id;
        let is_vertical = glyph.vertical.is_some();
        let text = match glyph.mapping {
            UnicodeMapping::Mapped(text) => DecodedText::Mapped(text.into()),
            UnicodeMapping::Unmapped => DecodedText::Unmapped {
                font_hash: glyph
                    .identity
                    .or_else(|| font_hash.cloned())
                    .ok_or_else(|| {
                        operation_error(
                            operation,
                            "font code has no Unicode mapping or stable font identity",
                        )
                    })?,
                glyph_id,
            },
        };
        let scale = Matrix::new(
            state.graphics.font_size * state.graphics.horizontal_scale,
            0.0,
            0.0,
            state.graphics.font_size,
            0.0,
            state.graphics.rise,
        )?;
        let text_rendering = page_geometry
            .transform
            .concatenate(state.graphics.ctm)?
            .concatenate(state.text_matrix)?
            .concatenate(scale)?;
        let (left, bottom, right, top, direction_x, direction_y) =
            if let Some(vertical) = glyph.vertical {
                (
                    -vertical.origin_x_1000_em / 1000.0,
                    (descent - vertical.origin_y_1000_em) / 1000.0,
                    (glyph.width_1000_em - vertical.origin_x_1000_em) / 1000.0,
                    (ascent - vertical.origin_y_1000_em) / 1000.0,
                    0.0,
                    -1.0,
                )
            } else {
                (
                    0.0,
                    descent / 1000.0,
                    glyph.width_1000_em / 1000.0,
                    ascent / 1000.0,
                    1.0,
                    0.0,
                )
            };
        let bbox = transformed_rect(text_rendering, left, bottom, right, top)?;
        let (baseline_x, baseline_y) = text_rendering.transform_point(0.0, 0.0)?;
        let (direction_x, direction_y) =
            text_rendering.transform_vector(direction_x, direction_y)?;
        let direction = normalized_vector(direction_x, direction_y, operation)?;
        let (font_x, font_y) = text_rendering.transform_vector(0.0, 1.0)?;
        let effective_font_size = deterministic_hypot(font_x, font_y);
        if !effective_font_size.is_finite() || effective_font_size <= f64::EPSILON {
            return Err(operation_error(
                operation,
                "text transform produces a non-positive font size",
            ));
        }
        let id =
            u64::try_from(self.glyphs.len())
                .map(GlyphId)
                .map_err(|_| Error::LimitExceeded {
                    resource: "glyph identifier address space",
                    limit: usize::MAX,
                })?;
        self.activate_orthogonal_clip(&mut state.graphics)?;
        if let ClipRegion::Polygon(polygon) = &state.graphics.clip_region
            && polygon.work()
                > self
                    .limits
                    .max_operators
                    .saturating_sub(self.page_convex_clip_work)
        {
            // Polygon classification is metered per glyph; when the page's
            // clipping budget cannot fund the finer proof, fall back to the
            // sound bounded unsupported clip.
            state.graphics.clip_region =
                ClipRegion::UnsupportedBounded(polygon.reason().into(), polygon.bounds());
        }
        if let ClipRegion::CurvedPolygon(polygon) = &state.graphics.clip_region
            && polygon.work()
                > self
                    .limits
                    .max_operators
                    .saturating_sub(self.page_convex_clip_work)
        {
            state.graphics.clip_region =
                ClipRegion::UnsupportedBounded(polygon.reason().into(), polygon.bounds());
        }
        // A bounded unsupported clip still classifies each glyph against its
        // sound control-point bound. Only regions with no usable bound at all
        // reuse the first recorded uncertainty without another classification.
        let repeated_unbounded = match &state.graphics.clip_region {
            ClipRegion::Unsupported(reason) => Some(reason.to_string()),
            ClipRegion::Witness { node, .. } => Some(node.reason().to_string()),
            _ => None,
        }
        .filter(|reason| {
            self.unsupported_clip_reported
                .contains(&(page, reason.clone()))
        });
        let path_clip_status = if state.graphics.clip_region.bounded_outside(bbox) {
            GlyphPathClipStatus::Outside
        } else if repeated_unbounded.is_some() {
            GlyphPathClipStatus::PartiallyOutside
        } else {
            self.charge_convex_clip_work(state.graphics.clip_region.work())?;
            match match &state.graphics.clip_region {
                ClipRegion::Convex(clip) => clip.glyph_status_with_witness(
                    bbox,
                    &mut self.page_convex_clip_work,
                    self.limits.max_operators,
                ),
                ClipRegion::Witness { node, crop, .. } => node.glyph_status(
                    bbox,
                    *crop,
                    page,
                    &mut self.page_convex_clip_work,
                    self.limits.max_operators,
                ),
                other => other.glyph_status(bbox),
            } {
                Ok(status) => status,
                Err(Error::Unsupported(reason)) => {
                    // An unsupported clip makes visibility unknown, not the
                    // glyph's existence. Keep the glyph visible and record one
                    // page gap so the comparison still reports incompleteness.
                    if self
                        .unsupported_clip_reported
                        .insert((page, reason.clone()))
                    {
                        self.issues.push(ExtractionIssue::new(
                            ExtractionIssueKind::Unsupported,
                            ExtractionScope::PageGlyphGap {
                                page,
                                retained_before: self.glyphs.len(),
                                paint_index: None,
                            },
                            reason,
                        )?);
                    }
                    GlyphPathClipStatus::PartiallyOutside
                }
                Err(error) => return Err(error),
            }
        };
        let render_order = self.allocate_render_order()?;
        let raw_code = glyph.raw_code;
        let is_word_space = raw_code.as_slice() == b" ";
        self.glyphs.push(Glyph {
            id,
            text,
            raw_code: raw_code.into(),
            page,
            bbox,
            baseline: Vec2 {
                x: baseline_x,
                y: baseline_y,
            },
            direction,
            font_id,
            font_size: effective_font_size,
            render_order,
            render_mode: state.graphics.render_mode,
            crop_status: glyph_crop_status(bbox, page_geometry.crop_bounds),
            path_clip_status,
            provenance: GlyphProvenance {
                content_stream: stream,
                operator_index: operation.index,
            },
        });

        let word_spacing = if is_word_space {
            state.graphics.word_spacing
        } else {
            0.0
        };
        let (advance_x, advance_y) = if let Some(vertical) = glyph.vertical {
            (
                0.0,
                (vertical.displacement_y_1000_em / 1000.0) * state.graphics.font_size
                    + state.graphics.character_spacing
                    + word_spacing,
            )
        } else {
            (
                ((glyph.width_1000_em / 1000.0) * state.graphics.font_size
                    + state.graphics.character_spacing
                    + word_spacing)
                    * state.graphics.horizontal_scale,
                0.0,
            )
        };
        if state.text_run == u32::MAX {
            if self.next_run == u32::MAX {
                self.run_overflow = true;
                return Err(Error::LimitExceeded {
                    resource: "text run identifiers",
                    limit: u32::MAX as usize,
                });
            }
            state.text_run = self.next_run;
            self.next_run += 1;
        }
        if self.displacement_records >= self.limits.max_glyphs {
            return Err(Error::LimitExceeded {
                resource: "glyph displacement records",
                limit: self.limits.max_glyphs,
            });
        }
        self.displacement_records += 1;
        if self.retain_displacements {
            let raw_code = self
                .glyphs
                .last()
                .map(|last| last.raw_code.clone())
                .unwrap_or_default();
            self.displacements.push(GlyphDisplacement {
                glyph: id,
                page,
                raw_code,
                width_1000_em: glyph.width_1000_em,
                font_size: state.graphics.font_size,
                character_spacing: state.graphics.character_spacing,
                word_spacing_applied: word_spacing,
                horizontal_scale_percent: state.graphics.horizontal_scale_percent,
                horizontal_scale: state.graphics.horizontal_scale,
                rise: state.graphics.rise,
                horizontal: !is_vertical,
                run: state.text_run,
                text_matrix: [
                    state.text_matrix.a,
                    state.text_matrix.b,
                    state.text_matrix.c,
                    state.text_matrix.d,
                    state.text_matrix.e,
                    state.text_matrix.f,
                ],
                ctm: [
                    state.graphics.ctm.a,
                    state.graphics.ctm.b,
                    state.graphics.ctm.c,
                    state.graphics.ctm.d,
                    state.graphics.ctm.e,
                    state.graphics.ctm.f,
                ],
                page_transform: [
                    page_geometry.transform.a,
                    page_geometry.transform.b,
                    page_geometry.transform.c,
                    page_geometry.transform.d,
                    page_geometry.transform.e,
                    page_geometry.transform.f,
                ],
            });
        }
        state.text_matrix = state
            .text_matrix
            .concatenate(Matrix::translation(advance_x, advance_y)?)?;
        Ok(())
    }

    fn decode_font(&mut self, selection: &BoundFont, bytes: &[u8]) -> Result<DecodedRun> {
        let key = &selection.cache_key;

        if !self.font_cache.contains_key(key) {
            if self.font_cache.len() >= self.limits.max_fonts {
                return Err(Error::LimitExceeded {
                    resource: "loaded font count",
                    limit: self.limits.max_fonts,
                });
            }
            let remaining_bytes = self
                .limits
                .max_total_decoded_bytes
                .saturating_sub(self.decoded_bytes);
            let remaining_entries = self
                .limits
                .max_cmap_entries
                .saturating_sub(self.cmap_entries);
            let remaining_cid_width_entries = self
                .limits
                .max_cid_width_entries
                .saturating_sub(self.cid_width_entries);
            let loaded = self
                .font_decoder_cache
                .load(
                    selection.object.as_ref(),
                    FontDecoderLimits {
                        max_indirections: self.limits.max_nesting_depth,
                        max_simple_width_entries: 256,
                        max_cid_width_entries: remaining_cid_width_entries,
                        max_decoded_font_bytes: remaining_bytes,
                        cmap: CMapLimits {
                            max_entries: remaining_entries,
                            max_code_bytes: 4,
                            max_output_scalars: self.limits.max_string_bytes,
                        },
                    },
                )
                .map_err(|error| match error {
                    Error::LimitExceeded {
                        resource: "CID width entries",
                        ..
                    } => Error::LimitExceeded {
                        resource: "CID width entries",
                        limit: self.limits.max_cid_width_entries,
                    },
                    error => error,
                })?;
            self.account_decoded_bytes(loaded.decoded_font_bytes)?;
            self.account_cid_width_entries(loaded.cid_width_entries)?;
            self.cmap_entries = self
                .cmap_entries
                .checked_add(loaded.decoder.cmap_entry_count())
                .ok_or(Error::LimitExceeded {
                    resource: "ToUnicode CMap entries",
                    limit: self.limits.max_cmap_entries,
                })?;
            if self.cmap_entries > self.limits.max_cmap_entries {
                return Err(Error::LimitExceeded {
                    resource: "ToUnicode CMap entries",
                    limit: self.limits.max_cmap_entries,
                });
            }
            let id = FontId(self.next_font_id);
            self.next_font_id = self
                .next_font_id
                .checked_add(1)
                .ok_or(Error::LimitExceeded {
                    resource: "font identifier address space",
                    limit: u32::MAX as usize,
                })?;
            let external_font_hash = loaded
                .external_base_font
                .as_deref()
                .and_then(|base_font| {
                    self.external_font_identities
                        .and_then(|identities| identities.get(base_font))
                })
                .cloned();
            self.font_cache.insert(
                key.clone(),
                CachedFont {
                    id,
                    decoder: loaded.decoder,
                    identity_source: loaded.identity_source,
                    font_hash: external_font_hash,
                },
            );
        }

        let remaining_glyphs = self.limits.max_glyphs.saturating_sub(self.consumed_glyphs);
        let remaining_mapped_text_bytes = self
            .limits
            .max_total_decoded_bytes
            .saturating_sub(self.decoded_bytes);
        let (font_id, ascent, descent, writing_mode, glyphs) = {
            let cached = self.font_cache.get(key).ok_or_else(|| {
                Error::Unresolved("loaded font disappeared from the extraction cache".into())
            })?;
            (
                cached.id,
                cached.decoder.ascent_1000_em(),
                cached.decoder.descent_1000_em(),
                cached.decoder.writing_mode(),
                cached
                    .decoder
                    .decode(bytes, remaining_glyphs, remaining_mapped_text_bytes)?,
            )
        };
        let consumed_glyphs =
            self.consumed_glyphs
                .checked_add(glyphs.len())
                .ok_or(Error::LimitExceeded {
                    resource: "extracted glyph count",
                    limit: self.limits.max_glyphs,
                })?;
        if consumed_glyphs > self.limits.max_glyphs {
            return Err(Error::LimitExceeded {
                resource: "extracted glyph count",
                limit: self.limits.max_glyphs,
            });
        }
        self.consumed_glyphs = consumed_glyphs;
        let mapped_text_bytes = glyphs.iter().try_fold(0usize, |total, glyph| {
            let bytes = match &glyph.mapping {
                UnicodeMapping::Mapped(text) => text.len(),
                UnicodeMapping::Unmapped => 0,
            };
            total.checked_add(bytes).ok_or(Error::LimitExceeded {
                resource: "decoded Unicode text bytes",
                limit: remaining_mapped_text_bytes,
            })
        })?;
        let needs_program_identity = glyphs.iter().any(|glyph| {
            matches!(glyph.mapping, UnicodeMapping::Unmapped) && glyph.identity.is_none()
        });
        let glyph_name_identity = glyphs.iter().any(|glyph| {
            matches!(glyph.mapping, UnicodeMapping::Unmapped)
                && glyph
                    .identity
                    .as_ref()
                    .is_some_and(|hash| hash.identity_source() == GlyphIdentitySource::Name)
        });
        let mut loaded_identity = None;
        let font_hash = if needs_program_identity {
            let cached = self.font_cache.get(key).ok_or_else(|| {
                Error::Unresolved("loaded font disappeared from the extraction cache".into())
            })?;
            if let Some(hash) = &cached.font_hash {
                Some(hash.clone())
            } else if let Some(source) = &cached.identity_source {
                let identity = load_font_identity(
                    self.pdf,
                    source,
                    remaining_mapped_text_bytes.saturating_sub(mapped_text_bytes),
                )?;
                let hash = identity.hash.clone();
                loaded_identity = Some(identity);
                Some(hash)
            } else {
                None
            }
        } else {
            None
        };
        let decoded_identity_bytes = loaded_identity
            .as_ref()
            .map_or(0, |identity| identity.decoded_bytes);
        let decoded_bytes = mapped_text_bytes
            .checked_add(decoded_identity_bytes)
            .ok_or(Error::LimitExceeded {
                resource: "decoded font and Unicode text bytes",
                limit: remaining_mapped_text_bytes,
            })?;
        self.account_decoded_bytes(decoded_bytes)?;
        if let Some(identity) = loaded_identity {
            let cached = self.font_cache.get_mut(key).ok_or_else(|| {
                Error::Unresolved("loaded font disappeared from the extraction cache".into())
            })?;
            cached.font_hash = Some(identity.hash);
        }
        Ok(DecodedRun {
            font_id,
            font_hash,
            glyph_name_identity,
            ascent,
            descent,
            writing_mode,
            glyphs,
        })
    }

    fn bind_font(&mut self, key: BoundFontKey, object: Arc<PdfObject>) -> Result<Arc<BoundFont>> {
        let (key, object) = match object.as_ref() {
            PdfObject::Reference(reference) => {
                let terminal = self.pdf.terminal_reference(*reference)?;
                (
                    BoundFontKey::Reference(terminal),
                    Arc::new(PdfObject::Reference(terminal)),
                )
            }
            _ => (key, object),
        };
        if let Some(font) = self.bound_fonts.get(&key) {
            return Ok(Arc::clone(font));
        }
        let cache_key = match &key {
            BoundFontKey::Reference(reference) => FontCacheKey::Reference(*reference),
            BoundFontKey::Resource { scope_id, name } => FontCacheKey::ScopedResource {
                scope_id: *scope_id,
                name: name.clone(),
            },
            BoundFontKey::ExtGState(key) => FontCacheKey::ScopedExtGState(key.clone()),
        };
        let font = Arc::new(BoundFont { object, cache_key });
        self.bound_fonts.insert(key, Arc::clone(&font));
        Ok(font)
    }

    fn apply_ext_gstate(
        &mut self,
        operation: &Operation,
        resources: &Resources,
        state: &mut InterpreterState,
    ) -> Result<()> {
        let name = one_name(operation)?;
        let resource = resources.ext_gstates.entries.get(name).ok_or_else(|| {
            operation_error(
                operation,
                &format!(
                    "ExtGState resource /{} is not defined",
                    String::from_utf8_lossy(name)
                ),
            )
        })?;
        let key = match resource.as_ref() {
            PdfObject::Reference(reference) => {
                ExtGStateKey::Reference(self.pdf.terminal_reference(*reference)?)
            }
            _ => ExtGStateKey::Direct {
                scope_id: resources.ext_gstates.scope_id,
                name: name.to_vec(),
            },
        };
        if let Some(selection) = self.ext_gstate_selections.get(&key) {
            selection.apply(state);
            return Ok(());
        }
        let dictionary = self.dictionary_value(resource.as_ref(), "ExtGState resource")?;
        let line_width = dictionary
            .get(b"LW".as_slice())
            .map(|value| self.number_value(value, "ExtGState line width"))
            .transpose()?;
        if line_width.is_some_and(|width| width < 0.0) {
            return Err(operation_error(
                operation,
                "ExtGState line width must be non-negative",
            ));
        }
        let miter_limit = dictionary
            .get(b"ML".as_slice())
            .map(|value| self.number_value(value, "ExtGState miter limit"))
            .transpose()?;
        if miter_limit.is_some_and(|limit| limit < 1.0) {
            return Err(operation_error(
                operation,
                "ExtGState miter limit must be at least one",
            ));
        }
        for key in [b"LC", b"LJ"] {
            if let Some(value) = dictionary.get(key.as_slice())
                && ![0.0, 1.0, 2.0].contains(&self.number_value(value, "ExtGState stroke style")?)
            {
                return Err(operation_error(operation, "invalid ExtGState stroke style"));
            }
        }
        let stroke_adjustment = dictionary
            .get(b"SA".as_slice())
            .map(
                |value| match self.resolve_value(value, "ExtGState stroke adjustment")? {
                    PdfObject::Boolean(value) => Ok(value),
                    _ => Err(operation_error(
                        operation,
                        "ExtGState stroke adjustment must be boolean",
                    )),
                },
            )
            .transpose()?;
        let Some(font) = dictionary.get(b"Font".as_slice()) else {
            let selection = ExtGStateSelection {
                font: None,
                line_width,
                miter_limit,
                stroke_adjustment,
            };
            selection.apply(state);
            self.ext_gstate_selections.insert(key, selection);
            return Ok(());
        };
        let font = self.resolve_value(font, "ExtGState Font")?;
        let PdfObject::Array(values) = font else {
            return Err(operation_error(operation, "ExtGState Font is not an array"));
        };
        let [font, size] = values.as_slice() else {
            return Err(operation_error(
                operation,
                "ExtGState Font must contain a font and size",
            ));
        };
        let size = self.number_value(size, "ExtGState font size")?;
        if size == 0.0 {
            return Err(operation_error(
                operation,
                "ExtGState font size must be non-zero",
            ));
        }
        let font = self.bind_font(BoundFontKey::ExtGState(key.clone()), Arc::new(font.clone()))?;
        let selection = ExtGStateSelection {
            font: Some((font, size)),
            line_width,
            miter_limit,
            stroke_adjustment,
        };
        selection.apply(state);
        self.ext_gstate_selections.insert(key, selection);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn invoke_xobject(
        &mut self,
        name: &[u8],
        operation: &Operation,
        stream: ObjectRef,
        page: PageId,
        page_geometry: PageGeometry,
        resources: &Resources,
        state: &InterpreterState,
        form_depth: usize,
    ) -> std::result::Result<(), XObjectFailure> {
        let object = resources.xobjects.entries.get(name).ok_or_else(|| {
            operation_error(
                operation,
                &format!(
                    "XObject resource /{} is not defined",
                    String::from_utf8_lossy(name)
                ),
            )
        })?;
        let reference = match object.as_ref() {
            PdfObject::Reference(reference) => *reference,
            PdfObject::Stream(_) => {
                return Err(Error::Unsupported(
                    "direct Form XObject streams cannot retain object provenance".into(),
                )
                .into());
            }
            _ => {
                return Err(operation_error(
                    operation,
                    "XObject resource is not a stream reference",
                )
                .into());
            }
        };
        let xobject = self.cached_xobject(reference)?;
        if matches!(xobject.kind, CachedXObjectKind::Image) {
            self.note_unexamined_image(page_geometry, state)?;
            let bounds =
                image_paint_bounds(page_geometry, state).or(state.graphics.form_paint_bounds);
            let payload = xobject.image_identity.as_ref().map(<[u8; 32]>::as_slice);
            let identity = paint_identity(
                NonTextPaintKind::Image,
                page_geometry,
                operation,
                bounds,
                payload,
            );
            let shape = paint_shape(NonTextPaintKind::Image, operation, payload);
            self.record_non_text_paint(
                page,
                stream,
                operation,
                bounds,
                NonTextPaintKind::Image,
                identity,
                shape,
            );
        }
        let CachedXObjectKind::Form {
            matrix: form_matrix,
            resources: local_resources,
            bbox,
        } = &xobject.kind
        else {
            return Ok(());
        };
        let reference = xobject.reference;
        if form_depth >= self.limits.max_form_depth {
            return Err(Error::LimitExceeded {
                resource: "Form XObject recursion depth",
                limit: self.limits.max_form_depth,
            }
            .into());
        }
        if !self.active_forms.insert(reference) {
            return Err(Error::Unresolved(format!(
                "cyclic Form XObject reference {} {}",
                reference.object_number, reference.generation
            ))
            .into());
        }

        let bounds = bbox.and_then(|bbox| {
            paint_bounds::form_paint_bounds(
                page_geometry,
                state
                    .graphics
                    .paint_ctm
                    .then(MatrixBounds::from(*form_matrix)),
                bbox,
            )
        });

        let result = (|| {
            let form_resources = local_resources.clone().unwrap_or_else(|| resources.clone());
            let mut form_state = state.clone();
            form_state.marked_stack.clear();
            form_state.marked_overflow = 0;
            form_state.content_form = Some(reference);
            form_state.graphics.form_paint_bounds = bounds.or(state.graphics.form_paint_bounds);
            form_state.graphics.ctm = form_state.graphics.ctm.concatenate(*form_matrix)?;
            form_state.graphics.paint_ctm = form_state
                .graphics
                .paint_ctm
                .then(MatrixBounds::from(*form_matrix));
            let [x0, y0, x1, y1] =
                bbox.ok_or_else(|| Error::Unresolved("Form XObject has no clipping BBox".into()))?;
            let (min_x, max_x) = (x0.min(x1), x0.max(x1));
            let (min_y, max_y) = (y0.min(y1), y0.max(y1));
            let (corners, rectangle, rectangle_certainty) = transformed_rectangle_path(
                page_geometry,
                form_state.graphics.ctm,
                min_x,
                min_y,
                max_x - min_x,
                max_y - min_y,
            )?;
            form_state
                .graphics
                .clip_region
                .downgrade_unaffordable_polygon(
                    self.limits
                        .max_operators
                        .saturating_sub(self.page_convex_clip_work),
                );
            self.charge_convex_clip_work(form_state.graphics.clip_region.work())?;
            // The Form's implicit clip is established before its operators and
            // remains local to this invocation, including nested graphics saves.
            let incoming_certainty;
            let region = if let Some(rectangle) = rectangle {
                incoming_certainty = rectangle_certainty;
                form_state
                    .graphics
                    .rectangle_clip_update(rectangle, incoming_certainty)
            } else {
                self.charge_convex_clip_work(16)?;
                let quad = Quad::new(corners).ok_or_else(|| {
                    Error::Unsupported("uncertain convex Form XObject clipping BBox".into())
                })?;
                incoming_certainty = ClipCertainty::Exact;
                form_state.graphics.clip_region.intersect_quad(quad)
            };
            form_state.graphics.clip_certainty = form_state
                .graphics
                .combined_clip_certainty(incoming_certainty, &region);
            form_state.graphics.clip_region = region;
            form_state.graphics_stack.clear();
            form_state.current_path.reset();
            form_state.compatibility_depth = 0;
            let initial_text_state = form_state.in_text;
            let mut parser = ContentParser::with_budgets(
                self.content_limits(),
                self.operator_budget.clone(),
                self.operand_budget.clone(),
            );
            self.interpret_stream(
                reference,
                page,
                page_geometry,
                &form_resources,
                &mut form_state,
                &mut parser,
                form_depth + 1,
            )?;
            parser.finish()?;
            self.finish_marked_content(&form_state);
            // Form execution is isolated from its caller, so unmatched saves can be
            // discarded at the boundary without leaking graphics state.
            form_state.graphics_stack.clear();
            if form_state.in_text != initial_text_state {
                return Err(Error::Unresolved(format!(
                    "Form XObject {} changes the enclosing text-object state",
                    reference.object_number
                )));
            }
            if form_state.compatibility_depth != 0 {
                return Err(Error::Unresolved(format!(
                    "Form XObject {} has an unterminated compatibility section",
                    reference.object_number
                )));
            }
            Ok(())
        })();
        self.active_forms.remove(&reference);
        result.map_err(|error| XObjectFailure { error, bounds })
    }

    fn cached_xobject(&mut self, reference: ObjectRef) -> Result<Arc<CachedXObject>> {
        if let Some(xobject) = self.xobject_cache.get(&reference) {
            return Ok(Arc::clone(xobject));
        }
        let terminal = self.pdf.terminal_reference(reference)?;
        if let Some(xobject) = self.xobject_cache.get(&terminal).cloned() {
            self.xobject_cache.insert(reference, Arc::clone(&xobject));
            return Ok(xobject);
        }
        let PdfObject::Stream(dictionary) = self.pdf.resolve(terminal)? else {
            return Err(Error::Unresolved(
                "XObject reference does not resolve to a stream".into(),
            ));
        };
        let kind = match self
            .name_value(dictionary.get(b"Subtype".as_slice()), "XObject Subtype")?
            .as_slice()
        {
            b"Image" => CachedXObjectKind::Image,
            b"Form" => {
                let matrix = match dictionary.get(b"Matrix".as_slice()) {
                    Some(value) => self.matrix_value(value, "Form Matrix")?,
                    None => Matrix::IDENTITY,
                };
                let resources = dictionary
                    .get(b"Resources".as_slice())
                    .map(|value| self.resources(Some(value), None))
                    .transpose()?;
                let bbox = dictionary
                    .get(b"BBox".as_slice())
                    .map(|value| self.rectangle_value(value, "Form BBox"))
                    .transpose()?;
                CachedXObjectKind::Form {
                    matrix,
                    resources,
                    bbox,
                }
            }
            subtype => {
                return Err(Error::Unsupported(format!(
                    "XObject subtype /{}",
                    String::from_utf8_lossy(subtype)
                )));
            }
        };
        let image_identity = if matches!(kind, CachedXObjectKind::Image) {
            self.image_paint_data_identity(terminal)
        } else {
            None
        };
        let xobject = Arc::new(CachedXObject {
            reference: terminal,
            kind,
            image_identity,
        });
        self.xobject_cache.insert(terminal, Arc::clone(&xobject));
        self.xobject_cache.insert(reference, Arc::clone(&xobject));
        Ok(xobject)
    }

    fn decoded_stream_bytes(&mut self, reference: ObjectRef) -> Result<Arc<Vec<u8>>> {
        if let Some(bytes) = self.decoded_stream_cache.get(&reference) {
            return Ok(Arc::clone(bytes));
        }
        let terminal = self.pdf.terminal_reference(reference)?;
        if let Some(bytes) = self.decoded_stream_cache.get(&terminal).cloned() {
            self.decoded_stream_cache
                .insert(reference, Arc::clone(&bytes));
            return Ok(bytes);
        }
        let bytes = Arc::new(self.pdf.decoded_stream(terminal)?.bytes);
        // Decoded stream bytes are charged once per unique stream.
        self.account_decoded_bytes(bytes.len())?;
        self.decoded_stream_cache
            .insert(terminal, Arc::clone(&bytes));
        self.decoded_stream_cache
            .insert(reference, Arc::clone(&bytes));
        Ok(bytes)
    }

    fn account_decoded_bytes(&mut self, bytes: usize) -> Result<()> {
        self.decoded_bytes = self
            .decoded_bytes
            .checked_add(bytes)
            .ok_or(Error::LimitExceeded {
                resource: "decoded extraction bytes",
                limit: self.limits.max_total_decoded_bytes,
            })?;
        if self.decoded_bytes > self.limits.max_total_decoded_bytes {
            return Err(Error::LimitExceeded {
                resource: "decoded extraction bytes",
                limit: self.limits.max_total_decoded_bytes,
            });
        }
        Ok(())
    }

    fn account_cid_width_entries(&mut self, entries: usize) -> Result<()> {
        self.cid_width_entries =
            self.cid_width_entries
                .checked_add(entries)
                .ok_or(Error::LimitExceeded {
                    resource: "CID width entries",
                    limit: self.limits.max_cid_width_entries,
                })?;
        if self.cid_width_entries > self.limits.max_cid_width_entries {
            return Err(Error::LimitExceeded {
                resource: "CID width entries",
                limit: self.limits.max_cid_width_entries,
            });
        }
        Ok(())
    }

    fn account_stream_invocation(&mut self) -> Result<()> {
        if self.stream_invocations >= self.limits.max_stream_invocations {
            return Err(Error::LimitExceeded {
                resource: "content stream invocations",
                limit: self.limits.max_stream_invocations,
            });
        }
        self.stream_invocations += 1;
        Ok(())
    }

    fn content_limits(&self) -> ContentLimits {
        ContentLimits {
            max_operators: self.limits.max_operators,
            max_operand_stack: self.limits.max_operand_stack,
            max_array_elements: self.limits.max_array_elements,
            max_operand_nodes: self.limits.max_operand_nodes,
            max_nesting_depth: self.limits.max_nesting_depth,
            max_string_bytes: self.limits.max_string_bytes,
        }
    }

    fn content_streams(&mut self, contents: Option<&PdfObject>) -> Result<Vec<ObjectRef>> {
        let Some(contents) = contents else {
            return Ok(Vec::new());
        };
        let mut active = HashSet::new();
        let summary = self.summarize_content_object(contents, 0, &mut active)?;
        let materialization_limit = self
            .limits
            .max_stream_invocations
            .saturating_sub(self.stream_invocations);
        self.ensure_content_stream_count(summary.stream_count, materialization_limit)?;
        let mut streams = Vec::new();
        streams
            .try_reserve(summary.stream_count)
            .map_err(|_| Error::LimitExceeded {
                resource: "content stream invocations",
                limit: self.limits.max_stream_invocations,
            })?;
        if summary.stream_count != 0 {
            self.materialize_content_object(contents, &mut streams, summary.stream_count)?;
        }
        if streams.len() != summary.stream_count {
            return Err(Error::Unresolved(
                "page Contents summary changed during materialization".into(),
            ));
        }
        Ok(streams)
    }

    fn summarize_content_object(
        &mut self,
        object: &PdfObject,
        depth: usize,
        active: &mut HashSet<ObjectRef>,
    ) -> Result<ContentStreamSummary> {
        self.ensure_content_nesting_depth(depth, 0)?;
        match object {
            PdfObject::Null => Ok(ContentStreamSummary::EMPTY),
            PdfObject::Array(items) => self.summarize_content_array(items, depth, active),
            PdfObject::Reference(reference) => {
                let node = self.load_content_reference(*reference, depth, active)?;
                Ok(node.summary())
            }
            PdfObject::Stream(_) => Err(Error::Unsupported(
                "direct page content streams cannot retain object provenance".into(),
            )),
            _ => Err(Error::Unresolved(
                "page Contents is not a stream or stream array".into(),
            )),
        }
    }

    fn summarize_content_array(
        &mut self,
        items: &[PdfObject],
        depth: usize,
        active: &mut HashSet<ObjectRef>,
    ) -> Result<ContentStreamSummary> {
        self.ensure_content_nesting_depth(depth, 0)?;
        let mut summary = ContentStreamSummary::EMPTY;
        for item in items {
            let child = self.summarize_content_object(item, depth.saturating_add(1), active)?;
            summary.stream_count =
                self.checked_content_stream_count(summary.stream_count, child.stream_count)?;
            let child_depth = child
                .nesting_depth
                .checked_add(1)
                .ok_or(Error::LimitExceeded {
                    resource: "page Contents indirection depth",
                    limit: self.limits.max_nesting_depth,
                })?;
            summary.nesting_depth = summary.nesting_depth.max(child_depth);
        }
        self.ensure_content_nesting_depth(depth, summary.nesting_depth)?;
        Ok(summary)
    }

    fn load_content_reference(
        &mut self,
        reference: ObjectRef,
        depth: usize,
        active: &mut HashSet<ObjectRef>,
    ) -> Result<Arc<CachedContentNode>> {
        if let Some(node) = self.content_stream_cache.get(&reference).cloned() {
            self.ensure_content_nesting_depth(depth, node.nesting_depth)?;
            return Ok(node);
        }
        let terminal = self.pdf.terminal_reference(reference)?;
        if let Some(node) = self.content_stream_cache.get(&terminal).cloned() {
            self.ensure_content_nesting_depth(depth, node.nesting_depth)?;
            self.content_stream_cache
                .insert(reference, Arc::clone(&node));
            return Ok(node);
        }
        if !active.insert(terminal) {
            return Err(Error::Unresolved(format!(
                "cyclic page Contents reference {} {}",
                terminal.object_number, terminal.generation
            )));
        }
        let result = (|| {
            let resolved = self.pdf.resolve(terminal)?;
            let node = match resolved {
                PdfObject::Stream(_) => CachedContentNode {
                    kind: CachedContentNodeKind::Stream(terminal),
                    stream_count: 1,
                    nesting_depth: 0,
                },
                PdfObject::Null => CachedContentNode {
                    kind: CachedContentNodeKind::Null,
                    stream_count: 0,
                    nesting_depth: 1,
                },
                PdfObject::Array(items) => {
                    let summary =
                        self.summarize_content_array(&items, depth.saturating_add(1), active)?;
                    let nesting_depth =
                        summary
                            .nesting_depth
                            .checked_add(1)
                            .ok_or(Error::LimitExceeded {
                                resource: "page Contents indirection depth",
                                limit: self.limits.max_nesting_depth,
                            })?;
                    CachedContentNode {
                        kind: CachedContentNodeKind::Array(items),
                        stream_count: summary.stream_count,
                        nesting_depth,
                    }
                }
                _ => Err(Error::Unresolved(
                    "page Contents is not a stream or stream array".into(),
                ))?,
            };
            self.ensure_content_stream_count(
                node.stream_count,
                self.limits.max_stream_invocations,
            )?;
            self.ensure_content_nesting_depth(depth, node.nesting_depth)?;
            Ok(node)
        })();
        active.remove(&terminal);
        let node = Arc::new(result?);
        self.content_stream_cache
            .insert(terminal, Arc::clone(&node));
        self.content_stream_cache
            .insert(reference, Arc::clone(&node));
        Ok(node)
    }

    fn materialize_content_object(
        &self,
        object: &PdfObject,
        streams: &mut Vec<ObjectRef>,
        materialization_limit: usize,
    ) -> Result<()> {
        match object {
            PdfObject::Null => Ok(()),
            PdfObject::Array(items) => {
                for item in items {
                    self.materialize_content_object(item, streams, materialization_limit)?;
                }
                Ok(())
            }
            PdfObject::Reference(reference) => {
                let node = self.content_stream_cache.get(reference).ok_or_else(|| {
                    Error::Unresolved(
                        "page Contents cache entry disappeared during materialization".into(),
                    )
                })?;
                self.materialize_content_node(node, streams, materialization_limit)
            }
            PdfObject::Stream(_) => Err(Error::Unsupported(
                "direct page content streams cannot retain object provenance".into(),
            )),
            _ => Err(Error::Unresolved(
                "page Contents is not a stream or stream array".into(),
            )),
        }
    }

    fn materialize_content_node(
        &self,
        node: &CachedContentNode,
        streams: &mut Vec<ObjectRef>,
        materialization_limit: usize,
    ) -> Result<()> {
        let materialized_count =
            streams
                .len()
                .checked_add(node.stream_count)
                .ok_or(Error::LimitExceeded {
                    resource: "content stream invocations",
                    limit: self.limits.max_stream_invocations,
                })?;
        self.ensure_content_stream_count(materialized_count, materialization_limit)?;
        if node.stream_count == 0 {
            return Ok(());
        }
        match &node.kind {
            CachedContentNodeKind::Stream(reference) => {
                streams.push(*reference);
                Ok(())
            }
            CachedContentNodeKind::Null => Ok(()),
            CachedContentNodeKind::Array(items) => {
                for item in items {
                    self.materialize_content_object(item, streams, materialization_limit)?;
                }
                Ok(())
            }
        }
    }

    fn ensure_content_nesting_depth(&self, depth: usize, relative_depth: usize) -> Result<()> {
        if depth.saturating_add(relative_depth) > self.limits.max_nesting_depth {
            return Err(Error::LimitExceeded {
                resource: "page Contents indirection depth",
                limit: self.limits.max_nesting_depth,
            });
        }
        Ok(())
    }

    fn ensure_content_stream_count(&self, count: usize, limit: usize) -> Result<()> {
        if count > limit {
            return Err(Error::LimitExceeded {
                resource: "content stream invocations",
                limit: self.limits.max_stream_invocations,
            });
        }
        Ok(())
    }

    fn checked_content_stream_count(&self, count: usize, additional: usize) -> Result<usize> {
        let count = count.checked_add(additional).ok_or(Error::LimitExceeded {
            resource: "content stream invocations",
            limit: self.limits.max_stream_invocations,
        })?;
        self.ensure_content_stream_count(count, self.limits.max_stream_invocations)?;
        Ok(count)
    }

    fn resources(
        &mut self,
        resource: Option<&PdfObject>,
        inherited: Option<&Resources>,
    ) -> Result<Resources> {
        let Some(resource) = resource else {
            return inherited.cloned().map_or_else(
                || {
                    Ok(Resources {
                        fonts: self.empty_resource_map()?,
                        xobjects: self.empty_resource_map()?,
                        ext_gstates: self.empty_resource_map()?,
                        shadings: self.empty_resource_map()?,
                    })
                },
                Ok,
            );
        };
        if let PdfObject::Reference(reference) = resource {
            return self.indirect_resources(*reference);
        }
        let dictionary = self.dictionary_value(resource, "Resources")?;
        self.resources_from_dictionary(&dictionary)
    }

    fn resources_from_dictionary(&mut self, dictionary: &PdfDict) -> Result<Resources> {
        let fonts =
            self.shared_resource_map(dictionary.get(b"Font".as_slice()), "Font resources")?;
        let xobjects =
            self.shared_resource_map(dictionary.get(b"XObject".as_slice()), "XObject resources")?;
        let ext_gstates = self.shared_resource_map(
            dictionary.get(b"ExtGState".as_slice()),
            "ExtGState resources",
        )?;
        let shadings =
            self.shared_resource_map(dictionary.get(b"Shading".as_slice()), "Shading resources")?;
        Ok(Resources {
            fonts,
            xobjects,
            ext_gstates,
            shadings,
        })
    }

    fn empty_resource_map(&mut self) -> Result<Arc<ScopedResourceMap>> {
        self.scoped_resource_map(BTreeMap::new())
    }

    fn scoped_resource_map(&mut self, entries: ResourceMap) -> Result<Arc<ScopedResourceMap>> {
        Ok(Arc::new(ScopedResourceMap {
            scope_id: self.allocate_scope_id()?,
            entries,
        }))
    }

    fn indirect_resources(&mut self, reference: ObjectRef) -> Result<Resources> {
        if let Some(resources) = self.resource_cache.get(&reference) {
            return Ok(resources.clone());
        }
        let terminal = self.pdf.terminal_reference(reference)?;
        if let Some(resources) = self.resource_cache.get(&terminal).cloned() {
            self.resource_cache.insert(reference, resources.clone());
            return Ok(resources);
        }
        let PdfObject::Dictionary(dictionary) = self.pdf.resolve(terminal)? else {
            return Err(Error::Unresolved(
                "Resources does not resolve to a dictionary".into(),
            ));
        };
        let resources = self.resources_from_dictionary(&dictionary)?;
        self.resource_cache.insert(terminal, resources.clone());
        self.resource_cache.insert(reference, resources.clone());
        Ok(resources)
    }

    fn shared_resource_map(
        &mut self,
        value: Option<&PdfObject>,
        context: &str,
    ) -> Result<Arc<ScopedResourceMap>> {
        let Some(value) = value else {
            return self.empty_resource_map();
        };
        if let PdfObject::Reference(reference) = value {
            return self.indirect_resource_map(*reference, context);
        }
        self.scoped_resource_map(
            self.dictionary_value(value, context)?
                .into_iter()
                .map(|(name, object)| (name, Arc::new(object)))
                .collect(),
        )
    }

    fn indirect_resource_map(
        &mut self,
        reference: ObjectRef,
        context: &str,
    ) -> Result<Arc<ScopedResourceMap>> {
        if let Some(resources) = self.resource_map_cache.get(&reference) {
            return Ok(Arc::clone(resources));
        }
        let terminal = self.pdf.terminal_reference(reference)?;
        if let Some(resources) = self.resource_map_cache.get(&terminal).cloned() {
            self.resource_map_cache
                .insert(reference, Arc::clone(&resources));
            return Ok(resources);
        }
        let PdfObject::Dictionary(dictionary) = self.pdf.resolve(terminal)? else {
            return Err(Error::Unresolved(format!(
                "{context} does not resolve to a dictionary"
            )));
        };
        let resources = self.scoped_resource_map(
            dictionary
                .into_iter()
                .map(|(name, object)| (name, Arc::new(object)))
                .collect(),
        )?;
        self.resource_map_cache
            .insert(terminal, Arc::clone(&resources));
        self.resource_map_cache
            .insert(reference, Arc::clone(&resources));
        Ok(resources)
    }

    fn allocate_scope_id(&mut self) -> Result<u64> {
        let id = self.next_scope_id;
        self.next_scope_id = self
            .next_scope_id
            .checked_add(1)
            .ok_or(Error::LimitExceeded {
                resource: "resource-scope identifier address space",
                limit: usize::MAX,
            })?;
        Ok(id)
    }

    fn page_geometry(&self, dictionary: &PdfDict) -> Result<PageGeometry> {
        let bounds = dictionary
            .get(b"CropBox".as_slice())
            .or_else(|| dictionary.get(b"MediaBox".as_slice()))
            .ok_or_else(|| Error::Unresolved("page has no CropBox or MediaBox".into()))?;
        let [x0, y0, x1, y1] = self.rectangle_value(bounds, "page box")?;
        let min_x = x0.min(x1);
        let min_y = y0.min(y1);
        let max_x = x0.max(x1);
        let max_y = y0.max(y1);
        let width = max_x - min_x;
        let height = max_y - min_y;
        if !width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0 {
            return Err(Error::Unresolved(
                "page box must have finite positive dimensions".into(),
            ));
        }
        let rotation = match dictionary.get(b"Rotate".as_slice()) {
            Some(value) => self.integer_value(value, "page Rotate")?,
            None => 0,
        };
        let normalized = rotation.rem_euclid(360);
        if normalized % 90 != 0 {
            return Err(Error::Unsupported(format!(
                "page rotation {rotation} is not a multiple of 90 degrees"
            )));
        }
        let crop = Matrix::translation(-min_x, -min_y)?;
        let rotation = match normalized {
            0 => Matrix::IDENTITY,
            90 => Matrix::new(0.0, -1.0, 1.0, 0.0, 0.0, width)?,
            180 => Matrix::new(-1.0, 0.0, 0.0, -1.0, width, height)?,
            270 => Matrix::new(0.0, 1.0, -1.0, 0.0, height, 0.0)?,
            _ => {
                return Err(Error::Unresolved(
                    "normalized page rotation is outside the supported set".into(),
                ));
            }
        };
        let transform = rotation.concatenate(crop)?;
        let (canonical_width, canonical_height) = if matches!(normalized, 90 | 270) {
            (height, width)
        } else {
            (width, height)
        };
        Ok(PageGeometry {
            transform,
            rotation: normalized as u16,
            crop_bounds: Rect {
                min: Vec2 { x: 0.0, y: 0.0 },
                max: Vec2 {
                    x: canonical_width,
                    y: canonical_height,
                },
            },
        })
    }

    fn matrix_value(&self, value: &PdfObject, context: &str) -> Result<Matrix> {
        let object = self.resolve_value(value, context)?;
        let PdfObject::Array(values) = object else {
            return Err(Error::Unresolved(format!("{context} is not an array")));
        };
        if values.len() != 6 {
            return Err(Error::Unresolved(format!(
                "{context} must contain six numbers"
            )));
        }
        let mut numbers = [0.0; 6];
        for (number, value) in numbers.iter_mut().zip(&values) {
            *number = self.number_value(value, context)?;
        }
        Matrix::new(
            numbers[0], numbers[1], numbers[2], numbers[3], numbers[4], numbers[5],
        )
    }

    fn rectangle_value(&self, value: &PdfObject, context: &str) -> Result<[f64; 4]> {
        let object = self.resolve_value(value, context)?;
        let PdfObject::Array(values) = object else {
            return Err(Error::Unresolved(format!("{context} is not an array")));
        };
        if values.len() != 4 {
            return Err(Error::Unresolved(format!(
                "{context} must contain four numbers"
            )));
        }
        let mut numbers = [0.0; 4];
        for (number, value) in numbers.iter_mut().zip(&values) {
            *number = self.number_value(value, context)?;
        }
        Ok(numbers)
    }

    fn dictionary_value(&self, value: &PdfObject, context: &str) -> Result<PdfDict> {
        match self.resolve_value(value, context)? {
            PdfObject::Dictionary(dictionary) => Ok(dictionary),
            _ => Err(Error::Unresolved(format!(
                "{context} does not resolve to a dictionary"
            ))),
        }
    }

    fn name_value(&self, value: Option<&PdfObject>, context: &str) -> Result<Vec<u8>> {
        let value = value.ok_or_else(|| Error::Unresolved(format!("{context} is missing")))?;
        match self.resolve_value(value, context)? {
            PdfObject::Name(name) => Ok(name),
            _ => Err(Error::Unresolved(format!(
                "{context} does not resolve to a name"
            ))),
        }
    }

    fn integer_value(&self, value: &PdfObject, context: &str) -> Result<i64> {
        match self.resolve_value(value, context)? {
            PdfObject::Integer(number) => Ok(number),
            _ => Err(Error::Unresolved(format!(
                "{context} does not resolve to an integer"
            ))),
        }
    }

    fn number_value(&self, value: &PdfObject, context: &str) -> Result<f64> {
        let number = match self.resolve_value(value, context)? {
            PdfObject::Integer(number) => number as f64,
            PdfObject::Real(number) => number,
            _ => {
                return Err(Error::Unresolved(format!(
                    "{context} contains a non-numeric value"
                )));
            }
        };
        if number.is_finite() {
            Ok(number)
        } else {
            Err(Error::Unresolved(format!(
                "{context} contains a non-finite number"
            )))
        }
    }

    fn resolve_value(&self, value: &PdfObject, context: &str) -> Result<PdfObject> {
        let mut value = value.clone();
        let mut active = HashSet::new();
        let mut depth = 0;
        while let PdfObject::Reference(reference) = value {
            if depth >= self.limits.max_nesting_depth {
                return Err(Error::LimitExceeded {
                    resource: "PDF extraction indirection depth",
                    limit: self.limits.max_nesting_depth,
                });
            }
            if !active.insert(reference) {
                return Err(Error::Unresolved(format!(
                    "{context} contains a cyclic indirect reference"
                )));
            }
            value = self.pdf.resolve(reference)?;
            depth += 1;
        }
        Ok(value)
    }
}

struct ExtGStateSelection {
    font: Option<(Arc<BoundFont>, f64)>,
    line_width: Option<f64>,
    miter_limit: Option<f64>,
    stroke_adjustment: Option<bool>,
}

impl ExtGStateSelection {
    fn apply(&self, state: &mut InterpreterState) {
        if let Some((font, size)) = &self.font {
            state.graphics.font = Some(Arc::clone(font));
            state.graphics.font_size = *size;
        }
        if let Some(width) = self.line_width {
            state.graphics.line_width = width;
        }
        if let Some(limit) = self.miter_limit {
            state.graphics.miter_limit = limit;
        }
        if let Some(adjustment) = self.stroke_adjustment {
            state.graphics.stroke_adjustment = adjustment;
        }
    }
}

#[derive(Clone)]
struct GraphicsState {
    ctm: Matrix,
    paint_ctm: MatrixBounds,
    line_width: f64,
    miter_limit: f64,
    stroke_adjustment: bool,
    clip_region: ClipRegion,
    clip_certainty: ClipCertainty,
    // An outward bound of the enclosing Form remains valid for opaque paints.
    form_paint_bounds: Option<Rect>,
    character_spacing: f64,
    word_spacing: f64,
    horizontal_scale: f64,
    horizontal_scale_percent: f64,
    leading: f64,
    font: Option<Arc<BoundFont>>,
    font_size: f64,
    rise: f64,
    render_mode: TextRenderMode,
}

impl Default for GraphicsState {
    fn default() -> Self {
        Self {
            ctm: Matrix::IDENTITY,
            paint_ctm: MatrixBounds::from(Matrix::IDENTITY),
            line_width: 1.0,
            miter_limit: 10.0,
            stroke_adjustment: false,
            clip_region: ClipRegion::Unbounded,
            clip_certainty: ClipCertainty::Exact,
            form_paint_bounds: None,
            character_spacing: 0.0,
            word_spacing: 0.0,
            horizontal_scale: 1.0,
            horizontal_scale_percent: 100.0,
            leading: 0.0,
            font: None,
            font_size: 0.0,
            rise: 0.0,
            render_mode: TextRenderMode::Fill,
        }
    }
}

impl GraphicsState {
    fn rectangle_clip_update(&self, rectangle: Rect, incoming: ClipCertainty) -> ClipRegion {
        if matches!(
            &self.clip_region,
            ClipRegion::RectangularCutout(_)
                | ClipRegion::SeparatedCutout(_)
                | ClipRegion::Orthogonal { .. }
                | ClipRegion::PendingOrthogonal { .. }
                | ClipRegion::Witness { .. }
        ) && incoming != ClipCertainty::Exact
        {
            self.clip_region.intersect_unsupported_with_bounds(
                "rectangular intersection with concave clipping has no strict source certificate"
                    .into(),
                Some(rectangle),
            )
        } else {
            self.clip_region.intersect_rectangle(rectangle)
        }
    }

    fn combined_clip_certainty(
        &self,
        incoming: ClipCertainty,
        region: &ClipRegion,
    ) -> ClipCertainty {
        if self.clip_certainty == ClipCertainty::Exact
            && incoming == ClipCertainty::Exact
            && !matches!(region, ClipRegion::Unsupported(_))
        {
            ClipCertainty::Exact
        } else {
            ClipCertainty::Unproven
        }
    }
}

#[derive(Clone)]
struct InterpreterState {
    marked_stack: Vec<Option<usize>>,
    marked_overflow: usize,
    content_form: Option<ObjectRef>,
    graphics: GraphicsState,
    graphics_stack: Vec<GraphicsState>,
    current_path: CurrentPath,
    text_matrix: Matrix,
    text_line_matrix: Matrix,
    text_run: u32,
    in_text: bool,
    compatibility_depth: usize,
}

impl Default for InterpreterState {
    fn default() -> Self {
        Self {
            marked_stack: Vec::new(),
            marked_overflow: 0,
            content_form: None,
            graphics: GraphicsState::default(),
            graphics_stack: Vec::new(),
            current_path: CurrentPath::default(),
            text_matrix: Matrix::IDENTITY,
            text_line_matrix: Matrix::IDENTITY,
            text_run: u32::MAX,
            in_text: false,
            compatibility_depth: 0,
        }
    }
}

#[derive(Clone)]
struct Resources {
    fonts: Arc<ScopedResourceMap>,
    xobjects: Arc<ScopedResourceMap>,
    ext_gstates: Arc<ScopedResourceMap>,
    shadings: Arc<ScopedResourceMap>,
}

type ResourceMap = BTreeMap<Vec<u8>, Arc<PdfObject>>;

struct ScopedResourceMap {
    scope_id: u64,
    entries: ResourceMap,
}

struct CachedXObject {
    reference: ObjectRef,
    kind: CachedXObjectKind,
    image_identity: Option<[u8; 32]>,
}

#[derive(Clone, Copy, Debug)]
struct ContentStreamSummary {
    stream_count: usize,
    nesting_depth: usize,
}

impl ContentStreamSummary {
    const EMPTY: Self = Self {
        stream_count: 0,
        nesting_depth: 0,
    };
}

struct CachedContentNode {
    kind: CachedContentNodeKind,
    stream_count: usize,
    nesting_depth: usize,
}

impl CachedContentNode {
    fn summary(&self) -> ContentStreamSummary {
        ContentStreamSummary {
            stream_count: self.stream_count,
            nesting_depth: self.nesting_depth,
        }
    }
}

enum CachedContentNodeKind {
    Stream(ObjectRef),
    Null,
    Array(Vec<PdfObject>),
}

enum CachedXObjectKind {
    Image,
    Form {
        matrix: Matrix,
        resources: Option<Resources>,
        bbox: Option<[f64; 4]>,
    },
}

struct XObjectFailure {
    error: Error,
    bounds: Option<Rect>,
}

impl From<Error> for XObjectFailure {
    fn from(error: Error) -> Self {
        Self {
            error,
            bounds: None,
        }
    }
}

struct BoundFont {
    object: Arc<PdfObject>,
    cache_key: FontCacheKey,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum BoundFontKey {
    Reference(ObjectRef),
    Resource { scope_id: u64, name: Vec<u8> },
    ExtGState(ExtGStateKey),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum ExtGStateKey {
    Reference(ObjectRef),
    Direct { scope_id: u64, name: Vec<u8> },
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum FontCacheKey {
    Reference(ObjectRef),
    ScopedResource { scope_id: u64, name: Vec<u8> },
    ScopedExtGState(ExtGStateKey),
}

struct CachedFont {
    id: FontId,
    decoder: FontDecoder,
    identity_source: Option<FontIdentitySource>,
    font_hash: Option<FontProgramHash>,
}

struct DecodedRun {
    font_id: FontId,
    font_hash: Option<FontProgramHash>,
    glyph_name_identity: bool,
    ascent: f64,
    descent: f64,
    writing_mode: WritingMode,
    glyphs: Vec<FontGlyph>,
}

fn move_text_line(state: &mut InterpreterState, x: f64, y: f64) -> Result<()> {
    state.text_line_matrix = state
        .text_line_matrix
        .concatenate(Matrix::translation(x, y)?)?;
    state.text_matrix = state.text_line_matrix;
    Ok(())
}

fn require_text_object(operation: &Operation, state: &InterpreterState) -> Result<()> {
    if state.in_text {
        Ok(())
    } else {
        Err(operation_error(operation, "text operator outside BT/ET"))
    }
}

fn no_operands(operation: &Operation) -> Result<()> {
    if operation.operands.is_empty() {
        Ok(())
    } else {
        Err(operation_error(operation, "expected no operands"))
    }
}

fn number_operands<const N: usize>(operation: &Operation) -> Result<[f64; N]> {
    if operation.operands.len() != N {
        return Err(operation_error(
            operation,
            &format!("expected {N} numeric operands"),
        ));
    }
    let mut values = [0.0; N];
    for (value, operand) in values.iter_mut().zip(&operation.operands) {
        *value = match operand {
            Operand::Number(number) if number.is_finite() => *number,
            _ => return Err(operation_error(operation, "expected numeric operands")),
        };
    }
    Ok(values)
}

fn one_number(operation: &Operation) -> Result<f64> {
    Ok(number_operands::<1>(operation)?[0])
}

fn one_name(operation: &Operation) -> Result<&[u8]> {
    match operation.operands.as_slice() {
        [Operand::Name(name)] => Ok(name),
        _ => Err(operation_error(operation, "expected one name operand")),
    }
}

fn one_string(operation: &Operation) -> Result<&[u8]> {
    match operation.operands.as_slice() {
        [Operand::String(bytes)] => Ok(bytes),
        _ => Err(operation_error(operation, "expected one string operand")),
    }
}

fn name_and_number(operation: &Operation) -> Result<(&[u8], f64)> {
    match operation.operands.as_slice() {
        [Operand::Name(name), Operand::Number(number)] if number.is_finite() => Ok((name, *number)),
        _ => Err(operation_error(
            operation,
            "expected a font name and numeric size",
        )),
    }
}

fn quote_operands(operation: &Operation) -> Result<(f64, f64, &[u8])> {
    match operation.operands.as_slice() {
        [
            Operand::Number(word),
            Operand::Number(character),
            Operand::String(bytes),
        ] if word.is_finite() && character.is_finite() => Ok((*word, *character, bytes)),
        _ => Err(operation_error(
            operation,
            "expected word spacing, character spacing, and a string",
        )),
    }
}

fn render_mode(value: f64, operation: &Operation) -> Result<TextRenderMode> {
    match value {
        0.0 => Ok(TextRenderMode::Fill),
        1.0 => Ok(TextRenderMode::Stroke),
        2.0 => Ok(TextRenderMode::FillAndStroke),
        3.0 => Ok(TextRenderMode::Invisible),
        4.0 => Ok(TextRenderMode::FillAndClip),
        5.0 => Ok(TextRenderMode::StrokeAndClip),
        6.0 => Ok(TextRenderMode::FillStrokeAndClip),
        7.0 => Ok(TextRenderMode::Clip),
        _ => Err(operation_error(operation, "invalid text render mode")),
    }
}

fn operation_error(operation: &Operation, message: &str) -> Error {
    Error::Unresolved(format!(
        "content operator {} at index {}: {message}",
        String::from_utf8_lossy(&operation.operator),
        operation.index
    ))
}

fn is_ignored_operator(operator: &[u8]) -> bool {
    matches!(
        operator,
        b"J" | b"j"
            | b"M"
            | b"d"
            | b"ri"
            | b"i"
            | b"CS"
            | b"cs"
            | b"SC"
            | b"SCN"
            | b"sc"
            | b"scn"
            | b"G"
            | b"g"
            | b"RG"
            | b"rg"
            | b"K"
            | b"k"
            | b"MP"
            | b"DP"
    )
}

fn path_point(page_geometry: PageGeometry, ctm: Matrix, x: f64, y: f64) -> Result<Vec2> {
    let (x, y) = page_geometry
        .transform
        .concatenate(ctm)?
        .transform_point(x, y)?;
    Ok(Vec2 { x, y })
}

fn transformed_rectangle_path(
    page_geometry: PageGeometry,
    ctm: Matrix,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
) -> Result<([Vec2; 4], Option<Rect>, ClipCertainty)> {
    let max_x = x + width;
    let max_y = y + height;
    if !max_x.is_finite() || !max_y.is_finite() {
        return Err(Error::Unresolved(
            "path rectangle coordinates are not finite".to_owned(),
        ));
    }
    // Retain strict affine-axis provenance while constructing the existing
    // rectangle primitive. Share its transform instead of concatenating the
    // same matrices for each corner; no existing operation fee is refunded.
    let transform = page_geometry.transform.concatenate(ctm)?;
    let point = |x, y| -> Result<Vec2> {
        let (x, y) = transform.transform_point(x, y)?;
        Ok(Vec2 { x, y })
    };
    let corners = [
        point(x, y)?,
        point(max_x, y)?,
        point(max_x, max_y)?,
        point(x, max_y)?,
    ];
    let rectangle = bounding_rect(corners);
    let axis_aligned = corners.iter().all(|point| {
        (approximately_equal(point.x, rectangle.min.x)
            || approximately_equal(point.x, rectangle.max.x))
            && (approximately_equal(point.y, rectangle.min.y)
                || approximately_equal(point.y, rectangle.max.y))
    });
    let exact_axes = (transform.b == 0.0
        && transform.c == 0.0
        && transform.a != 0.0
        && transform.d != 0.0)
        || (transform.a == 0.0 && transform.d == 0.0 && transform.b != 0.0 && transform.c != 0.0);
    let certainty = if exact_axes && axis_aligned {
        ClipCertainty::Exact
    } else {
        ClipCertainty::Unproven
    };
    Ok((corners, axis_aligned.then_some(rectangle), certainty))
}

fn bounding_rect(points: [Vec2; 4]) -> Rect {
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for point in points {
        min_x = min_x.min(point.x);
        min_y = min_y.min(point.y);
        max_x = max_x.max(point.x);
        max_y = max_y.max(point.y);
    }
    Rect {
        min: Vec2 { x: min_x, y: min_y },
        max: Vec2 { x: max_x, y: max_y },
    }
}

/// Recognizes a four-edge axis-aligned rectangle and records whether every
/// edge-endpoint match was exact. Equality fast paths avoid repeating
/// tolerance arithmetic while keeping operation charges unchanged.
fn rectangle_from_segments(segments: [PathSegment; 4]) -> Option<(Rect, ClipCertainty)> {
    let mut exact = true;
    for i in 0..4 {
        let (near_x, exact_x) = coordinate_match(segments[i].to.x, segments[(i + 1) % 4].from.x);
        let (near_y, exact_y) = coordinate_match(segments[i].to.y, segments[(i + 1) % 4].from.y);
        if !near_x || !near_y {
            return None;
        }
        exact &= exact_x && exact_y;
    }
    let rectangle = bounding_rect(segments.map(|segment| segment.from));
    if approximately_equal(rectangle.min.x, rectangle.max.x)
        || approximately_equal(rectangle.min.y, rectangle.max.y)
    {
        return None;
    }
    let mut corner_mask = 0_u8;
    for segment in segments {
        let (same_x, exact_x) = coordinate_match(segment.from.x, segment.to.x);
        let (same_y, exact_y) = coordinate_match(segment.from.y, segment.to.y);
        if same_x == same_y {
            return None;
        }
        exact &= if same_x { exact_x } else { exact_y };
        let (bit, exact_corner) = rectangle_corner_bit(segment.from, rectangle)?;
        exact &= exact_corner;
        corner_mask |= bit;
    }
    (corner_mask == 0b1111).then_some((
        rectangle,
        if exact {
            ClipCertainty::Exact
        } else {
            ClipCertainty::Unproven
        },
    ))
}

fn coordinate_match(left: f64, right: f64) -> (bool, bool) {
    if left == right && left.is_finite() {
        (true, true)
    } else {
        (approximately_equal(left, right), false)
    }
}

fn rectangle_corner_bit(point: Vec2, rectangle: Rect) -> Option<(u8, bool)> {
    let (near_x, exact_x) = coordinate_match(point.x, rectangle.min.x);
    let (x, exact_x) = if near_x {
        (0, exact_x)
    } else {
        let (near, exact) = coordinate_match(point.x, rectangle.max.x);
        if !near {
            return None;
        }
        (1, exact)
    };
    let (near_y, exact_y) = coordinate_match(point.y, rectangle.min.y);
    let (y, exact_y) = if near_y {
        (0, exact_y)
    } else {
        let (near, exact) = coordinate_match(point.y, rectangle.max.y);
        if !near {
            return None;
        }
        (1, exact)
    };
    Some((1 << (x + 2 * y), exact_x && exact_y))
}

fn points_approximately_equal(left: Vec2, right: Vec2) -> bool {
    approximately_equal(left.x, right.x) && approximately_equal(left.y, right.y)
}

fn approximately_equal(left: f64, right: f64) -> bool {
    let scale = left.abs().max(right.abs()).max(1.0);
    (left - right).abs() <= 64.0 * f64::EPSILON * scale
}

fn transformed_line_width(page_geometry: PageGeometry, ctm: Matrix, width: f64) -> Result<f64> {
    let matrix = page_geometry.transform.concatenate(ctm)?;
    let determinant = matrix.a.mul_add(matrix.d, -(matrix.b * matrix.c));
    let width = width * determinant.abs().sqrt();
    if width.is_finite() {
        Ok(width)
    } else {
        Err(Error::Unresolved(
            "line transform produces a non-finite width".to_owned(),
        ))
    }
}

fn transformed_rect(matrix: Matrix, x0: f64, y0: f64, x1: f64, y1: f64) -> Result<Rect> {
    let corners = [
        matrix.transform_point(x0, y0)?,
        matrix.transform_point(x0, y1)?,
        matrix.transform_point(x1, y0)?,
        matrix.transform_point(x1, y1)?,
    ];
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for (x, y) in corners {
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    }
    Ok(Rect {
        min: Vec2 { x: min_x, y: min_y },
        max: Vec2 { x: max_x, y: max_y },
    })
}

fn glyph_crop_status(glyph: Rect, crop: Rect) -> GlyphCropStatus {
    if glyph.max.x <= crop.min.x
        || glyph.min.x >= crop.max.x
        || glyph.max.y <= crop.min.y
        || glyph.min.y >= crop.max.y
    {
        GlyphCropStatus::Outside
    } else if glyph.min.x < crop.min.x
        || glyph.max.x > crop.max.x
        || glyph.min.y < crop.min.y
        || glyph.max.y > crop.max.y
    {
        GlyphCropStatus::PartiallyOutside
    } else {
        GlyphCropStatus::Inside
    }
}

fn normalized_vector(x: f64, y: f64, operation: &Operation) -> Result<Vec2> {
    let length = deterministic_hypot(x, y);
    if !length.is_finite() || length <= f64::EPSILON {
        return Err(operation_error(
            operation,
            "text transform produces a zero writing direction",
        ));
    }
    Ok(Vec2 {
        x: x / length,
        y: y / length,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::pdf::{DecodedStream, PdfVersion, RawStream};

    #[test]
    fn corner_cutout_rectangle_certificates_keep_legacy_matches_and_float_coordinates() -> Result<()>
    {
        let geometry = PageGeometry {
            transform: Matrix::IDENTITY,
            crop_bounds: Rect {
                min: Vec2 { x: 0.0, y: 0.0 },
                max: Vec2 { x: 500.0, y: 500.0 },
            },
            rotation: 0,
        };
        for (matrix, expected) in [
            (Matrix::IDENTITY, ClipCertainty::Exact),
            (
                Matrix::new(0.0, 1.0, -1.0, 0.0, 0.0, 0.0)?,
                ClipCertainty::Exact,
            ),
            (
                Matrix::new(-1.0, 0.0, 0.0, 2.0, 10.0, -5.0)?,
                ClipCertainty::Exact,
            ),
            (
                Matrix::new(1.0, 0.0, 1e-17, 1.0, 0.0, 0.0)?,
                ClipCertainty::Unproven,
            ),
        ] {
            let (points, rectangle, certainty) =
                transformed_rectangle_path(geometry, matrix, 0.0, 0.0, 200.0, 200.0)?;
            assert!(
                rectangle.is_some(),
                "legacy rectangle recognition is retained"
            );
            assert_eq!(certainty, expected);
            for (i, (x, y)) in [(0.0, 0.0), (200.0, 0.0), (200.0, 200.0), (0.0, 200.0)]
                .into_iter()
                .enumerate()
            {
                let old = path_point(geometry, matrix, x, y)?;
                assert_eq!(points[i].x.to_bits(), old.x.to_bits());
                assert_eq!(points[i].y.to_bits(), old.y.to_bits());
            }
        }
        // Even when rounding hides a non-axis transform in its four points,
        // changing the current point cannot launder the literal's provenance.
        let matrix = Matrix::new(1.0, 0.0, 1e-20, 1.0, 10.0, 0.0)?;
        let (points, rectangle, certainty) =
            transformed_rectangle_path(geometry, matrix, 0.0, 0.0, 200.0, 200.0)?;
        assert_eq!(certainty, ClipCertainty::Unproven);
        let mut path = CurrentPath::default();
        path.append_rectangle(points, rectangle, certainty);
        path.move_to(Vec2 { x: 1.0, y: 1.0 });
        assert_eq!(
            path.clipping_rectangle().expect("same rectangle").1,
            ClipCertainty::Unproven
        );
        // An ordinary exact line-built rectangle has its own strict witness.
        let mut path = CurrentPath::default();
        path.move_to(Vec2 { x: 0.0, y: 0.0 });
        for (x, y) in [(4.0, 0.0), (4.0, 4.0), (0.0, 4.0), (0.0, 0.0)] {
            path.line_to(Vec2 { x, y })?;
        }
        assert_eq!(
            path.clipping_rectangle().expect("exact perimeter").1,
            ClipCertainty::Exact
        );
        path.segments[3].to.x = 1e-16;
        assert_eq!(
            path.clipping_rectangle()
                .expect("legacy approximate closure retained")
                .1,
            ClipCertainty::Unproven
        );
        Ok(())
    }

    #[test]
    fn corner_cutout_path_requires_literal_closure_and_one_subpath() -> Result<()> {
        let points = [
            Vec2 { x: 0.0, y: 0.0 },
            Vec2 { x: 4.0, y: 0.0 },
            Vec2 { x: 4.0, y: 2.0 },
            Vec2 { x: 2.0, y: 2.0 },
            Vec2 { x: 2.0, y: 4.0 },
            Vec2 { x: 0.0, y: 4.0 },
        ];
        let mut path = CurrentPath::default();
        path.move_to(points[0]);
        for p in &points[1..] {
            path.line_to(*p)?;
        }
        path.close()?;
        assert!(path.clipping_corner_cutout().is_some());
        let mut open = path.clone();
        open.segments[5].to.x = open.segments[5].to.x.next_up();
        assert!(open.clipping_corner_cutout().is_none());
        let mut split = path.clone();
        split.drawn_subpaths = 2;
        assert!(split.clipping_corner_cutout().is_none());
        path.has_unsupported_segments = true;
        assert!(path.clipping_corner_cutout().is_none());
        Ok(())
    }

    #[test]
    fn orthogonal_cells_require_each_source_subpath_to_close() -> Result<()> {
        let a = Vec2 { x: 0.0, y: 0.0 };
        let b = Vec2 { x: 1.0, y: 0.0 };
        let mut path = CurrentPath::default();
        path.move_to(a);
        path.line_to(b)?;
        path.move_to(b);
        path.line_to(a)?;
        assert!(!path.orthogonal_subpaths_closed());
        path.close()?;
        assert!(!path.orthogonal_subpaths_closed());
        path.reset();
        path.move_to(a);
        path.line_to(b)?;
        path.close()?;
        assert!(path.orthogonal_subpaths_closed());
        path.move_to(Vec2 { x: 8.0, y: 8.0 });
        assert!(path.orthogonal_subpaths_closed());
        path.line_to(Vec2 { x: 9.0, y: 8.0 })?;
        path.append_rectangle(
            [a, b, Vec2 { x: 1.0, y: 1.0 }, Vec2 { x: 0.0, y: 1.0 }],
            None,
            ClipCertainty::Exact,
        );
        assert!(!path.orthogonal_subpaths_closed());
        Ok(())
    }

    #[test]
    fn edge_notch_path_requires_literal_closure_and_one_subpath() -> Result<()> {
        let mut path = CurrentPath::default();
        path.move_to(Vec2 { x: 0.0, y: 0.0 });
        for (x, y) in [
            (1.0, 0.0),
            (1.0, 2.0),
            (3.0, 2.0),
            (3.0, 0.0),
            (4.0, 0.0),
            (4.0, 4.0),
            (0.0, 4.0),
        ] {
            path.line_to(Vec2 { x, y })?;
        }
        path.close()?;
        assert!(path.clipping_edge_notch().is_some());
        let mut open = path.clone();
        open.segments[7].to.x = open.segments[7].to.x.next_up();
        assert!(open.clipping_edge_notch().is_none());
        let mut split = path.clone();
        split.drawn_subpaths = 2;
        assert!(split.clipping_edge_notch().is_none());
        path.has_unsupported_segments = true;
        assert!(path.clipping_edge_notch().is_none());
        Ok(())
    }

    #[test]
    fn separated_cutout_path_rejects_open_skewed_extra_and_curved_components() -> Result<()> {
        let mut path = CurrentPath::default();
        path.append_rectangle(
            [
                Vec2 { x: 6.0, y: 0.0 },
                Vec2 { x: 7.0, y: 0.0 },
                Vec2 { x: 7.0, y: 4.0 },
                Vec2 { x: 6.0, y: 4.0 },
            ],
            None,
            ClipCertainty::Exact,
        );
        path.move_to(Vec2 { x: 0.0, y: 0.0 });
        for (x, y) in [(4.0, 0.0), (4.0, 2.0), (2.0, 2.0), (2.0, 4.0), (0.0, 4.0)] {
            path.line_to(Vec2 { x, y })?;
        }
        path.close()?;
        assert!(path.clipping_separated_cutout().is_some());
        for index in [3, 9] {
            let mut open = path.clone();
            open.segments[index].to.x = open.segments[index].to.x.next_up();
            assert!(open.clipping_separated_cutout().is_none());
        }
        let mut skewed = path.clone();
        skewed.segments[1].from.x = skewed.segments[1].from.x.next_up();
        assert!(skewed.clipping_separated_cutout().is_none());
        let mut extra = path.clone();
        extra.drawn_subpaths = 3;
        assert!(extra.clipping_separated_cutout().is_none());
        path.has_unsupported_segments = true;
        assert!(path.clipping_separated_cutout().is_none());
        Ok(())
    }

    #[test]
    fn rectangle_pair_proof_rejects_touching_skewed_open_and_extra_paths() {
        let corners = |y: f64| {
            [
                Vec2 { x: 0.0, y },
                Vec2 { x: 10.0, y },
                Vec2 {
                    x: 10.0,
                    y: y + 2.0,
                },
                Vec2 { x: 0.0, y: y + 2.0 },
            ]
        };
        let pair = |second: [Vec2; 4]| {
            let mut path = CurrentPath::default();
            path.append_rectangle(corners(0.0), None, ClipCertainty::Unproven);
            path.append_rectangle(second, None, ClipCertainty::Unproven);
            path
        };
        let valid = pair(corners(4.0));
        assert!(valid.clipping_rectangle_pair().is_some());
        assert!(pair(corners(2.0)).clipping_rectangle_pair().is_none());
        assert!(pair(corners(1.0)).clipping_rectangle_pair().is_none());
        let mut skewed = corners(4.0);
        skewed[1].y = skewed[1].y.next_up();
        assert!(pair(skewed).clipping_rectangle_pair().is_none());
        let mut open = valid.clone();
        open.segments[7].to.x = open.segments[7].to.x.next_up();
        assert!(open.clipping_rectangle_pair().is_none());
        let mut extra = valid.clone();
        extra.append_rectangle(corners(8.0), None, ClipCertainty::Unproven);
        assert!(extra.clipping_rectangle_pair().is_none());
        let mut curved = valid;
        curved.has_unsupported_segments = true;
        assert!(curved.clipping_rectangle_pair().is_none());
    }

    fn empty_map(scope_id: u64) -> Arc<ScopedResourceMap> {
        Arc::new(ScopedResourceMap {
            scope_id,
            entries: BTreeMap::new(),
        })
    }

    struct CountingPdf {
        objects: HashMap<ObjectRef, PdfObject>,
        terminals: HashMap<ObjectRef, ObjectRef>,
        bytes: Vec<u8>,
        resolve_calls: AtomicUsize,
        terminal_calls: AtomicUsize,
        decoded_calls: AtomicUsize,
    }

    impl ParsedPdf for CountingPdf {
        fn version(&self) -> PdfVersion {
            PdfVersion { major: 1, minor: 7 }
        }

        fn trailer(&self) -> Result<PdfDict> {
            Ok(PdfDict::new())
        }

        fn resolve(&self, reference: ObjectRef) -> Result<PdfObject> {
            self.resolve_calls.fetch_add(1, Ordering::Relaxed);
            let reference = self.terminals.get(&reference).copied().unwrap_or(reference);
            self.objects
                .get(&reference)
                .cloned()
                .ok_or_else(|| Error::Unresolved("fixture object is missing".into()))
        }

        fn terminal_reference(&self, reference: ObjectRef) -> Result<ObjectRef> {
            self.terminal_calls.fetch_add(1, Ordering::Relaxed);
            Ok(self.terminals.get(&reference).copied().unwrap_or(reference))
        }

        fn pages(&self) -> Result<Vec<PageRef>> {
            Ok(Vec::new())
        }

        fn page_dict(&self, _page: PageRef) -> Result<PdfDict> {
            Err(Error::Unresolved("fixture has no pages".into()))
        }

        fn raw_stream(&self, _reference: ObjectRef) -> Result<RawStream> {
            Err(Error::Unresolved("fixture has no raw stream".into()))
        }

        fn decoded_stream(&self, _reference: ObjectRef) -> Result<DecodedStream> {
            self.decoded_calls.fetch_add(1, Ordering::Relaxed);
            Ok(DecodedStream {
                dictionary: PdfDict::new(),
                bytes: self.bytes.clone(),
            })
        }
    }

    #[test]
    fn clones_graphics_state_and_resources_by_shared_handle() {
        let object = Arc::new(PdfObject::Dictionary(BTreeMap::from([(
            b"LargePayload".to_vec(),
            PdfObject::String(vec![0; 1024]),
        )])));
        let font = Arc::new(BoundFont {
            object: Arc::clone(&object),
            cache_key: FontCacheKey::ScopedResource {
                scope_id: 1,
                name: b"F1".to_vec(),
            },
        });
        let graphics = GraphicsState {
            font: Some(Arc::clone(&font)),
            ..GraphicsState::default()
        };
        let resources = Resources {
            fonts: Arc::new(ScopedResourceMap {
                scope_id: 1,
                entries: BTreeMap::from([(b"F1".to_vec(), object)]),
            }),
            xobjects: empty_map(2),
            ext_gstates: empty_map(3),
            shadings: empty_map(4),
        };

        let cloned_graphics = graphics.clone();
        let cloned_resources = resources.clone();

        assert!(Arc::ptr_eq(
            graphics.font.as_ref().expect("font should be selected"),
            cloned_graphics
                .font
                .as_ref()
                .expect("cloned font should remain selected")
        ));
        assert!(Arc::ptr_eq(&resources.fonts, &cloned_resources.fonts));
    }

    #[test]
    fn rejects_non_finite_page_box_coordinates() {
        let pdf = CountingPdf {
            objects: HashMap::new(),
            terminals: HashMap::new(),
            bytes: Vec::new(),
            resolve_calls: AtomicUsize::new(0),
            terminal_calls: AtomicUsize::new(0),
            decoded_calls: AtomicUsize::new(0),
        };
        let extraction = Extraction::new(&pdf, ExtractionLimits::default());
        let page = PdfDict::from([(
            b"CropBox".to_vec(),
            PdfObject::Array(vec![
                PdfObject::Real(f64::NAN),
                PdfObject::Integer(0),
                PdfObject::Integer(100),
                PdfObject::Integer(100),
            ]),
        )]);

        assert!(matches!(
            extraction.page_geometry(&page),
            Err(Error::Unresolved(message)) if message.contains("non-finite")
        ));
    }

    #[test]
    fn reuses_shared_page_resource_snapshots() -> Result<()> {
        let pdf = CountingPdf {
            objects: HashMap::new(),
            terminals: HashMap::new(),
            bytes: Vec::new(),
            resolve_calls: AtomicUsize::new(0),
            terminal_calls: AtomicUsize::new(0),
            decoded_calls: AtomicUsize::new(0),
        };
        let mut extraction = Extraction::new(&pdf, ExtractionLimits::default());
        let snapshot = Arc::new(PdfObject::Dictionary(BTreeMap::from([(
            b"Font".to_vec(),
            PdfObject::Dictionary(BTreeMap::new()),
        )])));

        let first = extraction.page_resources(Some(Arc::clone(&snapshot)))?;
        let second = extraction.page_resources(Some(Arc::clone(&snapshot)))?;

        assert!(Arc::ptr_eq(&first.fonts, &second.fonts));
        assert!(Arc::ptr_eq(&first.xobjects, &second.xobjects));
        assert!(Arc::ptr_eq(&first.ext_gstates, &second.ext_gstates));
        assert_eq!(extraction.page_resource_cache.len(), 1);
        Ok(())
    }

    #[test]
    fn caches_xobject_metadata_and_decoded_bytes_by_object_reference() -> Result<()> {
        let alias = ObjectRef {
            object_number: 7,
            generation: 0,
        };
        let second_alias = ObjectRef {
            object_number: 8,
            generation: 0,
        };
        let terminal = ObjectRef {
            object_number: 9,
            generation: 0,
        };
        let pdf = CountingPdf {
            objects: HashMap::from([(
                terminal,
                PdfObject::Stream(BTreeMap::from([
                    (b"Subtype".to_vec(), PdfObject::Name(b"Form".to_vec())),
                    (
                        b"Resources".to_vec(),
                        PdfObject::Dictionary(BTreeMap::new()),
                    ),
                ])),
            )]),
            terminals: HashMap::from([(alias, terminal), (second_alias, terminal)]),
            bytes: b"% cached form".to_vec(),
            resolve_calls: AtomicUsize::new(0),
            terminal_calls: AtomicUsize::new(0),
            decoded_calls: AtomicUsize::new(0),
        };
        let mut extraction = Extraction::new(&pdf, ExtractionLimits::default());

        let first_xobject = extraction.cached_xobject(alias)?;
        let second_xobject = extraction.cached_xobject(second_alias)?;
        let first_bytes = extraction.decoded_stream_bytes(first_xobject.reference)?;
        let second_bytes = extraction.decoded_stream_bytes(second_xobject.reference)?;

        assert!(Arc::ptr_eq(&first_xobject, &second_xobject));
        assert_eq!(first_xobject.reference, terminal);
        assert!(Arc::ptr_eq(&first_bytes, &second_bytes));
        assert_eq!(pdf.resolve_calls.load(Ordering::Relaxed), 1);
        assert_eq!(pdf.terminal_calls.load(Ordering::Relaxed), 3);
        assert_eq!(pdf.decoded_calls.load(Ordering::Relaxed), 1);
        Ok(())
    }

    #[test]
    fn shares_indirect_resources_and_category_maps_across_aliases() -> Result<()> {
        let form_one = ObjectRef {
            object_number: 10,
            generation: 0,
        };
        let form_two = ObjectRef {
            object_number: 11,
            generation: 0,
        };
        let resources_alias = ObjectRef {
            object_number: 20,
            generation: 0,
        };
        let resources_terminal = ObjectRef {
            object_number: 21,
            generation: 0,
        };
        let font_alias_one = ObjectRef {
            object_number: 30,
            generation: 0,
        };
        let font_alias_two = ObjectRef {
            object_number: 31,
            generation: 0,
        };
        let font_terminal = ObjectRef {
            object_number: 32,
            generation: 0,
        };
        let form = || {
            PdfObject::Stream(BTreeMap::from([
                (b"Subtype".to_vec(), PdfObject::Name(b"Form".to_vec())),
                (b"Resources".to_vec(), PdfObject::Reference(resources_alias)),
            ]))
        };
        let pdf = CountingPdf {
            objects: HashMap::from([
                (form_one, form()),
                (form_two, form()),
                (
                    resources_terminal,
                    PdfObject::Dictionary(BTreeMap::from([(
                        b"Font".to_vec(),
                        PdfObject::Reference(font_alias_one),
                    )])),
                ),
                (
                    font_terminal,
                    PdfObject::Dictionary(BTreeMap::from([(
                        b"F1".to_vec(),
                        PdfObject::Dictionary(BTreeMap::new()),
                    )])),
                ),
            ]),
            terminals: HashMap::from([
                (resources_alias, resources_terminal),
                (font_alias_one, font_terminal),
                (font_alias_two, font_terminal),
            ]),
            bytes: Vec::new(),
            resolve_calls: AtomicUsize::new(0),
            terminal_calls: AtomicUsize::new(0),
            decoded_calls: AtomicUsize::new(0),
        };
        let mut extraction = Extraction::new(&pdf, ExtractionLimits::default());

        let first = extraction.cached_xobject(form_one)?;
        let second = extraction.cached_xobject(form_two)?;
        let (
            CachedXObjectKind::Form {
                resources: Some(first_resources),
                ..
            },
            CachedXObjectKind::Form {
                resources: Some(second_resources),
                ..
            },
        ) = (&first.kind, &second.kind)
        else {
            return Err(Error::Unresolved("fixtures should be Forms".into()));
        };
        assert_eq!(
            first_resources.fonts.scope_id,
            second_resources.fonts.scope_id
        );
        assert!(Arc::ptr_eq(&first_resources.fonts, &second_resources.fonts));

        let direct_one = PdfObject::Dictionary(BTreeMap::from([(
            b"Font".to_vec(),
            PdfObject::Reference(font_alias_one),
        )]));
        let direct_two = PdfObject::Dictionary(BTreeMap::from([(
            b"Font".to_vec(),
            PdfObject::Reference(font_alias_two),
        )]));
        let first_direct = extraction.resources(Some(&direct_one), None)?;
        let second_direct = extraction.resources(Some(&direct_two), None)?;
        assert!(Arc::ptr_eq(&first_direct.fonts, &second_direct.fonts));
        assert_eq!(pdf.resolve_calls.load(Ordering::Relaxed), 4);
        Ok(())
    }

    #[test]
    fn caches_an_ext_gstate_without_a_font() -> Result<()> {
        let pdf = CountingPdf {
            objects: HashMap::new(),
            terminals: HashMap::new(),
            bytes: Vec::new(),
            resolve_calls: AtomicUsize::new(0),
            terminal_calls: AtomicUsize::new(0),
            decoded_calls: AtomicUsize::new(0),
        };
        let mut extraction = Extraction::new(&pdf, ExtractionLimits::default());
        let ext_gstates = Arc::new(ScopedResourceMap {
            scope_id: 4,
            entries: BTreeMap::from([(
                b"GS".to_vec(),
                Arc::new(PdfObject::Dictionary(BTreeMap::from([(
                    b"LargePayload".to_vec(),
                    PdfObject::String(vec![0; 1024]),
                )]))),
            )]),
        });
        let first_resources = Resources {
            fonts: empty_map(5),
            xobjects: empty_map(6),
            ext_gstates: Arc::clone(&ext_gstates),
            shadings: empty_map(9),
        };
        let second_resources = Resources {
            fonts: empty_map(7),
            xobjects: empty_map(8),
            ext_gstates,
            shadings: empty_map(10),
        };
        let operation = Operation {
            operands: vec![Operand::Name(b"GS".to_vec())],
            operator: b"gs".to_vec(),
            index: 0,
            inline_image_digest: None,
        };
        let mut state = InterpreterState::default();

        extraction.apply_ext_gstate(&operation, &first_resources, &mut state)?;
        extraction.apply_ext_gstate(&operation, &second_resources, &mut state)?;

        assert_eq!(extraction.ext_gstate_selections.len(), 1);
        assert!(
            extraction
                .ext_gstate_selections
                .values()
                .all(|selection| selection.font.is_none())
        );
        Ok(())
    }

    #[test]
    fn shares_ext_gstate_positive_and_negative_caches_across_entry_aliases() -> Result<()> {
        let negative_aliases = [
            ObjectRef {
                object_number: 40,
                generation: 0,
            },
            ObjectRef {
                object_number: 41,
                generation: 0,
            },
        ];
        let negative_terminal = ObjectRef {
            object_number: 42,
            generation: 0,
        };
        let positive_aliases = [
            ObjectRef {
                object_number: 50,
                generation: 0,
            },
            ObjectRef {
                object_number: 51,
                generation: 0,
            },
        ];
        let positive_terminal = ObjectRef {
            object_number: 52,
            generation: 0,
        };
        let pdf = CountingPdf {
            objects: HashMap::from([
                (negative_terminal, PdfObject::Dictionary(BTreeMap::new())),
                (
                    positive_terminal,
                    PdfObject::Dictionary(BTreeMap::from([(
                        b"Font".to_vec(),
                        PdfObject::Array(vec![
                            PdfObject::Dictionary(BTreeMap::new()),
                            PdfObject::Integer(10),
                        ]),
                    )])),
                ),
            ]),
            terminals: HashMap::from([
                (negative_aliases[0], negative_terminal),
                (negative_aliases[1], negative_terminal),
                (positive_aliases[0], positive_terminal),
                (positive_aliases[1], positive_terminal),
            ]),
            bytes: Vec::new(),
            resolve_calls: AtomicUsize::new(0),
            terminal_calls: AtomicUsize::new(0),
            decoded_calls: AtomicUsize::new(0),
        };
        let mut extraction = Extraction::new(&pdf, ExtractionLimits::default());
        let resources = |scope_id, negative, positive| Resources {
            fonts: empty_map(scope_id),
            xobjects: empty_map(scope_id + 1),
            shadings: empty_map(scope_id + 3),
            ext_gstates: Arc::new(ScopedResourceMap {
                scope_id: scope_id + 2,
                entries: BTreeMap::from([
                    (
                        b"Negative".to_vec(),
                        Arc::new(PdfObject::Reference(negative)),
                    ),
                    (
                        b"Positive".to_vec(),
                        Arc::new(PdfObject::Reference(positive)),
                    ),
                ]),
            }),
        };
        let first_resources = resources(60, negative_aliases[0], positive_aliases[0]);
        let second_resources = resources(70, negative_aliases[1], positive_aliases[1]);
        let operation = |name: &[u8]| Operation {
            operands: vec![Operand::Name(name.to_vec())],
            operator: b"gs".to_vec(),
            index: 0,
            inline_image_digest: None,
        };
        let mut first_state = InterpreterState::default();
        let mut second_state = InterpreterState::default();

        extraction.apply_ext_gstate(&operation(b"Negative"), &first_resources, &mut first_state)?;
        extraction.apply_ext_gstate(
            &operation(b"Negative"),
            &second_resources,
            &mut second_state,
        )?;
        extraction.apply_ext_gstate(&operation(b"Positive"), &first_resources, &mut first_state)?;
        extraction.apply_ext_gstate(
            &operation(b"Positive"),
            &second_resources,
            &mut second_state,
        )?;

        assert_eq!(extraction.ext_gstate_selections.len(), 2);
        assert_eq!(extraction.bound_fonts.len(), 1);
        assert!(Arc::ptr_eq(
            first_state
                .graphics
                .font
                .as_ref()
                .expect("positive font should be selected"),
            second_state
                .graphics
                .font
                .as_ref()
                .expect("positive font should be shared")
        ));
        assert_eq!(pdf.resolve_calls.load(Ordering::Relaxed), 2);
        Ok(())
    }

    #[test]
    fn caches_shared_indirect_contents_without_losing_duplicates() -> Result<()> {
        let aliases = [
            ObjectRef {
                object_number: 80,
                generation: 0,
            },
            ObjectRef {
                object_number: 81,
                generation: 0,
            },
        ];
        let array = ObjectRef {
            object_number: 82,
            generation: 0,
        };
        let stream = ObjectRef {
            object_number: 83,
            generation: 0,
        };
        let pdf = CountingPdf {
            objects: HashMap::from([
                (array, PdfObject::Array(vec![PdfObject::Reference(stream)])),
                (stream, PdfObject::Stream(BTreeMap::new())),
            ]),
            terminals: HashMap::from([(aliases[0], array), (aliases[1], array)]),
            bytes: Vec::new(),
            resolve_calls: AtomicUsize::new(0),
            terminal_calls: AtomicUsize::new(0),
            decoded_calls: AtomicUsize::new(0),
        };
        let mut extraction = Extraction::new(&pdf, ExtractionLimits::default());
        let contents = PdfObject::Array(vec![
            PdfObject::Reference(aliases[0]),
            PdfObject::Reference(aliases[1]),
        ]);

        assert_eq!(
            extraction.content_streams(Some(&contents))?,
            [stream, stream]
        );
        assert_eq!(pdf.resolve_calls.load(Ordering::Relaxed), 2);
        assert!(Arc::ptr_eq(
            &extraction.content_stream_cache[&aliases[0]],
            &extraction.content_stream_cache[&aliases[1]],
        ));
        Ok(())
    }

    #[test]
    fn bounds_content_dag_summaries_by_stream_invocations() {
        let reference = |object_number| ObjectRef {
            object_number,
            generation: 0,
        };
        let stream = reference(90);
        let array_0 = reference(91);
        let array_1 = reference(92);
        let array_2 = reference(93);
        let array_3 = reference(94);
        let pdf = CountingPdf {
            objects: HashMap::from([
                (stream, PdfObject::Stream(BTreeMap::new())),
                (
                    array_0,
                    PdfObject::Array(vec![PdfObject::Reference(stream)]),
                ),
                (
                    array_1,
                    PdfObject::Array(vec![
                        PdfObject::Reference(array_0),
                        PdfObject::Reference(array_0),
                    ]),
                ),
                (
                    array_2,
                    PdfObject::Array(vec![
                        PdfObject::Reference(array_1),
                        PdfObject::Reference(array_1),
                    ]),
                ),
                (
                    array_3,
                    PdfObject::Array(vec![
                        PdfObject::Reference(array_2),
                        PdfObject::Reference(array_2),
                    ]),
                ),
            ]),
            terminals: HashMap::new(),
            bytes: Vec::new(),
            resolve_calls: AtomicUsize::new(0),
            terminal_calls: AtomicUsize::new(0),
            decoded_calls: AtomicUsize::new(0),
        };
        let mut extraction = Extraction::new(
            &pdf,
            ExtractionLimits {
                max_stream_invocations: 4,
                ..ExtractionLimits::default()
            },
        );
        extraction.stream_invocations = 1;

        assert_eq!(
            extraction
                .content_streams(Some(&PdfObject::Reference(array_2)))
                .expect_err("the expanded DAG must exceed the remaining invocation budget"),
            Error::LimitExceeded {
                resource: "content stream invocations",
                limit: 4,
            }
        );
        assert!(extraction.content_stream_cache.contains_key(&array_1));
        assert_eq!(extraction.content_stream_cache[&array_2].stream_count, 4);

        assert_eq!(
            extraction
                .content_streams(Some(&PdfObject::Reference(array_3)))
                .expect_err("the larger DAG must exceed the global invocation budget"),
            Error::LimitExceeded {
                resource: "content stream invocations",
                limit: 4,
            }
        );
        assert!(!extraction.content_stream_cache.contains_key(&array_3));
    }

    #[test]
    fn caches_content_dag_structure_without_flattened_vectors() -> Result<()> {
        const EXPANDED_STREAMS: usize = 1 << 22;
        const DOUBLING_LEVELS: usize = 21;
        const UNARY_WRAPPERS: usize = 64;

        let reference = |object_number| ObjectRef {
            object_number,
            generation: 0,
        };
        let first_stream = reference(200);
        let second_stream = reference(201);
        let mut objects = HashMap::from([
            (first_stream, PdfObject::Stream(BTreeMap::new())),
            (second_stream, PdfObject::Stream(BTreeMap::new())),
        ]);
        let mut next_object_number = 202;
        let mut root = reference(next_object_number);
        objects.insert(
            root,
            PdfObject::Array(vec![
                PdfObject::Reference(first_stream),
                PdfObject::Reference(second_stream),
            ]),
        );
        let mut retained_items = 2;

        for _ in 0..DOUBLING_LEVELS {
            next_object_number += 1;
            let parent = reference(next_object_number);
            objects.insert(
                parent,
                PdfObject::Array(vec![PdfObject::Reference(root), PdfObject::Reference(root)]),
            );
            root = parent;
            retained_items += 2;
        }
        for _ in 0..UNARY_WRAPPERS {
            next_object_number += 1;
            let parent = reference(next_object_number);
            objects.insert(parent, PdfObject::Array(vec![PdfObject::Reference(root)]));
            root = parent;
            retained_items += 1;
        }

        let pdf = CountingPdf {
            objects,
            terminals: HashMap::new(),
            bytes: Vec::new(),
            resolve_calls: AtomicUsize::new(0),
            terminal_calls: AtomicUsize::new(0),
            decoded_calls: AtomicUsize::new(0),
        };
        let mut extraction = Extraction::new(
            &pdf,
            ExtractionLimits {
                max_nesting_depth: 256,
                max_stream_invocations: EXPANDED_STREAMS,
                ..ExtractionLimits::default()
            },
        );

        let streams = extraction.content_streams(Some(&PdfObject::Reference(root)))?;

        assert_eq!(streams.len(), EXPANDED_STREAMS);
        assert!(
            streams
                .as_chunks::<2>()
                .0
                .iter()
                .all(|pair| *pair == [first_stream, second_stream])
        );
        let cached_items = extraction
            .content_stream_cache
            .values()
            .map(|node| match &node.kind {
                CachedContentNodeKind::Array(items) => items.len(),
                CachedContentNodeKind::Stream(_) | CachedContentNodeKind::Null => 0,
            })
            .sum::<usize>();
        assert_eq!(cached_items, retained_items);
        assert_eq!(
            extraction.content_stream_cache[&root].stream_count,
            EXPANDED_STREAMS
        );
        Ok(())
    }

    #[test]
    fn counts_alternating_content_references_and_arrays() -> Result<()> {
        let reference = |object_number| ObjectRef {
            object_number,
            generation: 0,
        };
        let stream = reference(100);
        let inner_array = reference(101);
        let outer_array = reference(102);
        let pdf = CountingPdf {
            objects: HashMap::from([
                (stream, PdfObject::Stream(BTreeMap::new())),
                (
                    inner_array,
                    PdfObject::Array(vec![PdfObject::Reference(stream)]),
                ),
                (
                    outer_array,
                    PdfObject::Array(vec![PdfObject::Reference(inner_array)]),
                ),
            ]),
            terminals: HashMap::new(),
            bytes: Vec::new(),
            resolve_calls: AtomicUsize::new(0),
            terminal_calls: AtomicUsize::new(0),
            decoded_calls: AtomicUsize::new(0),
        };
        let contents = PdfObject::Reference(outer_array);
        let mut shallow = Extraction::new(
            &pdf,
            ExtractionLimits {
                max_nesting_depth: 3,
                ..ExtractionLimits::default()
            },
        );

        assert_eq!(
            shallow
                .content_streams(Some(&contents))
                .expect_err("the alternating chain has relative depth four"),
            Error::LimitExceeded {
                resource: "page Contents indirection depth",
                limit: 3,
            }
        );

        let mut exact = Extraction::new(
            &pdf,
            ExtractionLimits {
                max_nesting_depth: 4,
                ..ExtractionLimits::default()
            },
        );
        assert_eq!(exact.content_streams(Some(&contents))?, [stream]);
        Ok(())
    }

    #[test]
    fn records_reference_relative_content_depth() -> Result<()> {
        let reference = |object_number| ObjectRef {
            object_number,
            generation: 0,
        };
        let null = reference(105);
        let empty_array = reference(106);
        let stream = reference(107);
        let stream_array = reference(108);
        let pdf = CountingPdf {
            objects: HashMap::from([
                (null, PdfObject::Null),
                (empty_array, PdfObject::Array(Vec::new())),
                (stream, PdfObject::Stream(BTreeMap::new())),
                (
                    stream_array,
                    PdfObject::Array(vec![PdfObject::Reference(stream)]),
                ),
            ]),
            terminals: HashMap::new(),
            bytes: Vec::new(),
            resolve_calls: AtomicUsize::new(0),
            terminal_calls: AtomicUsize::new(0),
            decoded_calls: AtomicUsize::new(0),
        };
        let mut extraction = Extraction::new(&pdf, ExtractionLimits::default());

        assert!(
            extraction
                .content_streams(Some(&PdfObject::Reference(null)))?
                .is_empty()
        );
        assert!(
            extraction
                .content_streams(Some(&PdfObject::Reference(empty_array)))?
                .is_empty()
        );
        assert_eq!(
            extraction.content_streams(Some(&PdfObject::Reference(stream_array)))?,
            [stream]
        );
        assert_eq!(extraction.content_stream_cache[&null].nesting_depth, 1);
        assert_eq!(
            extraction.content_stream_cache[&empty_array].nesting_depth,
            1
        );
        assert_eq!(
            extraction.content_stream_cache[&stream_array].nesting_depth,
            2
        );
        Ok(())
    }

    #[test]
    fn enforces_cached_content_depth_at_the_call_site() -> Result<()> {
        let reference = |object_number| ObjectRef {
            object_number,
            generation: 0,
        };
        let stream = reference(110);
        let array = reference(111);
        let pdf = CountingPdf {
            objects: HashMap::from([
                (stream, PdfObject::Stream(BTreeMap::new())),
                (array, PdfObject::Array(vec![PdfObject::Reference(stream)])),
            ]),
            terminals: HashMap::new(),
            bytes: Vec::new(),
            resolve_calls: AtomicUsize::new(0),
            terminal_calls: AtomicUsize::new(0),
            decoded_calls: AtomicUsize::new(0),
        };
        let limits = ExtractionLimits {
            max_nesting_depth: 2,
            ..ExtractionLimits::default()
        };
        let mut extraction = Extraction::new(&pdf, limits);
        let contents = PdfObject::Reference(array);

        assert_eq!(extraction.content_streams(Some(&contents))?, [stream]);
        assert_eq!(
            extraction
                .content_stream_cache
                .get(&array)
                .expect("the indirect array should be cached")
                .nesting_depth,
            2
        );
        let resolved_before_cache_hit = pdf.resolve_calls.load(Ordering::Relaxed);
        let mut active = HashSet::new();
        assert_eq!(
            extraction
                .summarize_content_object(&contents, 1, &mut active)
                .expect_err("the cached relative depth must be applied to the new call depth"),
            Error::LimitExceeded {
                resource: "page Contents indirection depth",
                limit: 2,
            }
        );
        assert_eq!(
            pdf.resolve_calls.load(Ordering::Relaxed),
            resolved_before_cache_hit
        );
        Ok(())
    }

    #[test]
    fn does_not_cache_cyclic_content_nodes() {
        let first = ObjectRef {
            object_number: 120,
            generation: 0,
        };
        let second = ObjectRef {
            object_number: 121,
            generation: 0,
        };
        let pdf = CountingPdf {
            objects: HashMap::from([
                (first, PdfObject::Array(vec![PdfObject::Reference(second)])),
                (second, PdfObject::Array(vec![PdfObject::Reference(first)])),
            ]),
            terminals: HashMap::new(),
            bytes: Vec::new(),
            resolve_calls: AtomicUsize::new(0),
            terminal_calls: AtomicUsize::new(0),
            decoded_calls: AtomicUsize::new(0),
        };
        let mut extraction = Extraction::new(&pdf, ExtractionLimits::default());

        assert!(matches!(
            extraction.content_streams(Some(&PdfObject::Reference(first))),
            Err(Error::Unresolved(message)) if message.starts_with("cyclic page Contents reference")
        ));
        assert!(!extraction.content_stream_cache.contains_key(&first));
        assert!(!extraction.content_stream_cache.contains_key(&second));
    }

    #[test]
    fn mapped_only_font_selectors_charge_the_shared_byte_budget() -> Result<()> {
        let program = |object_number: u32| {
            (
                ObjectRef {
                    object_number,
                    generation: 0,
                },
                PdfObject::Stream(PdfDict::from([(
                    b"Subtype".to_vec(),
                    PdfObject::Name(b"TrueType".to_vec()),
                )])),
            )
        };
        let font = |reference: ObjectRef| {
            PdfObject::Dictionary(PdfDict::from([
                (b"Subtype".to_vec(), PdfObject::Name(b"TrueType".to_vec())),
                (
                    b"BaseFont".to_vec(),
                    PdfObject::Name(b"FixtureEmbedded".to_vec()),
                ),
                (
                    b"Encoding".to_vec(),
                    PdfObject::Name(b"WinAnsiEncoding".to_vec()),
                ),
                (b"FirstChar".to_vec(), PdfObject::Integer(65)),
                (
                    b"Widths".to_vec(),
                    PdfObject::Array(vec![PdfObject::Integer(600)]),
                ),
                (
                    b"FontDescriptor".to_vec(),
                    PdfObject::Dictionary(PdfDict::from([
                        (b"Ascent".to_vec(), PdfObject::Integer(700)),
                        (b"Descent".to_vec(), PdfObject::Integer(-200)),
                        (b"Flags".to_vec(), PdfObject::Integer(32)),
                        (b"FontFile2".to_vec(), PdfObject::Reference(reference)),
                    ])),
                ),
            ]))
        };
        let pdf = CountingPdf {
            objects: HashMap::from([program(99), program(98)]),
            terminals: HashMap::new(),
            bytes: b"embedded program".to_vec(),
            resolve_calls: AtomicUsize::new(0),
            terminal_calls: AtomicUsize::new(0),
            decoded_calls: AtomicUsize::new(0),
        };
        let reference = |object_number| ObjectRef {
            object_number,
            generation: 0,
        };
        let selection = |name: &[u8], object_number| BoundFont {
            object: Arc::new(font(reference(object_number))),
            cache_key: FontCacheKey::ScopedResource {
                scope_id: 7,
                name: name.to_vec(),
            },
        };
        // Two mapped-only fonts: the embedded program stays lazy, so only the
        // 24-byte selector and one UTF-8 byte per mapped run are charged.
        let mut tight = Extraction::new(
            &pdf,
            ExtractionLimits {
                max_total_decoded_bytes: 40,
                ..ExtractionLimits::default()
            },
        );
        let first = tight.decode_font(&selection(b"F1", 99), b"A")?;
        assert_eq!(first.glyphs.len(), 1);
        assert_eq!(first.glyphs[0].mapping, UnicodeMapping::Mapped("A".into()));
        assert_eq!(tight.decoded_bytes, 25);
        let Err(error) = tight.decode_font(&selection(b"F2", 98), b"A") else {
            panic!("the second selector must not fit the remaining budget");
        };
        assert!(
            matches!(
                error,
                Error::LimitExceeded {
                    resource: "simple-font selector identity bytes",
                    ..
                }
            ),
            "unexpected error: {error:?}"
        );
        assert_eq!(pdf.decoded_calls.load(Ordering::Relaxed), 0);
        let mut sufficient = Extraction::new(
            &pdf,
            ExtractionLimits {
                max_total_decoded_bytes: 50,
                ..ExtractionLimits::default()
            },
        );
        for (name, object_number) in [(b"F1".as_slice(), 99), (b"F2".as_slice(), 98)] {
            let run = sufficient.decode_font(&selection(name, object_number), b"A")?;
            assert_eq!(run.glyphs.len(), 1);
            assert_eq!(run.glyphs[0].mapping, UnicodeMapping::Mapped("A".into()));
        }
        assert_eq!(sufficient.decoded_bytes, 50);
        assert_eq!(pdf.decoded_calls.load(Ordering::Relaxed), 0);
        Ok(())
    }
}
