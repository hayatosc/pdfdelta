//! Convex clips retain their original half-planes rather than rounded intersection
//! vertices. Uncertain arithmetic never certifies glyph visibility or absence.

use std::{cmp::Ordering, sync::Arc};

mod convex_witness;
mod orthogonal;
mod witness;
pub(super) use orthogonal::{OrthogonalGrid, PendingOrthogonal};
pub(super) use witness::{
    FrozenPath, MAX_DEMAND_WORK, PathWitness, SourceOrigin, near_text_demand,
};

use crate::model::deterministic_hypot;

use super::{Error, GlyphPathClipStatus, PathSegment, Rect, Result, Vec2, bounding_rect};

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) enum ClipRegion {
    #[default]
    Unbounded,
    Rectangle(Rect),
    /// Two strictly separated rectangles; the gap remains excluded.
    RectanglePair([Rect; 2]),
    /// Exact rectangular set difference with its certified cutout retained.
    RectangularCutout(RectangularCutout),
    /// Two strictly separated components, retaining the corner and the gap.
    SeparatedCutout(Arc<SeparatedCutout>),
    PendingOrthogonal {
        pending: Arc<PendingOrthogonal>,
        crop: Option<Rect>,
    },
    Orthogonal {
        grid: Arc<OrthogonalGrid>,
        crop: Rect,
    },
    Witness {
        node: Arc<PathWitness>,
        crop: Option<Rect>,
        /// Intersection of all prior bounds and this path's control-point
        /// bound. It stays valid even when the witness proof is refused.
        bounds: Option<Rect>,
    },
    /// Straight-edged polygon with a certified fill rule. Classification is
    /// conservative at every uncertain orientation or boundary contact.
    Polygon(Arc<PolygonClip>),
    /// Curved path flattened conservatively per glyph before polygon
    /// classification.
    CurvedPolygon(Arc<CurvedPolygonClip>),
    Convex(Arc<ConvexClip>),
    Empty,
    Unsupported(Arc<str>),
    /// Unsupported shape whose control-point bounding box is a certified
    /// superset of the clip region.
    UnsupportedBounded(Arc<str>, Rect),
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct ConvexClip {
    bounds: Rect,
    quads: Vec<Quad>,
}

/// A rectangular region with a certified rectangular cutout removed. Strict
/// six-vertex corner and eight-vertex edge-notch constructors certify the
/// boundary. Rectangular intersections retain the exact set difference.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct RectangularCutout {
    bounds: Rect,
    removed: Rect,
}

/// One boundary primitive retained for conservative curved flattening.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum BoundaryEdge {
    Line(PathSegment),
    Cubic([Vec2; 4]),
}

/// Curved-clip polygon before per-glyph flattening. The boundary retains the
/// original cubic controls so the tolerance can be relative to each glyph.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct CurvedPolygonClip {
    edges: Vec<BoundaryEdge>,
    even_odd: bool,
    bounds: Rect,
    reason: Arc<str>,
}

/// Chord tolerance is one sixty-fourth of the glyph box's smaller side. This
/// stays well below glyph size while keeping subdivision bounded.
const CURVE_TOLERANCE_FRACTION: f64 = 1.0 / 64.0;
const MAX_CURVE_DEPTH: u32 = 12;
const MAX_FLATTENED_SEGMENTS: usize = 4_096;

impl CurvedPolygonClip {
    pub(super) fn new(
        edges: Vec<BoundaryEdge>,
        even_odd: bool,
        bounds: Rect,
        reason: Arc<str>,
    ) -> Option<Self> {
        if edges.is_empty()
            || !edges.iter().all(|edge| match edge {
                BoundaryEdge::Line(segment) => {
                    [segment.from.x, segment.from.y, segment.to.x, segment.to.y]
                        .into_iter()
                        .all(f64::is_finite)
                }
                BoundaryEdge::Cubic(controls) => controls
                    .iter()
                    .all(|point| point.x.is_finite() && point.y.is_finite()),
            })
            || !bounds.min.x.is_finite()
            || !bounds.min.y.is_finite()
            || !bounds.max.x.is_finite()
            || !bounds.max.y.is_finite()
            || empty(bounds)
        {
            return None;
        }
        if !edges
            .iter()
            .any(|edge| matches!(edge, BoundaryEdge::Cubic(_)))
        {
            return None;
        }
        Some(Self {
            edges,
            even_odd,
            bounds,
            reason,
        })
    }

    pub(super) fn bounds(&self) -> Rect {
        self.bounds
    }

    pub(super) fn reason(&self) -> String {
        self.reason.to_string()
    }

    pub(super) fn work(&self) -> usize {
        self.edges.len().saturating_mul(256).saturating_add(512)
    }

    pub(super) fn classify(&self, glyph: Rect) -> Result<GlyphPathClipStatus> {
        if disjoint(glyph, self.bounds) {
            return Ok(GlyphPathClipStatus::Outside);
        }
        let side = glyph.max.x - glyph.min.x;
        let height = glyph.max.y - glyph.min.y;
        let smaller = side.min(height);
        let epsilon = CURVE_TOLERANCE_FRACTION * smaller;
        if !epsilon.is_finite() || epsilon <= 0.0 {
            return Err(Error::Unsupported(self.reason.to_string()));
        }
        let mut flattened = Vec::new();
        for edge in &self.edges {
            match edge {
                BoundaryEdge::Line(segment) => flattened.push(*segment),
                BoundaryEdge::Cubic(controls) => {
                    if !flatten_cubic(*controls, epsilon, 0, &mut flattened)? {
                        return Err(Error::Unsupported(self.reason.to_string()));
                    }
                }
            }
        }
        let polygon = PolygonClip::new(
            &flattened,
            self.even_odd,
            Some(self.bounds),
            Arc::clone(&self.reason),
        )
        .ok_or_else(|| Error::Unsupported(self.reason.to_string()))?;
        Ok(polygon.classify_with_margin(glyph, epsilon))
    }
}

fn flatten_cubic(
    controls: [Vec2; 4],
    epsilon: f64,
    depth: u32,
    output: &mut Vec<PathSegment>,
) -> Result<bool> {
    if output.len() >= MAX_FLATTENED_SEGMENTS || depth > MAX_CURVE_DEPTH {
        return Ok(false);
    }
    let [from, control1, control2, to] = controls;
    let deviation = [
        point_chord_distance(control1, from, to),
        point_chord_distance(control2, from, to),
    ];
    if deviation.iter().any(Option::is_none) {
        return Ok(false);
    }
    if deviation.into_iter().flatten().fold(0.0_f64, f64::max) <= epsilon {
        output.push(PathSegment { from, to });
        return Ok(true);
    }
    let a = midpoint(from, control1);
    let b = midpoint(control1, control2);
    let c = midpoint(control2, to);
    let d = midpoint(a, b);
    let e = midpoint(b, c);
    let f = midpoint(d, e);
    if ![a, b, c, d, e, f]
        .into_iter()
        .all(|point| point.x.is_finite() && point.y.is_finite())
    {
        return Ok(false);
    }
    flatten_cubic([from, a, d, f], epsilon, depth + 1, output)?;
    flatten_cubic([f, e, c, to], epsilon, depth + 1, output)
}

fn midpoint(a: Vec2, b: Vec2) -> Vec2 {
    Vec2 {
        x: f64::midpoint(a.x, b.x),
        y: f64::midpoint(a.y, b.y),
    }
}

fn point_chord_distance(point: Vec2, from: Vec2, to: Vec2) -> Option<f64> {
    let dx = to.x - from.x;
    let dy = to.y - from.y;
    let length = deterministic_hypot(dx, dy);
    if !length.is_finite() || length <= f64::EPSILON {
        let point_distance = deterministic_hypot(point.x - from.x, point.y - from.y);
        return point_distance.is_finite().then_some(point_distance);
    }
    let distance = ((point.x - from.x) * dy - (point.y - from.y) * dx).abs() / length;
    distance.is_finite().then_some(distance)
}

/// Straight-edged polygon clip with the source fill rule. Vertex/edge
/// classification is conservative: any boundary contact, uncertain
/// orientation or arithmetic near the boundary yields `PartiallyOutside`.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct PolygonClip {
    edges: Vec<PathSegment>,
    even_odd: bool,
    bounds: Rect,
    reason: Arc<str>,
}

/// Conservative distance to a polygon boundary. Values within this margin are
/// treated as partial rather than inside or outside.
const POLYGON_ERROR_MARGIN: f64 = 1e-9;

impl PolygonClip {
    /// Builds a polygon from straight line/rectangle segments, implicitly
    /// closing each subpath. Returns `None` for non-finite, degenerate, or
    /// fewer-than-three-edge input.
    pub(super) fn new(
        segments: &[PathSegment],
        even_odd: bool,
        bounds: Option<Rect>,
        reason: Arc<str>,
    ) -> Option<Self> {
        if segments.is_empty() {
            return None;
        }
        let mut edges = Vec::with_capacity(segments.len().saturating_add(1));
        let mut subpath_start = segments[0].from;
        let mut current = subpath_start;
        for segment in segments {
            if ![segment.from.x, segment.from.y, segment.to.x, segment.to.y]
                .into_iter()
                .all(f64::is_finite)
            {
                return None;
            }
            if segment.from != current {
                if current != subpath_start {
                    edges.push(PathSegment {
                        from: current,
                        to: subpath_start,
                    });
                }
                subpath_start = segment.from;
                current = subpath_start;
            }
            if segment.from == segment.to {
                continue;
            }
            edges.push(*segment);
            current = segment.to;
        }
        if current != subpath_start {
            edges.push(PathSegment {
                from: current,
                to: subpath_start,
            });
        }
        if edges.len() < 3 {
            return None;
        }
        let bounds = bounds.or_else(|| {
            let mut min = Vec2 {
                x: f64::INFINITY,
                y: f64::INFINITY,
            };
            let mut max = Vec2 {
                x: f64::NEG_INFINITY,
                y: f64::NEG_INFINITY,
            };
            for edge in &edges {
                for point in [edge.from, edge.to] {
                    min.x = min.x.min(point.x);
                    min.y = min.y.min(point.y);
                    max.x = max.x.max(point.x);
                    max.y = max.y.max(point.y);
                }
            }
            (min.x.is_finite() && min.y.is_finite() && max.x.is_finite() && max.y.is_finite())
                .then_some(Rect { min, max })
        })?;
        if empty(bounds) {
            return None;
        }
        Some(Self {
            edges,
            even_odd,
            bounds,
            reason,
        })
    }

    pub(super) fn bounds(&self) -> Rect {
        self.bounds
    }

    pub(super) fn reason(&self) -> String {
        self.reason.to_string()
    }

    pub(super) fn work(&self) -> usize {
        self.edges.len().saturating_mul(16).saturating_add(64)
    }

    fn classify(&self, glyph: Rect) -> GlyphPathClipStatus {
        self.classify_with_margin(glyph, 0.0)
    }

    fn classify_with_margin(&self, glyph: Rect, extra_margin: f64) -> GlyphPathClipStatus {
        if disjoint(glyph, self.bounds) {
            return GlyphPathClipStatus::Outside;
        }
        let margin = POLYGON_ERROR_MARGIN + extra_margin;
        // A polygon vertex inside or on the box proves overlap with the
        // boundary; the box cannot be wholly inside or outside.
        for edge in &self.edges {
            for point in [edge.from, edge.to] {
                if point.x >= glyph.min.x - margin
                    && point.x <= glyph.max.x + margin
                    && point.y >= glyph.min.y - margin
                    && point.y <= glyph.max.y + margin
                {
                    return GlyphPathClipStatus::PartiallyOutside;
                }
            }
        }
        let box_edges = [
            PathSegment {
                from: corners(glyph)[0],
                to: corners(glyph)[1],
            },
            PathSegment {
                from: corners(glyph)[1],
                to: corners(glyph)[2],
            },
            PathSegment {
                from: corners(glyph)[2],
                to: corners(glyph)[3],
            },
            PathSegment {
                from: corners(glyph)[3],
                to: corners(glyph)[0],
            },
        ];
        for edge in &self.edges {
            for box_edge in box_edges {
                if segments_may_intersect(*edge, box_edge, margin) {
                    return GlyphPathClipStatus::PartiallyOutside;
                }
            }
        }
        let corners = corners(glyph);
        let mut inside_count = 0usize;
        for point in corners {
            match self.point_status(point, margin) {
                Some(true) => inside_count += 1,
                Some(false) => {}
                None => return GlyphPathClipStatus::PartiallyOutside,
            }
        }
        if inside_count == corners.len() {
            GlyphPathClipStatus::Inside
        } else if inside_count == 0 {
            GlyphPathClipStatus::Outside
        } else {
            GlyphPathClipStatus::PartiallyOutside
        }
    }

    /// Conservative point membership. `None` means boundary contact,
    /// uncertain orientation, or a point within the error margin.
    fn point_status(&self, point: Vec2, margin: f64) -> Option<bool> {
        let mut winding = 0_i64;
        for edge in &self.edges {
            if point_on_segment(edge.from, edge.to, point, margin) {
                return None;
            }
            if edge.from.y <= point.y {
                if edge.to.y > point.y {
                    match side(edge.from, edge.to, point)? {
                        Ordering::Greater => winding = winding.saturating_add(1),
                        Ordering::Less => {}
                        Ordering::Equal => return None,
                    }
                }
            } else if edge.to.y <= point.y {
                match side(edge.from, edge.to, point)? {
                    Ordering::Less => winding = winding.saturating_sub(1),
                    Ordering::Greater => {}
                    Ordering::Equal => return None,
                }
            }
        }
        Some(if self.even_odd {
            winding % 2 != 0
        } else {
            winding != 0
        })
    }
}

fn point_on_segment(a: Vec2, b: Vec2, point: Vec2, margin: f64) -> bool {
    let dx = b.x - a.x;
    let dy = b.y - a.y;
    let length = deterministic_hypot(dx, dy);
    if !length.is_finite() || length <= f64::EPSILON {
        return deterministic_hypot(point.x - a.x, point.y - a.y) <= margin;
    }
    let distance = ((point.x - a.x) * dy - (point.y - a.y) * dx).abs() / length;
    if !distance.is_finite() || distance > margin {
        return false;
    }
    let min_x = a.x.min(b.x) - margin;
    let max_x = a.x.max(b.x) + margin;
    let min_y = a.y.min(b.y) - margin;
    let max_y = a.y.max(b.y) + margin;
    point.x >= min_x && point.x <= max_x && point.y >= min_y && point.y <= max_y
}

fn segments_may_intersect(a: PathSegment, b: PathSegment, margin: f64) -> bool {
    // Segment-box intersection uses the same conservative orientation test as
    // point membership; any collinearity or uncertainty counts as contact.
    if point_on_segment(a.from, a.to, b.from, margin)
        || point_on_segment(a.from, a.to, b.to, margin)
        || point_on_segment(b.from, b.to, a.from, margin)
        || point_on_segment(b.from, b.to, a.to, margin)
    {
        return true;
    }
    let signs = [
        side(a.from, a.to, b.from),
        side(a.from, a.to, b.to),
        side(b.from, b.to, a.from),
        side(b.from, b.to, a.to),
    ];
    if signs
        .iter()
        .any(|sign| sign.is_none() || *sign == Some(Ordering::Equal))
    {
        return true;
    }
    let [Some(first), Some(second), Some(third), Some(fourth)] = signs else {
        return true;
    };
    first != second && third != fourth
}

/// A rectangle and a certified L boundary whose outer bounds are strictly
/// separated. Both fill rules therefore agree regardless of winding.
/// The fixed allocation keeps the graphics-state enum payload unchanged.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct SeparatedCutout {
    rectangle: Rect,
    corner: RectangularCutout,
}

impl SeparatedCutout {
    /// Prepaid bound for the L proof, separation and fixed allocation/copy.
    /// The caller also retains the ordinary compound-path proof charge.
    pub(super) const PROOF_WORK: usize = RectangularCutout::PROOF_WORK + 128;

    pub(super) fn new(rectangle: Rect, corner: RectangularCutout) -> Option<Self> {
        ([
            rectangle.min.x,
            rectangle.min.y,
            rectangle.max.x,
            rectangle.max.y,
        ]
        .into_iter()
        .all(f64::is_finite)
            && !empty(rectangle)
            && separated(rectangle, corner.bounds))
        .then_some(Self { rectangle, corner })
    }

    fn intersect_rectangle(self, crop: Rect) -> ClipRegion {
        let rectangle = intersection(self.rectangle, crop);
        let corner = self.corner.intersect_rectangle(crop);
        if empty(rectangle) {
            return corner;
        }
        match corner {
            ClipRegion::Empty => ClipRegion::Rectangle(rectangle),
            ClipRegion::Rectangle(other) => rectangle_pair([rectangle, other]),
            ClipRegion::RectangularCutout(corner) => {
                ClipRegion::SeparatedCutout(Arc::new(Self { rectangle, corner }))
            }
            // Corner/rectangle intersection has no other result. Retain
            // uncertainty if its contract is ever extended.
            _ => ClipRegion::Unsupported("uncertified separated corner intersection".into()),
        }
    }

    fn glyph_status(self, glyph: Rect) -> Result<GlyphPathClipStatus> {
        let a = rectangle_status(glyph, self.rectangle);
        let b = self.corner.glyph_status(glyph)?;
        Ok(if [a, b].contains(&GlyphPathClipStatus::Inside) {
            GlyphPathClipStatus::Inside
        } else if a == GlyphPathClipStatus::Outside && b == GlyphPathClipStatus::Outside {
            GlyphPathClipStatus::Outside
        } else {
            // A connected box meeting both strictly separated outer bounds
            // also crosses positive excluded area between the components.
            GlyphPathClipStatus::PartiallyOutside
        })
    }

    fn segment_is_visible(self, segment: PathSegment) -> bool {
        (inside(segment.from, self.rectangle) && inside(segment.to, self.rectangle))
            || self.corner.segment_is_visible(segment)
    }
}

impl RectangularCutout {
    /// Prepaid bound for finite/axis tests, extrema, corner membership and all
    /// twelve cyclic boundary comparisons (at most 72 vertex comparisons),
    /// including fixed metadata construction. No candidate-dependent work is
    /// performed before the caller pays this existing clipping-work budget.
    pub(super) const PROOF_WORK: usize = 512;

    /// Includes finite/axis tests, extrema, two interior vertices, optional
    /// axis transposition, both possible notch sides and all sixteen cyclic
    /// boundary comparisons per side (at most 256 vertex comparisons), plus
    /// the caller's literal closure checks and fixed metadata construction.
    pub(super) const EDGE_PROOF_WORK: usize = 1024;

    /// Certifies one simple eight-edge boundary with a rectangular notch
    /// strictly inside exactly one outer edge. No epsilon, orientation
    /// arithmetic or bounding-box replacement certifies the boundary.
    /// The caller prepays [`Self::EDGE_PROOF_WORK`].
    pub(super) fn from_edge_notch(mut points: [Vec2; 8]) -> Option<Self> {
        if !points.iter().all(|p| p.x.is_finite() && p.y.is_finite())
            || !(0..8).all(|i| {
                let next = points[(i + 1) % 8];
                (points[i].x == next.x) != (points[i].y == next.y)
            })
        {
            return None;
        }
        let mut bounds = Rect {
            min: points[0],
            max: points[0],
        };
        for p in &points[1..] {
            bounds.min.x = bounds.min.x.min(p.x);
            bounds.min.y = bounds.min.y.min(p.y);
            bounds.max.x = bounds.max.x.max(p.x);
            bounds.max.y = bounds.max.y.max(p.y);
        }
        let original_bounds = bounds;
        let mut interiors = [None; 2];
        let mut count = 0;
        for p in points {
            if bounds.min.x < p.x && p.x < bounds.max.x && bounds.min.y < p.y && p.y < bounds.max.y
            {
                if count == 2 {
                    return None;
                }
                interiors[count] = Some(p);
                count += 1;
            }
        }
        let [Some(mut a), Some(mut b)] = interiors else {
            return None;
        };
        fn transpose(p: Vec2) -> Vec2 {
            Vec2 { x: p.y, y: p.x }
        }
        let transposed = if a.y == b.y {
            false
        } else if a.x == b.x {
            true
        } else {
            return None;
        };
        if transposed {
            points = points.map(transpose);
            a = transpose(a);
            b = transpose(b);
            bounds = Rect {
                min: transpose(bounds.min),
                max: transpose(bounds.max),
            };
        }
        let (left, right) = (a.x.min(b.x), a.x.max(b.x));
        if left >= right {
            return None;
        }
        for base in [bounds.min.y, bounds.max.y] {
            let far = if base == bounds.min.y {
                bounds.max.y
            } else {
                bounds.min.y
            };
            let expected = [
                Vec2 {
                    x: bounds.min.x,
                    y: base,
                },
                Vec2 { x: left, y: base },
                Vec2 { x: left, y: a.y },
                Vec2 { x: right, y: a.y },
                Vec2 { x: right, y: base },
                Vec2 {
                    x: bounds.max.x,
                    y: base,
                },
                Vec2 {
                    x: bounds.max.x,
                    y: far,
                },
                Vec2 {
                    x: bounds.min.x,
                    y: far,
                },
            ];
            let matches = [false, true].into_iter().any(|reverse| {
                (0..8).any(|shift| {
                    (0..8).all(|i| {
                        expected[i] == points[(shift + if reverse { 8 - i } else { i }) % 8]
                    })
                })
            });
            if matches {
                let removed = Rect {
                    min: Vec2 {
                        x: left,
                        y: base.min(a.y),
                    },
                    max: Vec2 {
                        x: right,
                        y: base.max(a.y),
                    },
                };
                return Some(Self {
                    bounds: original_bounds,
                    removed: if transposed {
                        Rect {
                            min: transpose(removed.min),
                            max: transpose(removed.max),
                        }
                    } else {
                        removed
                    },
                });
            }
        }
        None
    }

    /// Certifies a simple finite six-edge axis-aligned boundary in either
    /// winding and at any cyclic start. The caller prepays [`Self::PROOF_WORK`].
    pub(super) fn from_l_shape(points: [Vec2; 6]) -> Option<Self> {
        if !points
            .iter()
            .all(|point| point.x.is_finite() && point.y.is_finite())
            || !(0..6).all(|i| {
                let next = points[(i + 1) % 6];
                (points[i].x == next.x) != (points[i].y == next.y)
            })
        {
            return None;
        }
        let mut bounds = Rect {
            min: points[0],
            max: points[0],
        };
        for point in &points[1..] {
            bounds.min.x = bounds.min.x.min(point.x);
            bounds.min.y = bounds.min.y.min(point.y);
            bounds.max.x = bounds.max.x.max(point.x);
            bounds.max.y = bounds.max.y.max(point.y);
        }
        let mut inner = None;
        for point in points {
            if bounds.min.x < point.x
                && point.x < bounds.max.x
                && bounds.min.y < point.y
                && point.y < bounds.max.y
                && inner.replace(point).is_some()
            {
                return None;
            }
        }
        let inner = inner?;
        let mut missing = None;
        for corner in corners(bounds) {
            if !points.contains(&corner) && missing.replace(corner).is_some() {
                return None;
            }
        }
        let missing = missing?;
        let opposite_x = if missing.x == bounds.min.x {
            bounds.max.x
        } else {
            bounds.min.x
        };
        let opposite_y = if missing.y == bounds.min.y {
            bounds.max.y
        } else {
            bounds.min.y
        };
        let expected = [
            Vec2 {
                x: opposite_x,
                y: opposite_y,
            },
            Vec2 {
                x: missing.x,
                y: opposite_y,
            },
            Vec2 {
                x: missing.x,
                y: inner.y,
            },
            inner,
            Vec2 {
                x: inner.x,
                y: missing.y,
            },
            Vec2 {
                x: opposite_x,
                y: missing.y,
            },
        ];
        let cyclic = [false, true].into_iter().any(|reverse| {
            (0..6).any(|shift| {
                (0..6).all(|i| expected[i] == points[(shift + if reverse { 6 - i } else { i }) % 6])
            })
        });
        cyclic.then_some(Self {
            bounds,
            removed: Rect {
                min: Vec2 {
                    x: inner.x.min(missing.x),
                    y: inner.y.min(missing.y),
                },
                max: Vec2 {
                    x: inner.x.max(missing.x),
                    y: inner.y.max(missing.y),
                },
            },
        })
    }

    fn intersect_rectangle(self, rectangle: Rect) -> ClipRegion {
        let bounds = intersection(self.bounds, rectangle);
        if empty(bounds) {
            return ClipRegion::Empty;
        }
        let removed = intersection(self.removed, bounds);
        if empty(removed) {
            return ClipRegion::Rectangle(bounds);
        }
        if contains(removed, bounds) {
            return ClipRegion::Empty;
        }
        ClipRegion::RectangularCutout(Self { bounds, removed })
    }

    fn glyph_status(self, glyph: Rect) -> Result<GlyphPathClipStatus> {
        if empty(glyph) {
            return Err(Error::Unresolved(
                "degenerate glyph bounds for concave clipping".into(),
            ));
        }
        let retained = intersection(self.bounds, glyph);
        if empty(retained) || contains(self.removed, retained) {
            Ok(GlyphPathClipStatus::Outside)
        } else if contains(self.bounds, glyph) && disjoint(glyph, self.removed) {
            Ok(GlyphPathClipStatus::Inside)
        } else {
            // The retained rectangle has positive area outside the cutout.
            // Failing whole inclusion also proves positive excluded area.
            Ok(GlyphPathClipStatus::PartiallyOutside)
        }
    }

    fn segment_is_visible(self, segment: PathSegment) -> bool {
        // These four exact strips partition the rectangular set difference.
        // A segment spanning strips is conservatively held: endpoints alone
        // cannot certify visibility across a concave corner.
        let b = self.bounds;
        let r = self.removed;
        let parts = [
            Rect {
                min: b.min,
                max: Vec2 {
                    x: r.min.x,
                    y: b.max.y,
                },
            },
            Rect {
                min: Vec2 {
                    x: r.max.x,
                    y: b.min.y,
                },
                max: b.max,
            },
            Rect {
                min: Vec2 {
                    x: r.min.x,
                    y: b.min.y,
                },
                max: Vec2 {
                    x: r.max.x,
                    y: r.min.y,
                },
            },
            Rect {
                min: Vec2 {
                    x: r.min.x,
                    y: r.max.y,
                },
                max: Vec2 {
                    x: r.max.x,
                    y: b.max.y,
                },
            },
        ];
        parts
            .into_iter()
            .any(|part| !empty(part) && inside(segment.from, part) && inside(segment.to, part))
    }
}

/// Four counterclockwise vertices with strictly convex turns.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Quad([Vec2; 4]);

impl Quad {
    pub(super) fn new(mut points: [Vec2; 4]) -> Option<Self> {
        let turns = std::array::from_fn::<_, 4, _>(|i| {
            side(points[i], points[(i + 1) % 4], points[(i + 2) % 4])
        });
        if turns.iter().all(|turn| *turn == Some(Ordering::Less)) {
            points.reverse();
        } else if !turns.iter().all(|turn| *turn == Some(Ordering::Greater)) {
            return None;
        }
        Some(Self(points))
    }

    fn rectangle(rect: Rect) -> Self {
        Self(corners(rect))
    }

    fn edges(self) -> impl Iterator<Item = (Vec2, Vec2)> {
        (0..4).map(move |i| (self.0[i], self.0[(i + 1) % 4]))
    }
}

impl ClipRegion {
    /// Sound bounding box of the retained region, when one is available.
    /// Every returned rectangle contains all points that can remain visible
    /// under this clip; none is a sampled or approximated shape.
    pub(super) fn bounds(&self) -> Option<Rect> {
        match self {
            Self::Empty | Self::Unbounded | Self::Unsupported(_) => None,
            Self::Rectangle(rect) | Self::UnsupportedBounded(_, rect) => Some(*rect),
            Self::RectanglePair(parts) => Some(hull(parts[0], parts[1])),
            Self::RectangularCutout(clip) => Some(clip.bounds),
            Self::SeparatedCutout(clip) => Some(hull(clip.rectangle, clip.corner.bounds)),
            Self::PendingOrthogonal { pending, crop } => crop.map_or_else(
                || pending.bounds(),
                |crop| pending.bounds().map(|bounds| intersection(bounds, crop)),
            ),
            Self::Orthogonal { crop, .. } => Some(*crop),
            Self::Witness { crop, bounds, .. } => {
                let mut result = *bounds;
                if let Some(crop) = crop {
                    result = Some(result.map_or(*crop, |bounds| intersection(bounds, *crop)));
                }
                result
            }
            Self::Polygon(clip) => Some(clip.bounds()),
            Self::CurvedPolygon(clip) => Some(clip.bounds()),
            Self::Convex(clip) => Some(clip.bounds),
        }
    }

    /// Keep graphics-state uncertainty until a glyph needs its visibility.
    /// An already empty intersection remains provably empty. Path bounds are
    /// attached only after exact witness and orthogonal upgrades have refused,
    /// so an omitted bound here does not discard the caller's later fallback.
    pub(super) fn intersect_unsupported(&self, reason: String) -> Self {
        if matches!(self, Self::Empty) {
            Self::Empty
        } else {
            Self::Unsupported(reason.into())
        }
    }

    /// Retains the intersection of every known bound. Passing `None` for the
    /// incoming path keeps only previous bounds, which is still a sound
    /// superset of the new region.
    pub(super) fn intersect_unsupported_with_bounds(
        &self,
        reason: String,
        bounds: Option<Rect>,
    ) -> Self {
        if matches!(self, Self::Empty) {
            return Self::Empty;
        }
        let previous = self.bounds();
        let bounds = match (previous, bounds) {
            (Some(previous), Some(next)) => {
                let bounds = intersection(previous, next);
                if empty(bounds) {
                    return Self::Empty;
                }
                Some(bounds)
            }
            (Some(previous), None) => Some(previous),
            (None, Some(next)) => Some(next),
            (None, None) => None,
        };
        match bounds {
            Some(rect) => Self::UnsupportedBounded(reason.into(), rect),
            None => Self::Unsupported(reason.into()),
        }
    }

    /// Bounds both retained-constraint copying and four-corner classification.
    /// The caller charges this against the page's extraction work ceiling.
    pub(super) fn work(&self) -> usize {
        match self {
            Self::Convex(clip) => clip.quads.len().saturating_mul(16),
            Self::RectanglePair(_) => 32,
            // Bounds classification, fixed copying and the conservative
            // four-strip segment proof under the same per-page ceiling.
            Self::RectangularCutout(_) => 64,
            Self::Orthogonal { grid, .. } => grid.work(),
            Self::PendingOrthogonal { .. } => 0,
            Self::Witness { .. } => 0,
            Self::Polygon(clip) => clip.work(),
            Self::CurvedPolygon(clip) => clip.work(),
            // Two classifications, retained constraints and bounded allocation
            // on rectangular intersection share the per-page work ceiling.
            Self::SeparatedCutout(_) => 192,
            _ => 0,
        }
    }

    pub(super) fn intersect_rectangle(&self, rectangle: Rect) -> Self {
        if empty(rectangle) {
            return Self::Empty;
        }
        match self {
            Self::Unbounded => Self::Rectangle(rectangle),
            Self::Empty => Self::Empty,
            Self::Unsupported(_) => self.clone(),
            Self::UnsupportedBounded(reason, bounds) => {
                let bounds = intersection(*bounds, rectangle);
                if empty(bounds) {
                    Self::Empty
                } else {
                    Self::UnsupportedBounded(Arc::clone(reason), bounds)
                }
            }
            Self::Rectangle(current) => {
                let bounds = intersection(*current, rectangle);
                if empty(bounds) {
                    Self::Empty
                } else {
                    Self::Rectangle(bounds)
                }
            }
            Self::Polygon(clip) => {
                self.intersect_unsupported_with_bounds(clip.reason(), Some(rectangle))
            }
            Self::CurvedPolygon(clip) => {
                self.intersect_unsupported_with_bounds(clip.reason(), Some(rectangle))
            }
            Self::Convex(_) => self.intersect_quad(Quad::rectangle(rectangle)),
            Self::RectanglePair(parts) => {
                rectangle_pair(parts.map(|part| intersection(part, rectangle)))
            }
            Self::RectangularCutout(clip) => clip.intersect_rectangle(rectangle),
            Self::SeparatedCutout(clip) => clip.intersect_rectangle(rectangle),
            Self::Witness { node, crop, bounds } => {
                let crop = crop.map_or(rectangle, |old| intersection(old, rectangle));
                if empty(crop) {
                    Self::Empty
                } else {
                    Self::Witness {
                        node: Arc::clone(node),
                        crop: Some(crop),
                        bounds: bounds
                            .map(|bounds| intersection(bounds, rectangle))
                            .or(Some(crop)),
                    }
                }
            }
            Self::PendingOrthogonal { pending, crop } => {
                let crop = crop.map_or(rectangle, |old| intersection(old, rectangle));
                if empty(crop) {
                    Self::Empty
                } else {
                    Self::PendingOrthogonal {
                        pending: Arc::clone(pending),
                        crop: Some(crop),
                    }
                }
            }
            Self::Orthogonal { grid, crop } => {
                let crop = intersection(*crop, rectangle);
                if empty(crop) {
                    Self::Empty
                } else {
                    Self::Orthogonal {
                        grid: Arc::clone(grid),
                        crop,
                    }
                }
            }
        }
    }

    /// Accepts only separated components under a rectangular prior clip.
    /// Other compositions retain uncertainty instead of approximating a union.
    pub(super) fn intersect_rectangle_pair(&self, parts: [Rect; 2]) -> Self {
        if parts.iter().any(|part| empty(*part)) || !separated(parts[0], parts[1]) {
            return self.intersect_unsupported(
                "compound clipping rectangles are not strictly separated".into(),
            );
        }
        match self {
            Self::Unbounded => Self::RectanglePair(parts),
            Self::Rectangle(rectangle) => {
                rectangle_pair(parts.map(|part| intersection(part, *rectangle)))
            }
            Self::Empty | Self::Unsupported(_) | Self::UnsupportedBounded(..) => self.clone(),
            Self::Convex(_)
            | Self::Polygon(_)
            | Self::CurvedPolygon(_)
            | Self::RectanglePair(_)
            | Self::RectangularCutout(_)
            | Self::SeparatedCutout(_)
            | Self::Orthogonal { .. }
            | Self::PendingOrthogonal { .. }
            | Self::Witness { .. } => {
                self.intersect_unsupported("compound clipping composition is not certified".into())
            }
        }
    }

    /// Retains the certified subtraction under a rectangular prior clip;
    /// other compositions remain uncertain rather than dropping constraints.
    pub(super) fn intersect_rectangular_cutout(&self, clip: RectangularCutout) -> Self {
        match self {
            Self::Unbounded => Self::RectangularCutout(clip),
            Self::Rectangle(rectangle) => clip.intersect_rectangle(*rectangle),
            Self::Empty | Self::Unsupported(_) | Self::UnsupportedBounded(..) => self.clone(),
            Self::Convex(_)
            | Self::Polygon(_)
            | Self::CurvedPolygon(_)
            | Self::RectanglePair(_)
            | Self::RectangularCutout(_)
            | Self::SeparatedCutout(_)
            | Self::Orthogonal { .. }
            | Self::PendingOrthogonal { .. }
            | Self::Witness { .. } => {
                self.intersect_unsupported("concave clipping composition is not certified".into())
            }
        }
    }

    /// All previous constraints must remain rectangular; no general union or
    /// concave composition is inferred from component bounds.
    pub(super) fn intersect_separated_cutout(&self, clip: SeparatedCutout) -> Self {
        match self {
            Self::Unbounded => Self::SeparatedCutout(Arc::new(clip)),
            Self::Rectangle(rectangle) => clip.intersect_rectangle(*rectangle),
            Self::Empty | Self::Unsupported(_) => self.clone(),
            _ => self.intersect_unsupported("separated corner composition is not certified".into()),
        }
    }

    pub(super) fn intersect_quad(&self, quad: Quad) -> Self {
        let bounds = bounding_rect(quad.0);
        let (bounds, mut quads) = match self {
            Self::Empty => return Self::Empty,
            Self::Unsupported(_) | Self::UnsupportedBounded(..) => return self.clone(),
            Self::RectanglePair(_)
            | Self::SeparatedCutout(_)
            | Self::Polygon(_)
            | Self::CurvedPolygon(_)
            | Self::Orthogonal { .. }
            | Self::PendingOrthogonal { .. }
            | Self::Witness { .. } => {
                return self.intersect_unsupported(
                    "convex intersection with compound clipping is not certified".into(),
                );
            }
            Self::RectangularCutout(_) => {
                return self.intersect_unsupported(
                    "convex intersection with concave clipping is not certified".into(),
                );
            }
            Self::Unbounded => (bounds, Vec::new()),
            Self::Rectangle(rectangle) => {
                let bounds = intersection(bounds, *rectangle);
                if empty(bounds) {
                    return Self::Empty;
                }
                (bounds, vec![Quad::rectangle(*rectangle)])
            }
            Self::Convex(clip) => {
                let bounds = intersection(bounds, clip.bounds);
                if empty(bounds) {
                    return Self::Empty;
                }
                (bounds, clip.quads.clone())
            }
        };
        quads.push(quad);
        Self::Convex(Arc::new(ConvexClip { bounds, quads }))
    }

    pub(super) fn segment_is_visible(&self, segment: PathSegment) -> bool {
        match self {
            Self::Unbounded => true,
            Self::Empty
            | Self::Unsupported(_)
            | Self::UnsupportedBounded(..)
            | Self::Witness { .. }
            | Self::Polygon(_)
            | Self::CurvedPolygon(_) => false,
            Self::Rectangle(rect) => inside(segment.from, *rect) && inside(segment.to, *rect),
            Self::RectanglePair(parts) => parts
                .iter()
                .any(|rect| inside(segment.from, *rect) && inside(segment.to, *rect)),
            Self::RectangularCutout(clip) => clip.segment_is_visible(segment),
            Self::SeparatedCutout(clip) => clip.segment_is_visible(segment),
            Self::Orthogonal { grid, crop } => grid.segment_is_visible(segment, *crop),
            Self::PendingOrthogonal { .. } => false,
            Self::Convex(clip) => [segment.from, segment.to].into_iter().all(|point| {
                clip.quads
                    .iter()
                    .flat_map(|quad| quad.edges())
                    .all(|(a, b)| {
                        matches!(side(a, b, point), Some(Ordering::Equal | Ordering::Greater))
                    })
            }),
        }
    }

    /// Replaces a metered polygon with its sound bounding box when the shared
    /// clipping budget cannot fund its next classification.
    pub(super) fn downgrade_unaffordable_polygon(&mut self, remaining: usize) {
        let (reason, bounds, work) = match self {
            Self::Polygon(clip) => (clip.reason(), clip.bounds(), clip.work()),
            Self::CurvedPolygon(clip) => (clip.reason(), clip.bounds(), clip.work()),
            _ => return,
        };
        if work > remaining {
            *self = Self::UnsupportedBounded(reason.into(), bounds);
        }
    }

    /// Returns a cheap, sound exclusion when the retained bound is strictly
    /// disjoint from the glyph. Other variants still require their own proof.
    pub(super) fn bounded_outside(&self, glyph: Rect) -> bool {
        match self {
            Self::UnsupportedBounded(_, bounds)
            | Self::Witness {
                bounds: Some(bounds),
                ..
            } => disjoint(glyph, *bounds),
            Self::Polygon(clip) => disjoint(glyph, clip.bounds),
            Self::CurvedPolygon(clip) => disjoint(glyph, clip.bounds()),
            Self::Empty => true,
            _ => false,
        }
    }

    pub(super) fn glyph_status(&self, glyph: Rect) -> Result<GlyphPathClipStatus> {
        match self {
            Self::Witness { node, .. } => Err(Error::Unsupported(node.reason().to_string())),
            Self::Unbounded => Ok(GlyphPathClipStatus::Unclipped),
            Self::Empty => Ok(GlyphPathClipStatus::Outside),
            Self::Rectangle(clip) => Ok(rectangle_status(glyph, *clip)),
            Self::RectanglePair(parts) => {
                let statuses = parts.map(|part| rectangle_status(glyph, part));
                Ok(if statuses.contains(&GlyphPathClipStatus::Inside) {
                    GlyphPathClipStatus::Inside
                } else if statuses
                    .iter()
                    .all(|status| *status == GlyphPathClipStatus::Outside)
                {
                    GlyphPathClipStatus::Outside
                } else {
                    // A connected glyph box cannot be wholly contained in two
                    // separated components unless it is contained in one.
                    GlyphPathClipStatus::PartiallyOutside
                })
            }
            Self::Polygon(clip) => Ok(clip.classify(glyph)),
            Self::CurvedPolygon(clip) => clip.classify(glyph),
            Self::Convex(clip) => clip.glyph_status(glyph),
            Self::RectangularCutout(clip) => clip.glyph_status(glyph),
            Self::SeparatedCutout(clip) => clip.glyph_status(glyph),
            Self::Orthogonal { grid, crop } => grid.glyph_status(glyph, *crop),
            Self::PendingOrthogonal { pending, .. } => {
                Err(Error::Unsupported(pending.reason().to_string()))
            }
            Self::Unsupported(reason) => Err(Error::Unsupported(reason.to_string())),
            Self::UnsupportedBounded(reason, bounds) => {
                if disjoint(glyph, *bounds) {
                    Ok(GlyphPathClipStatus::Outside)
                } else {
                    Err(Error::Unsupported(reason.to_string()))
                }
            }
        }
    }
}

fn hull(a: Rect, b: Rect) -> Rect {
    Rect {
        min: Vec2 {
            x: a.min.x.min(b.min.x),
            y: a.min.y.min(b.min.y),
        },
        max: Vec2 {
            x: a.max.x.max(b.max.x),
            y: a.max.y.max(b.max.y),
        },
    }
}

fn separated(a: Rect, b: Rect) -> bool {
    a.max.x < b.min.x || b.max.x < a.min.x || a.max.y < b.min.y || b.max.y < a.min.y
}

/// Intersections of separated rectangles remain separated or become empty.
fn rectangle_pair(parts: [Rect; 2]) -> ClipRegion {
    match parts.map(empty) {
        [true, true] => ClipRegion::Empty,
        [false, true] => ClipRegion::Rectangle(parts[0]),
        [true, false] => ClipRegion::Rectangle(parts[1]),
        [false, false] => ClipRegion::RectanglePair(parts),
    }
}

impl ConvexClip {
    fn glyph_status(&self, glyph: Rect) -> Result<GlyphPathClipStatus> {
        if disjoint(glyph, self.bounds) {
            return Ok(GlyphPathClipStatus::Outside);
        }
        let points = corners(glyph);
        let mut all_inside = true;
        let mut strictly_inside = [true; 4];
        let mut any_outside = false;
        for (a, b) in self.quads.iter().flat_map(|quad| quad.edges()) {
            let signs = points.map(|point| side(a, b, point));
            if signs
                .iter()
                .all(|sign| matches!(sign, Some(Ordering::Less | Ordering::Equal)))
            {
                return Ok(GlyphPathClipStatus::Outside);
            }
            for (i, sign) in signs.into_iter().enumerate() {
                match sign {
                    Some(Ordering::Greater) => {}
                    Some(Ordering::Equal) => strictly_inside[i] = false,
                    Some(Ordering::Less) => {
                        strictly_inside[i] = false;
                        all_inside = false;
                        any_outside = true;
                    }
                    None => {
                        strictly_inside[i] = false;
                        all_inside = false;
                    }
                }
            }
        }
        if all_inside {
            Ok(GlyphPathClipStatus::Inside)
        } else if any_outside && strictly_inside.into_iter().any(|inside| inside) {
            // A strict interior corner and an exterior corner certify that the
            // glyph rectangle has both included and excluded portions.
            Ok(GlyphPathClipStatus::PartiallyOutside)
        } else {
            Err(Error::Unresolved(
                "glyph relationship to convex clipping region is uncertain".into(),
            ))
        }
    }
}

fn corners(rect: Rect) -> [Vec2; 4] {
    [
        rect.min,
        Vec2 {
            x: rect.max.x,
            y: rect.min.y,
        },
        rect.max,
        Vec2 {
            x: rect.min.x,
            y: rect.max.y,
        },
    ]
}

pub(super) fn empty(rect: Rect) -> bool {
    rect.max.x <= rect.min.x || rect.max.y <= rect.min.y
}

pub(super) fn intersection(a: Rect, b: Rect) -> Rect {
    Rect {
        min: Vec2 {
            x: a.min.x.max(b.min.x),
            y: a.min.y.max(b.min.y),
        },
        max: Vec2 {
            x: a.max.x.min(b.max.x),
            y: a.max.y.min(b.max.y),
        },
    }
}

fn inside(point: Vec2, rect: Rect) -> bool {
    point.x >= rect.min.x && point.x <= rect.max.x && point.y >= rect.min.y && point.y <= rect.max.y
}

fn contains(outer: Rect, inner: Rect) -> bool {
    inside(inner.min, outer) && inside(inner.max, outer)
}

fn rectangle_status(glyph: Rect, clip: Rect) -> GlyphPathClipStatus {
    if disjoint(glyph, clip) {
        GlyphPathClipStatus::Outside
    } else if inside(glyph.min, clip) && inside(glyph.max, clip) {
        GlyphPathClipStatus::Inside
    } else {
        GlyphPathClipStatus::PartiallyOutside
    }
}

fn disjoint(glyph: Rect, clip: Rect) -> bool {
    glyph.max.x <= clip.min.x
        || glyph.min.x >= clip.max.x
        || glyph.max.y <= clip.min.y
        || glyph.min.y >= clip.max.y
}

// Each arithmetic step is rounded outwards. A determinant interval containing
// zero is uncertain, except for collinearity established without arithmetic.
fn side(a: Vec2, b: Vec2, p: Vec2) -> Option<Ordering> {
    if ![a.x, a.y, b.x, b.y, p.x, p.y]
        .into_iter()
        .all(f64::is_finite)
    {
        return None;
    }
    if p == a || p == b || (a.x == b.x && p.x == a.x) || (a.y == b.y && p.y == a.y) {
        return Some(Ordering::Equal);
    }
    let left = multiply(difference(b.x, a.x)?, difference(p.y, a.y)?)?;
    let right = multiply(difference(b.y, a.y)?, difference(p.x, a.x)?)?;
    let low = (left.0 - right.1).next_down();
    let high = (left.1 - right.0).next_up();
    if !low.is_finite() || !high.is_finite() {
        return None;
    }
    if low > 0.0 {
        Some(Ordering::Greater)
    } else if high < 0.0 {
        Some(Ordering::Less)
    } else {
        None
    }
}

fn difference(a: f64, b: f64) -> Option<(f64, f64)> {
    let value = a - b;
    let range = (value.next_down(), value.next_up());
    (range.0.is_finite() && range.1.is_finite()).then_some(range)
}

fn multiply(a: (f64, f64), b: (f64, f64)) -> Option<(f64, f64)> {
    let products = [a.0 * b.0, a.0 * b.1, a.1 * b.0, a.1 * b.1];
    if !products.into_iter().all(f64::is_finite) {
        return None;
    }
    let low = products
        .into_iter()
        .fold(f64::INFINITY, f64::min)
        .next_down();
    let high = products
        .into_iter()
        .fold(f64::NEG_INFINITY, f64::max)
        .next_up();
    (low.is_finite() && high.is_finite()).then_some((low, high))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn point(x: f64, y: f64) -> Vec2 {
        Vec2 { x, y }
    }
    fn rect(x: f64, y: f64, xx: f64, yy: f64) -> Rect {
        Rect {
            min: point(x, y),
            max: point(xx, yy),
        }
    }
    fn diamond(x: f64) -> Quad {
        Quad::new([
            point(x - 4.0, 0.0),
            point(x, -4.0),
            point(x + 4.0, 0.0),
            point(x, 4.0),
        ])
        .expect("strict convex diamond")
    }

    fn l_points() -> [Vec2; 6] {
        [
            point(0.0, 0.0),
            point(4.0, 0.0),
            point(4.0, 2.0),
            point(2.0, 2.0),
            point(2.0, 4.0),
            point(0.0, 4.0),
        ]
    }

    fn notch_points() -> [Vec2; 8] {
        [
            point(0.0, 0.0),
            point(1.0, 0.0),
            point(1.0, 2.0),
            point(3.0, 2.0),
            point(3.0, 0.0),
            point(4.0, 0.0),
            point(4.0, 4.0),
            point(0.0, 4.0),
        ]
    }

    #[test]
    fn edge_notch_constructor_requires_exact_boundary_in_every_orientation() {
        for axis in 0..4 {
            let points = notch_points().map(|p| match axis {
                0 => p,
                1 => point(p.x, -p.y),
                2 => point(p.y, p.x),
                _ => point(-p.y, p.x),
            });
            for shift in 0..8 {
                for reverse in [false, true] {
                    let cyclic = std::array::from_fn(|i| {
                        points[(shift + if reverse { 8 - i } else { i }) % 8]
                    });
                    assert!(RectangularCutout::from_edge_notch(cyclic).is_some());
                }
            }
        }
        let mut skewed = notch_points();
        skewed[1].y = skewed[1].y.next_up();
        assert!(RectangularCutout::from_edge_notch(skewed).is_none());
        let mut crossed = notch_points();
        crossed.swap(2, 6);
        assert!(RectangularCutout::from_edge_notch(crossed).is_none());
        let mut duplicate = notch_points();
        duplicate[2] = duplicate[3];
        assert!(RectangularCutout::from_edge_notch(duplicate).is_none());
        let mut nonfinite = notch_points();
        nonfinite[0].x = f64::NAN;
        assert!(RectangularCutout::from_edge_notch(nonfinite).is_none());
    }

    #[test]
    fn edge_notch_matches_exact_cell_oracle_and_rectangular_crops() -> Result<()> {
        let notch = RectangularCutout::from_edge_notch(notch_points()).expect("certified notch");
        let clip = ClipRegion::Unbounded.intersect_rectangular_cutout(notch);
        assert_eq!(clip.work(), 64);
        for x0 in -1..5 {
            for x1 in x0 + 1..=5 {
                for y0 in -1..5 {
                    for y1 in y0 + 1..=5 {
                        let mut count = 0;
                        for x in x0..x1 {
                            for y in y0..y1 {
                                count += i32::from(
                                    (0..4).contains(&x)
                                        && (0..4).contains(&y)
                                        && (y >= 2 || !(1..3).contains(&x)),
                                );
                            }
                        }
                        let expected = if count == 0 {
                            GlyphPathClipStatus::Outside
                        } else if count == (x1 - x0) * (y1 - y0) {
                            GlyphPathClipStatus::Inside
                        } else {
                            GlyphPathClipStatus::PartiallyOutside
                        };
                        assert_eq!(
                            clip.glyph_status(rect(
                                f64::from(x0),
                                f64::from(y0),
                                f64::from(x1),
                                f64::from(y1)
                            ))?,
                            expected
                        );
                    }
                }
            }
        }
        assert!(matches!(
            clip.intersect_rectangle(rect(1.1, 0.1, 2.9, 1.9)),
            ClipRegion::Empty
        ));
        assert!(matches!(
            clip.intersect_rectangle(rect(0.0, 2.5, 4.0, 4.0)),
            ClipRegion::Rectangle(_)
        ));
        let strip = clip.intersect_rectangle(rect(1.5, 0.0, 2.5, 3.0));
        assert_eq!(
            strip.glyph_status(rect(1.6, 2.1, 2.4, 2.9))?,
            GlyphPathClipStatus::Inside
        );
        assert_eq!(
            strip.glyph_status(rect(1.6, 0.1, 2.4, 1.9))?,
            GlyphPathClipStatus::Outside
        );
        assert!(clip.glyph_status(rect(1.0, 1.0, 1.0, 2.0)).is_err());
        assert!(!clip.segment_is_visible(PathSegment {
            from: point(0.5, 1.0),
            to: point(3.5, 1.0)
        }));
        // Retain the existing conservative cross-strip refusal even where
        // the complete segment happens to lie in the retained set.
        assert!(!clip.segment_is_visible(PathSegment {
            from: point(0.5, 3.0),
            to: point(3.5, 3.0)
        }));
        assert!(clip.segment_is_visible(PathSegment {
            from: point(1.2, 3.0),
            to: point(2.8, 3.0)
        }));
        assert!(matches!(
            clip.intersect_rectangular_cutout(notch),
            ClipRegion::Unsupported(_) | ClipRegion::UnsupportedBounded(..)
        ));
        assert!(matches!(
            ClipRegion::Unbounded
                .intersect_quad(diamond(0.0))
                .intersect_rectangular_cutout(notch),
            ClipRegion::Unsupported(_) | ClipRegion::UnsupportedBounded(..)
        ));
        Ok(())
    }

    #[test]
    fn separated_cutout_matches_exact_cell_oracle_and_crop_normalization() -> Result<()> {
        let corner = RectangularCutout::from_l_shape(l_points()).expect("exact L");
        let parts = SeparatedCutout::new(rect(6.0, 0.0, 7.0, 4.0), corner).expect("separated");
        let clip = ClipRegion::Unbounded.intersect_separated_cutout(parts);
        assert_eq!(clip.work(), 192);
        for x0 in -1..8 {
            for x1 in x0 + 1..=8 {
                for y0 in -1..5 {
                    for y1 in y0 + 1..=5 {
                        let mut included = 0;
                        for x in x0..x1 {
                            for y in y0..y1 {
                                included += i32::from(
                                    (0..4).contains(&y)
                                        && (((0..4).contains(&x) && (x < 2 || y < 2)) || x == 6),
                                );
                            }
                        }
                        let expected = if included == 0 {
                            GlyphPathClipStatus::Outside
                        } else if included == (x1 - x0) * (y1 - y0) {
                            GlyphPathClipStatus::Inside
                        } else {
                            GlyphPathClipStatus::PartiallyOutside
                        };
                        assert_eq!(
                            clip.glyph_status(rect(
                                f64::from(x0),
                                f64::from(y0),
                                f64::from(x1),
                                f64::from(y1)
                            ))?,
                            expected
                        );
                    }
                }
            }
        }
        assert!(matches!(
            clip.intersect_rectangle(rect(5.0, 0.0, 8.0, 4.0)),
            ClipRegion::Rectangle(_)
        ));
        assert!(matches!(
            clip.intersect_rectangle(rect(-1.0, -1.0, 5.0, 5.0)),
            ClipRegion::RectangularCutout(_)
        ));
        assert!(matches!(
            clip.intersect_rectangle(rect(-1.0, -1.0, 8.0, 1.0)),
            ClipRegion::RectanglePair(_)
        ));
        assert!(matches!(
            clip.intersect_rectangle(rect(4.5, 0.0, 5.5, 4.0)),
            ClipRegion::Empty
        ));
        assert!(clip.glyph_status(rect(1.0, 1.0, 1.0, 2.0)).is_err());
        assert!(!clip.segment_is_visible(PathSegment {
            from: point(1.0, 1.0),
            to: point(6.5, 1.0)
        }));
        assert!(clip.segment_is_visible(PathSegment {
            from: point(6.2, 1.0),
            to: point(6.8, 3.0)
        }));
        Ok(())
    }

    #[test]
    fn separated_cutout_retains_prior_constraints_and_rejects_touching_bounds() {
        let corner = RectangularCutout::from_l_shape(l_points()).expect("exact L");
        for rectangle in [
            rect(4.0, 0.0, 5.0, 1.0),
            rect(3.0, 3.0, 5.0, 5.0),
            rect(5.0, 0.0, 5.0, 1.0),
            rect(f64::NAN, 8.0, 9.0, 10.0),
        ] {
            assert!(SeparatedCutout::new(rectangle, corner).is_none());
        }
        let parts = SeparatedCutout::new(rect(6.0, 0.0, 7.0, 4.0), corner).expect("separated");
        for prior in [
            ClipRegion::Unbounded.intersect_rectangular_cutout(corner),
            ClipRegion::Unbounded
                .intersect_rectangle_pair([rect(0.0, 0.0, 1.0, 1.0), rect(2.0, 0.0, 3.0, 1.0)]),
            ClipRegion::Unbounded.intersect_quad(diamond(0.0)),
        ] {
            assert!(matches!(
                prior.intersect_separated_cutout(parts),
                ClipRegion::Unsupported(_) | ClipRegion::UnsupportedBounded(..)
            ));
        }
        let clip = ClipRegion::Unbounded.intersect_separated_cutout(parts);
        assert!(matches!(
            clip.intersect_rectangular_cutout(corner),
            ClipRegion::Unsupported(_) | ClipRegion::UnsupportedBounded(..)
        ));
        assert!(matches!(
            clip.intersect_quad(diamond(0.0)),
            ClipRegion::Unsupported(_) | ClipRegion::UnsupportedBounded(..)
        ));
        assert!(matches!(
            clip.intersect_separated_cutout(parts),
            ClipRegion::Unsupported(_) | ClipRegion::UnsupportedBounded(..)
        ));
    }

    #[test]
    fn corner_cutout_matches_an_independent_exact_cell_oracle() -> Result<()> {
        let shape = RectangularCutout::from_l_shape(l_points()).expect("exact L");
        let clip = ClipRegion::Unbounded.intersect_rectangular_cutout(shape);
        assert_eq!(clip.work(), 64);
        for x0 in -1..5 {
            for x1 in x0 + 1..=5 {
                for y0 in -1..5 {
                    for y1 in y0 + 1..=5 {
                        // Integer-aligned boxes tile into exact unit cells;
                        // no raster or approximate membership is used by the
                        // production proof. This oracle counts cell interiors.
                        let mut included = 0;
                        for x in x0..x1 {
                            for y in y0..y1 {
                                included += i32::from(
                                    (0..4).contains(&x) && (0..4).contains(&y) && (x < 2 || y < 2),
                                );
                            }
                        }
                        let total = (x1 - x0) * (y1 - y0);
                        let expected = if included == 0 {
                            GlyphPathClipStatus::Outside
                        } else if included == total {
                            GlyphPathClipStatus::Inside
                        } else {
                            GlyphPathClipStatus::PartiallyOutside
                        };
                        assert_eq!(
                            clip.glyph_status(rect(
                                f64::from(x0),
                                f64::from(y0),
                                f64::from(x1),
                                f64::from(y1)
                            ))?,
                            expected,
                            "box {x0},{y0}..{x1},{y1}"
                        );
                    }
                }
            }
        }
        assert!(clip.glyph_status(rect(1.0, 1.0, 1.0, 2.0)).is_err());
        assert!(clip.segment_is_visible(PathSegment {
            from: point(0.5, 3.0),
            to: point(1.5, 3.0)
        }));
        assert!(!clip.segment_is_visible(PathSegment {
            from: point(1.0, 3.5),
            to: point(3.5, 1.0)
        }));
        assert_eq!(
            clip.intersect_rectangle(rect(0.0, 0.0, 1.0, 4.0)),
            ClipRegion::Rectangle(rect(0.0, 0.0, 1.0, 4.0))
        );
        assert_eq!(
            clip.intersect_rectangle(rect(2.5, 2.5, 3.5, 3.5)),
            ClipRegion::Empty
        );
        let cropped = clip.intersect_rectangle(rect(1.0, 1.0, 3.0, 3.0));
        assert_eq!(
            cropped.glyph_status(rect(1.25, 2.25, 1.75, 2.75))?,
            GlyphPathClipStatus::Inside
        );
        assert_eq!(
            cropped.glyph_status(rect(2.25, 2.25, 2.75, 2.75))?,
            GlyphPathClipStatus::Outside
        );
        assert!(matches!(
            clip.intersect_quad(diamond(0.0)),
            ClipRegion::Unsupported(_) | ClipRegion::UnsupportedBounded(..)
        ));
        assert!(matches!(
            clip.intersect_rectangular_cutout(shape),
            ClipRegion::Unsupported(_) | ClipRegion::UnsupportedBounded(..)
        ));
        Ok(())
    }

    #[test]
    fn corner_cutout_boundary_proof_is_exact_under_rotations_and_winding() {
        for flip_x in [false, true] {
            for flip_y in [false, true] {
                let points = l_points().map(|p| {
                    point(
                        if flip_x { 4.0 - p.x } else { p.x },
                        if flip_y { 4.0 - p.y } else { p.y },
                    )
                });
                for reverse in [false, true] {
                    for shift in 0..6 {
                        let ordered = std::array::from_fn(|i| {
                            points[(shift + if reverse { 6 - i } else { i }) % 6]
                        });
                        assert!(RectangularCutout::from_l_shape(ordered).is_some());
                    }
                }
            }
        }
        let mut skewed = l_points();
        skewed[2].x = skewed[2].x.next_up();
        assert!(RectangularCutout::from_l_shape(skewed).is_none());
        let mut duplicate = l_points();
        duplicate[4] = duplicate[3];
        assert!(RectangularCutout::from_l_shape(duplicate).is_none());
        let mut crossed = l_points();
        crossed.swap(1, 4);
        assert!(RectangularCutout::from_l_shape(crossed).is_none());
        let mut nonfinite = l_points();
        nonfinite[0].x = f64::INFINITY;
        assert!(RectangularCutout::from_l_shape(nonfinite).is_none());
        assert!(
            RectangularCutout::from_l_shape([
                point(0.0, 0.0),
                point(2.0, 0.0),
                point(4.0, 0.0),
                point(4.0, 4.0),
                point(2.0, 4.0),
                point(0.0, 4.0)
            ])
            .is_none()
        );
    }

    #[test]
    fn separated_rectangles_keep_the_gap_and_prior_intersections() -> Result<()> {
        let pair = ClipRegion::Unbounded
            .intersect_rectangle_pair([rect(0.0, 0.0, 10.0, 2.0), rect(0.0, 4.0, 10.0, 6.0)]);
        for (glyph, expected) in [
            (rect(1.0, 0.5, 2.0, 1.5), GlyphPathClipStatus::Inside),
            (rect(1.0, 2.5, 2.0, 3.5), GlyphPathClipStatus::Outside),
            (
                rect(1.0, 1.0, 2.0, 5.0),
                GlyphPathClipStatus::PartiallyOutside,
            ),
            (
                rect(-1.0, -1.0, 11.0, 7.0),
                GlyphPathClipStatus::PartiallyOutside,
            ),
        ] {
            assert_eq!(pair.glyph_status(glyph)?, expected);
        }
        assert_eq!(pair.work(), 32);
        assert!(!pair.segment_is_visible(PathSegment {
            from: point(1.0, 1.0),
            to: point(1.0, 5.0)
        }));
        assert!(pair.segment_is_visible(PathSegment {
            from: point(1.0, 1.0),
            to: point(2.0, 1.0)
        }));
        assert_eq!(
            pair.intersect_rectangle(rect(0.0, 0.0, 5.0, 1.0)),
            ClipRegion::Rectangle(rect(0.0, 0.0, 5.0, 1.0))
        );
        assert_eq!(
            pair.intersect_rectangle(rect(0.0, 2.5, 5.0, 3.5)),
            ClipRegion::Empty
        );
        assert!(matches!(
            pair.intersect_quad(diamond(0.0)),
            ClipRegion::Unsupported(_) | ClipRegion::UnsupportedBounded(..)
        ));
        assert!(matches!(
            ClipRegion::Unbounded
                .intersect_rectangle_pair([rect(0.0, 0.0, 5.0, 5.0), rect(4.0, 4.0, 6.0, 6.0)]),
            ClipRegion::Unsupported(_) | ClipRegion::UnsupportedBounded(..)
        ));
        assert!(matches!(
            ClipRegion::Unbounded
                .intersect_rectangle_pair([rect(0.0, 0.0, 5.0, 5.0), rect(5.0, 0.0, 6.0, 5.0)]),
            ClipRegion::Unsupported(_) | ClipRegion::UnsupportedBounded(..)
        ));
        Ok(())
    }

    #[test]
    fn convex_intersections_keep_every_half_plane() -> Result<()> {
        let first = ClipRegion::Unbounded.intersect_quad(diamond(0.0));
        let second = first.intersect_quad(diamond(4.0));
        assert_eq!(
            second.glyph_status(rect(1.8, -0.2, 2.2, 0.2))?,
            GlyphPathClipStatus::Inside
        );
        assert_eq!(
            second.glyph_status(rect(-2.1, -0.1, -1.9, 0.1))?,
            GlyphPathClipStatus::Outside
        );
        assert_eq!(
            first.glyph_status(rect(-2.1, -0.1, -1.9, 0.1))?,
            GlyphPathClipStatus::Inside
        );
        let third = second.intersect_rectangle(rect(2.0, -1.0, 3.0, 1.0));
        assert_eq!(
            third.glyph_status(rect(1.8, -0.2, 2.2, 0.2))?,
            GlyphPathClipStatus::PartiallyOutside
        );
        let empty = third.intersect_rectangle(rect(10.0, 10.0, 20.0, 20.0));
        assert_eq!(empty, ClipRegion::Empty);
        assert_eq!(empty.intersect_quad(diamond(0.0)), ClipRegion::Empty);
        Ok(())
    }

    #[test]
    fn uncertain_boundary_and_unproved_overlap_remain_unresolved() {
        assert_eq!(
            side(point(0.0, 0.0), point(1.0, 1.0), point(0.5, 0.5)),
            None
        );
        assert_eq!(
            side(point(-f64::MAX, 0.0), point(f64::MAX, 1.0), point(0.0, 1.0)),
            None
        );
        let clip = ClipRegion::Unbounded.intersect_quad(diamond(0.0));
        assert!(matches!(
            clip.glyph_status(rect(-10.0, -10.0, 10.0, 10.0)),
            Err(Error::Unresolved(_))
        ));
        assert!(!clip.segment_is_visible(PathSegment {
            from: point(2.0, 2.0),
            to: point(3.0, 1.0)
        }));
    }

    #[test]
    fn rejects_concave_crossed_degenerate_and_nonfinite_quads() {
        for points in [
            [
                point(0.0, 0.0),
                point(4.0, 0.0),
                point(1.0, 1.0),
                point(0.0, 4.0),
            ],
            [
                point(0.0, 0.0),
                point(4.0, 4.0),
                point(0.0, 4.0),
                point(4.0, 0.0),
            ],
            [
                point(0.0, 0.0),
                point(1.0, 1.0),
                point(2.0, 2.0),
                point(3.0, 3.0),
            ],
            [
                point(f64::INFINITY, 0.0),
                point(1.0, 1.0),
                point(2.0, 2.0),
                point(3.0, 3.0),
            ],
        ] {
            assert!(Quad::new(points).is_none());
        }
    }

    fn polygon(points: &[(f64, f64)], even_odd: bool) -> PolygonClip {
        let segments = (0..points.len())
            .map(|index| PathSegment {
                from: point(points[index].0, points[index].1),
                to: point(
                    points[(index + 1) % points.len()].0,
                    points[(index + 1) % points.len()].1,
                ),
            })
            .collect::<Vec<_>>();
        PolygonClip::new(&segments, even_odd, None, Arc::from("test polygon"))
            .expect("simple polygon")
    }

    fn ring(even_odd: bool) -> PolygonClip {
        let mut segments = Vec::new();
        for points in [
            &[(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0)][..],
            &[(3.0, 3.0), (7.0, 3.0), (7.0, 7.0), (3.0, 7.0)][..],
        ] {
            for index in 0..points.len() {
                segments.push(PathSegment {
                    from: point(points[index].0, points[index].1),
                    to: point(
                        points[(index + 1) % points.len()].0,
                        points[(index + 1) % points.len()].1,
                    ),
                });
            }
        }
        PolygonClip::new(&segments, even_odd, None, Arc::from("test ring")).expect("ring polygon")
    }

    #[test]
    fn polygon_classifies_inside_outside_partial_and_even_odd_holes() {
        let square = polygon(&[(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0)], false);
        assert_eq!(
            square.classify(rect(2.0, 2.0, 3.0, 3.0)),
            GlyphPathClipStatus::Inside
        );
        assert_eq!(
            square.classify(rect(20.0, 20.0, 21.0, 21.0)),
            GlyphPathClipStatus::Outside
        );
        assert_eq!(
            square.classify(rect(9.0, 9.0, 11.0, 11.0)),
            GlyphPathClipStatus::PartiallyOutside
        );
        let even_odd = ring(true);
        assert_eq!(
            even_odd.classify(rect(4.0, 4.0, 5.0, 5.0)),
            GlyphPathClipStatus::Outside
        );
        assert_eq!(
            even_odd.classify(rect(1.0, 1.0, 2.0, 2.0)),
            GlyphPathClipStatus::Inside
        );
        assert_eq!(
            even_odd.classify(rect(6.0, 6.0, 8.0, 8.0)),
            GlyphPathClipStatus::PartiallyOutside
        );
        let nonzero = ring(false);
        assert_eq!(
            nonzero.classify(rect(4.0, 4.0, 5.0, 5.0)),
            GlyphPathClipStatus::Inside
        );
        assert!(square.work() >= 64);
    }

    #[test]
    fn polygon_boundary_contact_and_margin_are_partial() {
        let square = polygon(&[(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0)], false);
        assert_eq!(
            square.classify(rect(0.0, 2.0, 2.0, 3.0)),
            GlyphPathClipStatus::PartiallyOutside
        );
        assert_eq!(
            square.classify(rect(5.0, 5.0, 5.0, 6.0)),
            GlyphPathClipStatus::PartiallyOutside
        );
    }

    fn circle_edges(radius: f64) -> Vec<BoundaryEdge> {
        let k = radius * 0.552_284_749_830_793_4;
        [
            [(radius, 0.0), (radius, k), (k, radius), (0.0, radius)],
            [(0.0, radius), (-k, radius), (-radius, k), (-radius, 0.0)],
            [(-radius, 0.0), (-radius, -k), (-k, -radius), (0.0, -radius)],
            [(0.0, -radius), (k, -radius), (radius, -k), (radius, 0.0)],
        ]
        .into_iter()
        .map(|points| BoundaryEdge::Cubic(points.map(|(x, y)| point(x, y))))
        .collect()
    }

    fn curved_circle(radius: f64, even_odd: bool) -> CurvedPolygonClip {
        CurvedPolygonClip::new(
            circle_edges(radius),
            even_odd,
            rect(-radius, -radius, radius, radius),
            Arc::from("test curved polygon"),
        )
        .expect("curved circle")
    }

    #[test]
    fn curved_flattening_classifies_inside_outside_partial_and_annulus() -> Result<()> {
        let circle = curved_circle(10.0, false);
        assert_eq!(
            circle.classify(rect(-1.0, -1.0, 1.0, 1.0))?,
            GlyphPathClipStatus::Inside
        );
        assert_eq!(
            circle.classify(rect(12.0, 12.0, 13.0, 13.0))?,
            GlyphPathClipStatus::Outside
        );
        assert_eq!(
            circle.classify(rect(8.0, 8.0, 9.0, 9.0))?,
            GlyphPathClipStatus::Outside
        );
        assert_eq!(
            circle.classify(rect(9.5, -0.5, 10.5, 0.5))?,
            GlyphPathClipStatus::PartiallyOutside
        );
        let mut annulus_edges = circle_edges(10.0);
        annulus_edges.extend(circle_edges(5.0));
        let annulus = CurvedPolygonClip::new(
            annulus_edges,
            true,
            rect(-10.0, -10.0, 10.0, 10.0),
            Arc::from("test annulus"),
        )
        .expect("annulus");
        assert_eq!(
            annulus.classify(rect(-1.0, -1.0, 1.0, 1.0))?,
            GlyphPathClipStatus::Outside
        );
        assert_eq!(
            annulus.classify(rect(6.0, -1.0, 8.0, 1.0))?,
            GlyphPathClipStatus::Inside
        );
        Ok(())
    }

    #[test]
    fn curved_flattening_budget_exhaustion_stays_unsupported() {
        let circle = curved_circle(10.0, false);
        assert!(circle.classify(rect(0.0, 0.0, 1e-6, 1e-6)).is_err());
    }

    #[test]
    fn rectangle_clips_preserve_zero_width_glyph_classification() -> Result<()> {
        let clip = ClipRegion::Rectangle(rect(0.0, 0.0, 10.0, 10.0));
        assert_eq!(
            clip.glyph_status(rect(5.0, 2.0, 5.0, 3.0))?,
            GlyphPathClipStatus::Inside
        );
        Ok(())
    }

    #[test]
    fn unsupported_bounds_keep_the_intersection_and_exclude_only_disjoint_glyphs() -> Result<()> {
        let clip = ClipRegion::Rectangle(rect(0.0, 0.0, 10.0, 10.0))
            .intersect_unsupported_with_bounds(
                "uncertified shape".into(),
                Some(rect(5.0, 5.0, 20.0, 20.0)),
            );
        assert!(matches!(
            &clip,
            ClipRegion::UnsupportedBounded(_, bounds) if *bounds == rect(5.0, 5.0, 10.0, 10.0)
        ));
        assert_eq!(
            clip.glyph_status(rect(0.0, 0.0, 4.0, 4.0))?,
            GlyphPathClipStatus::Outside
        );
        // Any overlap, including a glyph wholly inside the bound, keeps the
        // original uncertainty rather than claiming visibility.
        assert!(clip.glyph_status(rect(9.0, 9.0, 11.0, 11.0)).is_err());
        assert!(clip.glyph_status(rect(6.0, 6.0, 7.0, 7.0)).is_err());

        let narrowed = clip.intersect_rectangle(rect(0.0, 0.0, 6.0, 6.0));
        assert!(matches!(
            &narrowed,
            ClipRegion::UnsupportedBounded(_, bounds) if *bounds == rect(5.0, 5.0, 6.0, 6.0)
        ));
        let empty = narrowed.intersect_unsupported_with_bounds(
            "later shape".into(),
            Some(rect(20.0, 20.0, 30.0, 30.0)),
        );
        assert_eq!(empty, ClipRegion::Empty);
        Ok(())
    }
}
