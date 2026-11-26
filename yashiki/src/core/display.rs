use std::collections::{BTreeMap, HashMap};
use std::time::Instant;

use crate::macos::DisplayId;

use yashiki_ipc::{OuterGap, OuterGapOrigin};

use super::{Rect, Tag, WindowId};

#[derive(Debug, Clone)]
pub struct Display {
    pub id: DisplayId,
    pub name: String,
    /// Usable area (physical bounds minus `top_inset`).
    pub frame: Rect,
    /// Points the OS reserves at the top of the screen (menu bar / notch safe area).
    pub top_inset: u32,
    pub is_main: bool,
    pub visible_tags: Tag,
    pub previous_visible_tags: Tag,
    pub tag_orders: BTreeMap<u8, Vec<WindowId>>,
    /// Per-tag last-focused window with timestamp. Used to restore focus to the
    /// most recently-used window on a tag when switching back. For multi-bit
    /// visible_tags, the entry with the latest timestamp wins.
    pub last_focused_per_tag: HashMap<u8, (WindowId, Instant)>,
    pub current_layout: Option<String>,
    pub previous_layout: Option<String>,
}

impl Display {
    pub fn new(id: DisplayId, name: String, frame: Rect, is_main: bool) -> Self {
        Self {
            id,
            name,
            frame,
            top_inset: 0,
            is_main,
            visible_tags: Tag::new(1),
            previous_visible_tags: Tag::new(1),
            tag_orders: BTreeMap::new(),
            last_focused_per_tag: HashMap::new(),
            current_layout: None,
            previous_layout: None,
        }
    }
}

impl Display {
    /// Full physical bounds, including the reserved top inset.
    pub fn physical_frame(&self) -> Rect {
        Rect {
            x: self.frame.x,
            y: self.frame.y - self.top_inset as i32,
            width: self.frame.width,
            height: self.frame.height + self.top_inset,
        }
    }

    /// The frame outer gaps are measured from under `origin`.
    pub fn gap_origin(&self, origin: OuterGapOrigin) -> Rect {
        match origin {
            OuterGapOrigin::Usable => self.frame,
            OuterGapOrigin::Screen => self.physical_frame(),
        }
    }

    /// Area windows are tiled into on this display.
    pub fn tiling_area(&self, origin: OuterGapOrigin, gap: &OuterGap) -> Rect {
        tiling_area(&self.frame, &self.gap_origin(origin), gap)
    }
}

/// Area left for tiling: `gap_origin` inset by `gap`, but never outside `usable`.
///
/// With `gap_origin == usable` this is simply the usable area minus the gap. With
/// `gap_origin` being the physical screen, a gap smaller than what the OS reserves
/// (menu bar / notch) still keeps windows out of the reserved band, while a larger
/// one is measured from the real screen edge, so the same gap looks the same on a
/// notched and a non-notched display.
pub fn tiling_area(usable: &Rect, gap_origin: &Rect, gap: &OuterGap) -> Rect {
    let left = (gap_origin.x + gap.left as i32).max(usable.x);
    let top = (gap_origin.y + gap.top as i32).max(usable.y);
    let right = (gap_origin.x + gap_origin.width as i32 - gap.right as i32)
        .min(usable.x + usable.width as i32);
    let bottom = (gap_origin.y + gap_origin.height as i32 - gap.bottom as i32)
        .min(usable.y + usable.height as i32);
    Rect {
        x: left,
        y: top,
        width: (right - left).max(0) as u32,
        height: (bottom - top).max(0) as u32,
    }
}

#[cfg(test)]
mod tiling_area_tests {
    use super::*;

    fn notched() -> Display {
        // 1512x982 physical, 38pt reserved at the top.
        let mut d = Display::new(
            1,
            "Built-in".into(),
            Rect {
                x: 0,
                y: 38,
                width: 1512,
                height: 944,
            },
            true,
        );
        d.top_inset = 38;
        d
    }

    fn gap(top: u32, side: u32) -> OuterGap {
        OuterGap {
            top,
            right: side,
            bottom: side,
            left: side,
        }
    }

    #[test]
    fn usable_origin_adds_gap_below_inset() {
        let area = notched().tiling_area(OuterGapOrigin::Usable, &gap(50, 10));
        assert_eq!(
            area,
            Rect {
                x: 10,
                y: 88,
                width: 1492,
                height: 884
            }
        );
    }

    #[test]
    fn screen_origin_measures_from_physical_top() {
        let area = notched().tiling_area(OuterGapOrigin::Screen, &gap(50, 10));
        assert_eq!(
            area,
            Rect {
                x: 10,
                y: 50,
                width: 1492,
                height: 922
            }
        );
    }

    #[test]
    fn screen_origin_never_enters_reserved_band() {
        let area = notched().tiling_area(OuterGapOrigin::Screen, &gap(10, 10));
        assert_eq!(area.y, 38);
        assert_eq!(area.y + area.height as i32, 982 - 10);
    }

    #[test]
    fn no_inset_means_origins_agree() {
        let mut d = notched();
        d.frame = d.physical_frame();
        d.top_inset = 0;
        assert_eq!(
            d.tiling_area(OuterGapOrigin::Usable, &gap(50, 10)),
            d.tiling_area(OuterGapOrigin::Screen, &gap(50, 10))
        );
    }

    #[test]
    fn oversized_gap_collapses_to_zero() {
        let area = notched().tiling_area(OuterGapOrigin::Usable, &gap(2000, 10));
        assert_eq!(area.height, 0);
    }
}
