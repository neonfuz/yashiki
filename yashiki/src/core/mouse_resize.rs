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

/// An in-progress drag of one tiled window.
#[derive(Debug, Clone)]
pub struct ResizeSession {
    pub window_id: WindowId,
    pub display_id: DisplayId,
    /// The window's frame (as laid out) when the drag started.
    pub baseline: Rect,
    /// The display frame when the drag started.
    pub display_frame: Rect,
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
        true
    }

    pub fn adjustments(&self) -> Vec<EdgeAdjustment> {
        compute_adjustments(
            &self.baseline,
            &self.latest,
            &self.display_frame,
            &self.baseline_gap,
        )
    }
}

/// True if `current` is a resize of `baseline` rather than a plain move
/// (moving a window by its title bar keeps the size).
pub fn is_resize(baseline: &Rect, current: &Rect) -> bool {
    (current.width as i32 - baseline.width as i32).abs() >= MOVE_THRESHOLD
        || (current.height as i32 - baseline.height as i32).abs() >= MOVE_THRESHOLD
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

/// Work out which edges moved between `baseline` and `current` and what each
/// should change. `display_frame` and `gap` describe the layout area at the
/// start of the drag.
pub fn compute_adjustments(
    baseline: &Rect,
    current: &Rect,
    display_frame: &Rect,
    gap: &OuterGap,
) -> Vec<EdgeAdjustment> {
    let b = edges(baseline);
    let c = edges(current);
    let d = edges(display_frame);

    // Boundary of the area the layout engine tiles into.
    let area = Edges {
        left: d.left + gap.left as i32,
        right: d.right - gap.right as i32,
        top: d.top + gap.top as i32,
        bottom: d.bottom - gap.bottom as i32,
    };

    let near = |a: i32, b: i32| (a - b).abs() <= BOUNDARY_TOLERANCE;
    let moved = |a: i32, b: i32| (a - b).abs() >= MOVE_THRESHOLD;
    // Gap size measured from the display edge, never negative.
    let gap_value = |v: i32| v.max(0) as u32;

    let mut out = Vec::new();

    // Horizontal edges first, then vertical, so a corner drag produces a stable order.
    if moved(c.left, b.left) {
        out.push(if near(b.left, area.left) {
            EdgeAdjustment::OuterGap {
                edge: Edge::Left,
                value: gap_value(c.left - d.left),
            }
        } else {
            EdgeAdjustment::Layout {
                edge: Edge::Left,
                position: c.left - area.left,
            }
        });
    }
    if moved(c.right, b.right) {
        out.push(if near(b.right, area.right) {
            EdgeAdjustment::OuterGap {
                edge: Edge::Right,
                value: gap_value(d.right - c.right),
            }
        } else {
            EdgeAdjustment::Layout {
                edge: Edge::Right,
                position: c.right - area.left,
            }
        });
    }
    if moved(c.top, b.top) {
        out.push(if near(b.top, area.top) {
            EdgeAdjustment::OuterGap {
                edge: Edge::Top,
                value: gap_value(c.top - d.top),
            }
        } else {
            EdgeAdjustment::Layout {
                edge: Edge::Top,
                position: c.top - area.top,
            }
        });
    }
    if moved(c.bottom, b.bottom) {
        out.push(if near(b.bottom, area.bottom) {
            EdgeAdjustment::OuterGap {
                edge: Edge::Bottom,
                value: gap_value(d.bottom - c.bottom),
            }
        } else {
            EdgeAdjustment::Layout {
                edge: Edge::Bottom,
                position: c.bottom - area.top,
            }
        });
    }

    out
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
        assert!(!is_resize(&b, &moved));
        let resized = rect(b.x, b.y, b.width + 40, b.height);
        assert!(is_resize(&b, &resized));
    }

    #[test]
    fn interior_right_edge_goes_to_layout() {
        let b = main_window();
        let c = rect(b.x, b.y, b.width + 100, b.height);
        assert_eq!(
            compute_adjustments(&b, &c, &DISPLAY, &gap()),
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
            compute_adjustments(&b, &c, &DISPLAY, &gap()),
            vec![EdgeAdjustment::OuterGap {
                edge: Edge::Left,
                value: 40,
            }]
        );
    }

    #[test]
    fn boundary_edges_on_right_and_bottom() {
        // Single window filling the area.
        let b = rect(10, 10, 980, 780);
        // Pull right edge in by 20 and bottom edge in by 15.
        let c = rect(10, 10, 960, 765);
        assert_eq!(
            compute_adjustments(&b, &c, &DISPLAY, &gap()),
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
            compute_adjustments(&b, &c, &DISPLAY, &gap()),
            vec![EdgeAdjustment::OuterGap {
                edge: Edge::Left,
                value: 0,
            }]
        );
    }

    #[test]
    fn interior_stack_edges_go_to_layout() {
        // Stack window in the upper right, its bottom edge is interior.
        let b = rect(505, 10, 485, 385);
        let c = rect(505, 10, 485, 420);
        assert_eq!(
            compute_adjustments(&b, &c, &DISPLAY, &gap()),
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
            compute_adjustments(&b, &c, &DISPLAY, &gap()),
            vec![
                EdgeAdjustment::Layout {
                    edge: Edge::Right,
                    position: 535,
                },
                EdgeAdjustment::OuterGap {
                    edge: Edge::Bottom,
                    value: 50,
                },
            ]
        );
    }

    #[test]
    fn small_jitter_ignored() {
        let b = main_window();
        let c = rect(b.x, b.y, b.width + 1, b.height);
        assert!(compute_adjustments(&b, &c, &DISPLAY, &gap()).is_empty());
    }

    #[test]
    fn display_offset_respected() {
        // Secondary display to the right of the primary.
        let display = rect(1000, 0, 1000, 800);
        let b = rect(1010, 10, 485, 780);
        let c = rect(1010, 10, 585, 780);
        assert_eq!(
            compute_adjustments(&b, &c, &display, &gap()),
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
            window_id: 1,
            display_id: 1,
            baseline: b,
            display_frame: DISPLAY,
            baseline_gap: gap(),
            layout_name: "tatami".into(),
            latest: b,
            dirty: false,
            started_at: Instant::now(),
        };
        assert!(!s.update(b));
        assert!(!s.dirty);
        assert!(s.update(rect(b.x, b.y, b.width + 10, b.height)));
        assert!(s.dirty);
    }
}
