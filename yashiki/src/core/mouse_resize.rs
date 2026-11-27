//! Mouse resize: turning a user's drag of a tiled window edge into layout changes.
//!
//! When the user drags an edge of a tiled window, macOS resizes the window natively
//! and yashiki receives `AXWindowResized` / `AXWindowMoved`. This module compares the
//! window's live frame against the frame the layout gave it when the drag started and
//! decides, per edge, what the user meant:
//!
//! - An edge that sat on the outer-gap boundary adjusts that side of the outer gap.
//! - Any other edge is forwarded to the layout engine as `drag-edge`, which may map it
//!   onto its own parameters (e.g. tatami's main/stack divider) or reject it.
//!
//! Everything here is pure so it can be unit tested; the app layer owns the timer,
//! mouse-button polling and retiling.

use std::time::Instant;

use yashiki_ipc::OuterGap;

use super::{Rect, WindowId};
use crate::macos::DisplayId;

/// An edge has to move at least this far (in points) to count as dragged.
/// Filters out rounding noise between the layout frame and what the app accepted.
const MOVE_THRESHOLD: i32 = 2;

/// An edge within this distance of the outer-gap boundary counts as touching it.
const BOUNDARY_TOLERANCE: i32 = 2;

/// How close the cursor must be to a moved edge for a resize to count as the
/// user grabbing that edge. Generous enough for apps that resize in steps
/// (terminals snap to character cells), tight enough to reject an app resizing
/// itself while the user happens to hold the button elsewhere.
const GRAB_TOLERANCE: f64 = 48.0;

/// How close the mouse-down must be to an edge of the window's pre-drag frame.
/// macOS's resize handle extends a few points either side of the edge; the extra
/// room covers apps whose actual frame is a little off their laid-out frame.
const PRESS_TOLERANCE: f64 = 20.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edge {
    Left,
    Right,
    Top,
    Bottom,
}

impl Edge {
    pub fn as_str(self) -> &'static str {
        match self {
            Edge::Left => "left",
            Edge::Right => "right",
            Edge::Top => "top",
            Edge::Bottom => "bottom",
        }
    }
}

/// What a single dragged edge should change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdgeAdjustment {
    /// Set one side of the outer gap to `value`.
    OuterGap { edge: Edge, value: u32 },
    /// Ask the layout engine to move `edge` to `position`, in layout coordinates
    /// (relative to the top-left of the area inside the outer gap).
    Layout { edge: Edge, position: i32 },
}

/// The frames outer gaps are computed against on one display.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GapFrame {
    /// Edges gaps are measured from (usable area or physical screen).
    pub origin: Rect,
    /// Area windows must stay inside (excludes what the OS reserves at the top).
    pub usable: Rect,
}

impl GapFrame {
    /// Gaps measured from the usable area itself.
    #[cfg(test)]
    pub fn flat(frame: Rect) -> Self {
        Self {
            origin: frame,
            usable: frame,
        }
    }

    fn area(&self, gap: &OuterGap) -> Rect {
        super::tiling_area(&self.usable, &self.origin, gap)
    }
}

/// What a drag does to the layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragKind {
    /// Dragging edges: outer edges change gaps, interior edges go to the layout.
    Resize,
    /// Dragging the whole window (with the move modifier held): the display's
    /// tiled area follows it by shifting the outer gaps.
    Move,
}

/// An in-progress drag of one tiled window.
#[derive(Debug, Clone)]
pub struct ResizeSession {
    pub kind: DragKind,
    pub window_id: WindowId,
    pub display_id: DisplayId,
    /// The window's tile (the frame yashiki laid it out at) when the drag started.
    /// Decides which edges sit on the outer-gap boundary and where to pin edges.
    pub baseline: Rect,
    /// The window's actual frame when the mouse went down. Can differ from
    /// `baseline` for apps that refuse their tile size (fixed-size windows, apps that
    /// snap to character cells). Decides which edges the user actually moved.
    pub start: Rect,
    /// The display's gap frames when the drag started.
    pub gap_frame: GapFrame,
    /// The outer gap when the drag started. Gap edits are computed from this so
    /// live retiles (which change the current gap) don't feed back into the math.
    pub baseline_gap: OuterGap,
    /// Layout engine for the display the window is on.
    pub layout_name: String,
    /// Most recent frame reported by the window.
    pub latest: Rect,
    /// `latest` changed since the last time adjustments were applied.
    pub dirty: bool,
    pub started_at: Instant,
    /// When `latest` last changed. A drag only ends once the window has settled.
    pub last_change: Instant,
}

impl ResizeSession {
    /// Record a new frame from the dragged window. Returns true if it differs
    /// from the last one seen.
    pub fn update(&mut self, frame: Rect) -> bool {
        if frame == self.latest {
            return false;
        }
        self.latest = frame;
        self.dirty = true;
        self.last_change = Instant::now();
        true
    }

    pub fn adjustments(&self) -> Vec<EdgeAdjustment> {
        if self.kind == DragKind::Move {
            return compute_move(
                &self.start,
                &self.latest,
                &self.gap_frame,
                &self.baseline_gap,
            );
        }
        compute_adjustments(
            &self.baseline,
            &self.start,
            &self.latest,
            &self.gap_frame,
            &self.baseline_gap,
        )
    }
}

/// True if going from `start` to `current` is a user dragging edges rather than
/// moving the window.
///
/// - `start_measured`: `start` is the window's real frame, recorded when the
///   button went down. Moving a window by its title bar keeps its exact size, so
///   any size change is a resize. That includes Option-drags, which move both
///   edges of an axis (in opposite directions, or the same one if Option is
///   toggled mid-drag).
/// - Otherwise `start` is only a guess (the remembered tile), and its size can be
///   off (e.g. a fixed-size app that refused its tile size). Then a move would
///   look like a size change, so also require that at most one edge per axis
///   moved: a move shifts both. Option-drags are missed in this fallback.
pub fn is_resize(start: &Rect, current: &Rect, start_measured: bool) -> bool {
    if start_measured {
        return current.width != start.width || current.height != start.height;
    }
    let s = edges(start);
    let c = edges(current);
    let moved = |a: i32, b: i32| (a - b).abs() >= MOVE_THRESHOLD;
    let size_changed = moved(current.width as i32, start.width as i32)
        || moved(current.height as i32, start.height as i32);
    let both_x = moved(c.left, s.left) && moved(c.right, s.right);
    let both_y = moved(c.top, s.top) && moved(c.bottom, s.bottom);
    size_changed && !both_x && !both_y
}

/// True if going from `start` to `current` moved the window without resizing it.
pub fn is_move(start: &Rect, current: &Rect) -> bool {
    let moved = |a: i32, b: i32| (a - b).abs() >= MOVE_THRESHOLD;
    let same_size = !moved(current.width as i32, start.width as i32)
        && !moved(current.height as i32, start.height as i32);
    same_size && (moved(current.x, start.x) || moved(current.y, start.y))
}

/// True if `point` lies inside `rect`.
pub fn point_in_rect(rect: &Rect, (x, y): (f64, f64)) -> bool {
    x >= rect.x as f64
        && x <= (rect.x + rect.width as i32) as f64
        && y >= rect.y as f64
        && y <= (rect.y + rect.height as i32) as f64
}

/// Outer gaps that shift the display's tiled area by how far the window moved
/// from `start` to `current`, as `OuterGap` adjustments for all four sides.
///
/// The area keeps its size and stops at the usable edges (never under the menu
/// bar / notch); gaps are measured from `frame.origin` like everywhere else.
pub fn compute_move(
    start: &Rect,
    current: &Rect,
    frame: &GapFrame,
    gap: &OuterGap,
) -> Vec<EdgeAdjustment> {
    let area = edges(&frame.area(gap));
    let usable = edges(&frame.usable);
    let origin = edges(&frame.origin);
    // Clamp so the area keeps its size and stays inside the usable region. If the
    // area somehow doesn't fit, `max` wins and it doesn't move on that axis.
    let dx = (current.x - start.x)
        .min(usable.right - area.right)
        .max(usable.left - area.left);
    let dy = (current.y - start.y)
        .min(usable.bottom - area.bottom)
        .max(usable.top - area.top);
    let value = |v: i32| v.max(0) as u32;
    vec![
        EdgeAdjustment::OuterGap {
            edge: Edge::Left,
            value: value(area.left + dx - origin.left),
        },
        EdgeAdjustment::OuterGap {
            edge: Edge::Right,
            value: value(origin.right - (area.right + dx)),
        },
        EdgeAdjustment::OuterGap {
            edge: Edge::Top,
            value: value(area.top + dy - origin.top),
        },
        EdgeAdjustment::OuterGap {
            edge: Edge::Bottom,
            value: value(origin.bottom - (area.bottom + dy)),
        },
    ]
}

/// True if `cursor` is on (within [`GRAB_TOLERANCE`] of) an edge of `current`
/// that moved relative to `baseline`, i.e. the user is plausibly dragging it.
///
/// Fallback for when the mouse-down location is unknown; it depends on reading
/// the cursor promptly and is less reliable under load than [`press_on_moved_edge`].
pub fn cursor_grabs_moved_edge(baseline: &Rect, current: &Rect, cursor: (f64, f64)) -> bool {
    point_on_moved_edge(current, baseline, current, cursor, GRAB_TOLERANCE)
}

/// True if the mouse-down at `press` landed on an edge of the window's frame before
/// the drag (`baseline`) that has since moved. Unlike the cursor check, this does not
/// depend on when the resize notification is processed.
pub fn press_on_moved_edge(baseline: &Rect, current: &Rect, press: (f64, f64)) -> bool {
    point_on_moved_edge(baseline, baseline, current, press, PRESS_TOLERANCE)
}

/// Is `point` within `tolerance` of an edge of `reference`, for an edge that moved
/// between `baseline` and `current`?
fn point_on_moved_edge(
    reference: &Rect,
    baseline: &Rect,
    current: &Rect,
    point: (f64, f64),
    tolerance: f64,
) -> bool {
    let r = edges(reference);
    let b = edges(baseline);
    let c = edges(current);
    let (x, y) = point;
    let t = tolerance;
    let moved = |a: i32, b: i32| (a - b).abs() >= MOVE_THRESHOLD;
    let within_x = x >= r.left as f64 - t && x <= r.right as f64 + t;
    let within_y = y >= r.top as f64 - t && y <= r.bottom as f64 + t;
    let near = |pos: f64, edge: i32| (pos - edge as f64).abs() <= t;

    (moved(c.left, b.left) && within_y && near(x, r.left))
        || (moved(c.right, b.right) && within_y && near(x, r.right))
        || (moved(c.top, b.top) && within_x && near(y, r.top))
        || (moved(c.bottom, b.bottom) && within_x && near(y, r.bottom))
}

struct Edges {
    left: i32,
    right: i32,
    top: i32,
    bottom: i32,
}

fn edges(r: &Rect) -> Edges {
    Edges {
        left: r.x,
        right: r.x + r.width as i32,
        top: r.y,
        bottom: r.y + r.height as i32,
    }
}

/// Work out which edges moved between `start` (actual frame before the drag) and
/// `current`, and what each should change. `baseline` is the window's tile, used
/// to tell outer-boundary edges from interior ones and to pin edges. `frame` and
/// `gap` describe the layout area at the start of the drag; gap values are
/// measured from `frame.origin`.
///
/// Changing an outer gap resizes the whole layout area, which would make the
/// layout engine shift interior edges (e.g. tatami keeps the main *ratio*, so a
/// wider left gap drags the divider along). To keep only the grabbed edge moving,
/// an outer-gap drag also pins the window's opposite edge, if it is interior, at
/// its starting screen position via a `Layout` adjustment.
pub fn compute_adjustments(
    baseline: &Rect,
    start: &Rect,
    current: &Rect,
    frame: &GapFrame,
    gap: &OuterGap,
) -> Vec<EdgeAdjustment> {
    let b = edges(baseline);
    let s = edges(start);
    let c = edges(current);
    let d = edges(&frame.origin);

    // Boundary of the area the layout engine tiled into at the start of the drag.
    let area = edges(&frame.area(gap));

    let near = |a: i32, b: i32| (a - b).abs() <= BOUNDARY_TOLERANCE;
    let moved = |a: i32, b: i32| (a - b).abs() >= MOVE_THRESHOLD;
    // An edge is on the outer boundary if either the recorded tile or the window's
    // real position at press puts it there. The recorded tile can be stale (e.g. a
    // slow app still settling after a tag switch when Yashiki stopped listening),
    // and a stale tile alone would turn an outer-gap drag into a divider drag.
    let on_boundary = |tile: i32, start: i32, edge: i32| near(tile, edge) || near(start, edge);
    // Gap size measured from the display edge, never negative.
    let gap_value = |v: i32| v.max(0) as u32;

    // (edge, tile, start, current, on outer boundary, gap value if it were a gap edge)
    let sides = [
        (
            Edge::Left,
            b.left,
            s.left,
            c.left,
            on_boundary(b.left, s.left, area.left),
            gap_value(c.left - d.left),
        ),
        (
            Edge::Right,
            b.right,
            s.right,
            c.right,
            on_boundary(b.right, s.right, area.right),
            gap_value(d.right - c.right),
        ),
        (
            Edge::Top,
            b.top,
            s.top,
            c.top,
            on_boundary(b.top, s.top, area.top),
            gap_value(c.top - d.top),
        ),
        (
            Edge::Bottom,
            b.bottom,
            s.bottom,
            c.bottom,
            on_boundary(b.bottom, s.bottom, area.bottom),
            gap_value(d.bottom - c.bottom),
        ),
    ];

    // Gap edits first: layout positions are expressed relative to the new area.
    let mut out: Vec<EdgeAdjustment> = sides
        .iter()
        .filter(|&&(_, _, start, cur, boundary, _)| boundary && moved(cur, start))
        .map(|&(edge, _, _, _, _, value)| EdgeAdjustment::OuterGap { edge, value })
        .collect();
    let new_area = edges(&frame.area(&apply_gap_adjustments(*gap, &out)));
    let to_layout = |edge: Edge, screen: i32| EdgeAdjustment::Layout {
        edge,
        position: match edge {
            Edge::Left | Edge::Right => screen - new_area.left,
            Edge::Top | Edge::Bottom => screen - new_area.top,
        },
    };

    let mut layout = Vec::new();
    for &(edge, base, start, cur, boundary, _) in &sides {
        if boundary {
            continue;
        }
        if moved(cur, start) {
            // Interior edge the user dragged.
            layout.push(to_layout(edge, cur));
        } else if out.iter().any(|a| {
            matches!(a, EdgeAdjustment::OuterGap { edge: gap_edge, .. } if opposite(*gap_edge) == edge)
        }) {
            // Interior edge opposite a dragged gap edge: hold it in place.
            layout.push(to_layout(edge, base));
        }
    }
    out.extend(layout);
    out
}

fn opposite(edge: Edge) -> Edge {
    match edge {
        Edge::Left => Edge::Right,
        Edge::Right => Edge::Left,
        Edge::Top => Edge::Bottom,
        Edge::Bottom => Edge::Top,
    }
}

/// Apply the outer-gap adjustments in `adjustments` on top of `base`.
pub fn apply_gap_adjustments(base: OuterGap, adjustments: &[EdgeAdjustment]) -> OuterGap {
    let mut gap = base;
    for adj in adjustments {
        if let EdgeAdjustment::OuterGap { edge, value } = *adj {
            match edge {
                Edge::Left => gap.left = value,
                Edge::Right => gap.right = value,
                Edge::Top => gap.top = value,
                Edge::Bottom => gap.bottom = value,
            }
        }
    }
    gap
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32, y: i32, width: u32, height: u32) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    // 1000x800 display at the origin with a 10pt outer gap on every side.
    // Layout area: x 10..990, y 10..790.
    const DISPLAY: Rect = Rect {
        x: 0,
        y: 0,
        width: 1000,
        height: 800,
    };

    fn gap() -> OuterGap {
        OuterGap::all(10)
    }

    // Main window on the left half, touching left/top/bottom boundaries.
    fn main_window() -> Rect {
        rect(10, 10, 485, 780)
    }

    #[test]
    fn move_is_not_resize() {
        let b = main_window();
        let moved = rect(b.x + 50, b.y + 20, b.width, b.height);
        assert!(!is_resize(&b, &moved, true));
        assert!(!is_resize(&b, &moved, false));
        let resized = rect(b.x, b.y, b.width + 40, b.height);
        assert!(is_resize(&b, &resized, true));
        assert!(is_resize(&b, &resized, false));
    }

    #[test]
    fn interior_right_edge_goes_to_layout() {
        let b = main_window();
        let c = rect(b.x, b.y, b.width + 100, b.height);
        assert_eq!(
            compute_adjustments(&b, &b, &c, &GapFrame::flat(DISPLAY), &gap()),
            vec![EdgeAdjustment::Layout {
                edge: Edge::Right,
                // right edge 595 in screen coords, area starts at x=10
                position: 585,
            }]
        );
    }

    #[test]
    fn boundary_left_edge_sets_outer_gap() {
        let b = main_window();
        // Drag left edge 30pt inward.
        let c = rect(b.x + 30, b.y, b.width - 30, b.height);
        assert_eq!(
            compute_adjustments(&b, &b, &c, &GapFrame::flat(DISPLAY), &gap()),
            vec![
                EdgeAdjustment::OuterGap {
                    edge: Edge::Left,
                    value: 40,
                },
                // The divider (right edge, x=495) stays put; the area now starts at x=40.
                EdgeAdjustment::Layout {
                    edge: Edge::Right,
                    position: 455,
                },
            ]
        );
    }

    #[test]
    fn boundary_edges_on_right_and_bottom() {
        // Single window filling the area.
        let b = rect(10, 10, 980, 780);
        // Pull right edge in by 20 and bottom edge in by 15.
        let c = rect(10, 10, 960, 765);
        assert_eq!(
            compute_adjustments(&b, &b, &c, &GapFrame::flat(DISPLAY), &gap()),
            vec![
                EdgeAdjustment::OuterGap {
                    edge: Edge::Right,
                    value: 30,
                },
                EdgeAdjustment::OuterGap {
                    edge: Edge::Bottom,
                    value: 25,
                },
            ]
        );
    }

    #[test]
    fn gap_cannot_go_negative() {
        let b = main_window();
        // Drag the left edge past the display edge.
        let c = rect(-20, b.y, b.width + 30, b.height);
        assert_eq!(
            compute_adjustments(&b, &b, &c, &GapFrame::flat(DISPLAY), &gap()),
            vec![
                EdgeAdjustment::OuterGap {
                    edge: Edge::Left,
                    value: 0,
                },
                EdgeAdjustment::Layout {
                    edge: Edge::Right,
                    position: 495,
                },
            ]
        );
    }

    #[test]
    fn interior_stack_edges_go_to_layout() {
        // Stack window in the upper right, its bottom edge is interior.
        let b = rect(505, 10, 485, 385);
        let c = rect(505, 10, 485, 420);
        assert_eq!(
            compute_adjustments(&b, &b, &c, &GapFrame::flat(DISPLAY), &gap()),
            vec![EdgeAdjustment::Layout {
                edge: Edge::Bottom,
                position: 420,
            }]
        );
    }

    #[test]
    fn corner_drag_produces_both_edges() {
        let b = main_window();
        // Bottom-right corner: right is interior, bottom is boundary.
        let c = rect(b.x, b.y, b.width + 50, b.height - 40);
        assert_eq!(
            compute_adjustments(&b, &b, &c, &GapFrame::flat(DISPLAY), &gap()),
            vec![
                EdgeAdjustment::OuterGap {
                    edge: Edge::Bottom,
                    value: 50,
                },
                EdgeAdjustment::Layout {
                    edge: Edge::Right,
                    position: 535,
                },
            ]
        );
    }

    #[test]
    fn stack_outer_edge_pins_divider() {
        // Stack window on the right; drag its right edge 20pt inward.
        let b = rect(505, 10, 485, 780);
        let c = rect(505, 10, 465, 780);
        assert_eq!(
            compute_adjustments(&b, &b, &c, &GapFrame::flat(DISPLAY), &gap()),
            vec![
                EdgeAdjustment::OuterGap {
                    edge: Edge::Right,
                    value: 30,
                },
                // Left edge stays at x=505; left gap unchanged so the area starts at x=10.
                EdgeAdjustment::Layout {
                    edge: Edge::Left,
                    position: 495,
                },
            ]
        );
    }

    #[test]
    fn stale_tile_still_detects_outer_edge() {
        // The recorded tile is from an older, smaller left gap; the window really
        // sits at the current gap (x=10) when the user grabs its left edge.
        let stale = rect(-50, 10, 1040, 780);
        let s = rect(10, 10, 980, 780);
        let c = rect(40, 10, 950, 780);
        assert_eq!(
            compute_adjustments(&stale, &s, &c, &GapFrame::flat(DISPLAY), &gap()),
            vec![EdgeAdjustment::OuterGap {
                edge: Edge::Left,
                value: 40,
            }]
        );
    }

    #[test]
    fn single_window_gap_drag_pins_nothing() {
        let b = rect(10, 10, 980, 780);
        let c = rect(40, 10, 950, 780);
        assert_eq!(
            compute_adjustments(&b, &b, &c, &GapFrame::flat(DISPLAY), &gap()),
            vec![EdgeAdjustment::OuterGap {
                edge: Edge::Left,
                value: 40,
            }]
        );
    }

    #[test]
    fn cursor_on_dragged_edge_counts() {
        let b = main_window();
        let c = rect(b.x, b.y, b.width + 100, b.height);
        // Right edge is now at x=595; cursor a few points past it, mid-height.
        assert!(cursor_grabs_moved_edge(&b, &c, (600.0, 400.0)));
        // Terminal-style lag: cursor ahead of the edge by a character cell or two.
        assert!(cursor_grabs_moved_edge(&b, &c, (630.0, 400.0)));
    }

    #[test]
    fn cursor_elsewhere_rejects_self_resize() {
        let b = main_window();
        // App grows its own height while the user clicks in the middle of it.
        let c = rect(b.x, b.y, b.width, b.height + 70);
        assert!(!cursor_grabs_moved_edge(&b, &c, (250.0, 300.0)));
        // Cursor on an edge that did not move (the right edge) doesn't count either.
        assert!(!cursor_grabs_moved_edge(&b, &c, (495.0, 300.0)));
        // But on the bottom edge it does.
        assert!(cursor_grabs_moved_edge(&b, &c, (250.0, 862.0)));
    }

    #[test]
    fn cursor_beyond_edge_span_rejected() {
        let b = main_window();
        let c = rect(b.x, b.y, b.width + 100, b.height);
        // Right on the edge's x but far below the window.
        assert!(!cursor_grabs_moved_edge(&b, &c, (595.0, 1500.0)));
    }

    #[test]
    fn press_on_pre_drag_edge_counts_even_if_far_from_new_edge() {
        let b = main_window();
        // A fast drag processed late: the edge is now 400pt away from the press.
        let c = rect(b.x, b.y, b.width + 400, b.height);
        // Pressed just inside the original right edge (x=495).
        assert!(press_on_moved_edge(&b, &c, (492.0, 300.0)));
        // The live-cursor check would reject the same point.
        assert!(!cursor_grabs_moved_edge(&b, &c, (492.0, 300.0)));
    }

    #[test]
    fn press_elsewhere_rejected() {
        let b = main_window();
        let c = rect(b.x, b.y, b.width, b.height + 70);
        // Clicked in the middle of the window while it grew by itself.
        assert!(!press_on_moved_edge(&b, &c, (250.0, 300.0)));
        // Clicked on an edge that didn't move.
        assert!(!press_on_moved_edge(&b, &c, (495.0, 300.0)));
        // Clicked on the bottom edge that did move.
        assert!(press_on_moved_edge(&b, &c, (250.0, 788.0)));
    }

    #[test]
    fn screen_origin_top_gap_measured_from_physical_top() {
        // Notched display: physical 0..800, 38pt reserved, gaps from the screen edge.
        let frame = GapFrame {
            origin: DISPLAY,
            usable: rect(0, 38, 1000, 762),
        };
        let gap = OuterGap {
            top: 50,
            right: 10,
            bottom: 10,
            left: 10,
        };
        // Single window tiled at y=50 (max(0+50, 38)); drag its top edge down 20pt.
        let b = rect(10, 50, 980, 740);
        let c = rect(10, 70, 980, 720);
        assert_eq!(
            compute_adjustments(&b, &b, &c, &frame, &gap),
            vec![EdgeAdjustment::OuterGap {
                edge: Edge::Top,
                value: 70,
            }]
        );
    }

    #[test]
    fn moving_fixed_size_window_is_not_resize() {
        // Tile is 485x780 but the app refused it and stayed 400x600 (System Settings).
        let tile = main_window();
        let actual = rect(10, 10, 400, 600);
        // Title-bar drag: same size, new position.
        let moved = rect(70, 40, 400, 600);
        assert!(!is_resize(&actual, &moved, true));
        // Even comparing against the tile (no press snapshot), a move shifts both
        // edges of an axis, so it is still not a resize.
        assert!(!is_resize(&tile, &moved, false));
        // Purely vertical move: left edge stays, but both vertical edges move.
        assert!(!is_resize(&tile, &rect(10, 40, 400, 600), false));
        // Purely horizontal move.
        assert!(!is_resize(&tile, &rect(70, 10, 400, 600), false));
    }

    #[test]
    fn edge_and_corner_drags_are_resizes() {
        let start = main_window();
        for measured in [true, false] {
            // Right edge.
            assert!(is_resize(&start, &rect(10, 10, 520, 780), measured));
            // Left edge.
            assert!(is_resize(&start, &rect(40, 10, 455, 780), measured));
            // Bottom-right corner.
            assert!(is_resize(&start, &rect(10, 10, 520, 700), measured));
            // Top-left corner.
            assert!(is_resize(&start, &rect(40, 60, 455, 730), measured));
        }
    }

    #[test]
    fn option_drags_are_resizes_when_start_was_measured() {
        let start = main_window();
        // Option-drag: both horizontal edges move inward.
        let symmetric = rect(40, 10, 425, 780);
        assert!(is_resize(&start, &symmetric, true));
        // Option toggled mid-drag: both edges shifted right, but the size changed.
        let shifted = rect(40, 10, 475, 780);
        assert!(is_resize(&start, &shifted, true));
        // Option on a corner: all four edges move.
        assert!(is_resize(&start, &rect(40, 40, 425, 720), true));
        // Without a measured start these can't be told apart from a move.
        assert!(!is_resize(&start, &symmetric, false));
        assert!(!is_resize(&start, &shifted, false));
    }

    #[test]
    fn option_drag_moves_gap_and_divider_together() {
        // Main window (x 10..495); Option-drag its right edge in by 30, so the left
        // edge comes in 30 too: the left outer gap grows and the divider moves left.
        let b = main_window();
        let c = rect(40, 10, 425, 780);
        assert_eq!(
            compute_adjustments(&b, &b, &c, &GapFrame::flat(DISPLAY), &gap()),
            vec![
                EdgeAdjustment::OuterGap {
                    edge: Edge::Left,
                    value: 40,
                },
                // Divider at screen x=465; the area now starts at x=40.
                EdgeAdjustment::Layout {
                    edge: Edge::Right,
                    position: 425,
                },
            ]
        );
    }

    #[test]
    fn snapped_window_only_counts_edges_that_really_moved() {
        // Tile right edge is at 495, but the app snapped 5pt short (actual 490).
        let tile = main_window();
        let actual = rect(10, 10, 480, 780);
        // Drag the left (outer) edge in by 30.
        let c = rect(40, 10, 450, 780);
        let expected = vec![
            EdgeAdjustment::OuterGap {
                edge: Edge::Left,
                value: 40,
            },
            // Divider pinned at the tile's right edge (495), not moved to 490.
            EdgeAdjustment::Layout {
                edge: Edge::Right,
                position: 455,
            },
        ];
        assert_eq!(
            compute_adjustments(&tile, &actual, &c, &GapFrame::flat(DISPLAY), &gap()),
            expected
        );
        // Measured from the tile instead, the 5pt snap looks like a divider drag.
        assert_ne!(
            compute_adjustments(&tile, &tile, &c, &GapFrame::flat(DISPLAY), &gap()),
            expected
        );
    }

    fn gaps(adjustments: &[EdgeAdjustment]) -> OuterGap {
        apply_gap_adjustments(OuterGap::default(), adjustments)
    }

    #[test]
    fn move_detection() {
        let start = main_window();
        assert!(is_move(&start, &rect(60, 40, 485, 780)));
        assert!(!is_move(&start, &start));
        // Resizes are not moves.
        assert!(!is_move(&start, &rect(10, 10, 520, 780)));
        assert!(!is_move(&start, &rect(40, 10, 455, 780)));
    }

    #[test]
    fn move_shifts_all_gaps() {
        // 40pt gaps all round (room to move); drag right 30 and down 20.
        let start = rect(40, 40, 400, 700);
        let moved = rect(70, 60, 400, 700);
        assert_eq!(
            gaps(&compute_move(
                &start,
                &moved,
                &GapFrame::flat(DISPLAY),
                &OuterGap::all(40)
            )),
            OuterGap {
                top: 60,
                right: 10,
                bottom: 20,
                left: 70,
            }
        );
    }

    #[test]
    fn move_stops_at_screen_edge() {
        // Gaps 10; dragging 100 left can only shift the area by 10.
        let start = main_window();
        let moved = rect(start.x - 100, start.y, start.width, start.height);
        assert_eq!(
            gaps(&compute_move(
                &start,
                &moved,
                &GapFrame::flat(DISPLAY),
                &gap()
            )),
            OuterGap {
                top: 10,
                right: 20,
                bottom: 10,
                left: 0,
            }
        );
    }

    #[test]
    fn move_respects_reserved_top_with_screen_origin() {
        // Physical 0..800, 38pt reserved; gaps measured from the screen edge.
        let frame = GapFrame {
            origin: DISPLAY,
            usable: rect(0, 38, 1000, 762),
        };
        let gap = OuterGap {
            top: 50,
            right: 10,
            bottom: 10,
            left: 10,
        };
        // Area is y 50..790. Dragging up 100 stops at the reserved band (y=38).
        let start = rect(10, 50, 980, 740);
        let moved = rect(10, -50, 980, 740);
        assert_eq!(
            gaps(&compute_move(&start, &moved, &frame, &gap)),
            OuterGap {
                top: 38,
                right: 10,
                bottom: 22,
                left: 10,
            }
        );
    }

    #[test]
    fn move_session_adjustments_use_move_math() {
        let b = main_window();
        let s = ResizeSession {
            kind: DragKind::Move,
            window_id: 1,
            display_id: 1,
            baseline: b,
            start: b,
            gap_frame: GapFrame::flat(DISPLAY),
            baseline_gap: gap(),
            layout_name: "tatami".into(),
            latest: rect(b.x + 5, b.y, b.width, b.height),
            dirty: true,
            started_at: Instant::now(),
            last_change: Instant::now(),
        };
        assert_eq!(
            gaps(&s.adjustments()),
            OuterGap {
                top: 10,
                right: 5,
                bottom: 10,
                left: 15,
            }
        );
    }

    #[test]
    fn small_jitter_ignored() {
        let b = main_window();
        let c = rect(b.x, b.y, b.width + 1, b.height);
        assert!(compute_adjustments(&b, &b, &c, &GapFrame::flat(DISPLAY), &gap()).is_empty());
    }

    #[test]
    fn display_offset_respected() {
        // Secondary display to the right of the primary.
        let display = rect(1000, 0, 1000, 800);
        let b = rect(1010, 10, 485, 780);
        let c = rect(1010, 10, 585, 780);
        assert_eq!(
            compute_adjustments(&b, &b, &c, &GapFrame::flat(display), &gap()),
            vec![EdgeAdjustment::Layout {
                edge: Edge::Right,
                position: 585,
            }]
        );
    }

    #[test]
    fn apply_gap_only_touches_adjusted_sides() {
        let base = OuterGap {
            top: 1,
            right: 2,
            bottom: 3,
            left: 4,
        };
        let adjusted = apply_gap_adjustments(
            base,
            &[
                EdgeAdjustment::OuterGap {
                    edge: Edge::Left,
                    value: 40,
                },
                EdgeAdjustment::Layout {
                    edge: Edge::Right,
                    position: 100,
                },
            ],
        );
        assert_eq!(
            adjusted,
            OuterGap {
                top: 1,
                right: 2,
                bottom: 3,
                left: 40,
            }
        );
    }

    #[test]
    fn session_update_tracks_dirty() {
        let b = main_window();
        let mut s = ResizeSession {
            kind: DragKind::Resize,
            window_id: 1,
            display_id: 1,
            baseline: b,
            start: b,
            gap_frame: GapFrame::flat(DISPLAY),
            baseline_gap: gap(),
            layout_name: "tatami".into(),
            latest: b,
            dirty: false,
            started_at: Instant::now(),
            last_change: Instant::now(),
        };
        assert!(!s.update(b));
        assert!(!s.dirty);
        assert!(s.update(rect(b.x, b.y, b.width + 10, b.height)));
        assert!(s.dirty);
    }
}
