use std::cell::RefCell;
use std::collections::HashMap;

use crate::core::{Rect, State, WindowId};
use crate::layout::LayoutEngineManager;
use crate::macos::DisplayId;
use crate::platform::WindowManipulator;

pub fn do_retile<M: WindowManipulator>(
    state: &RefCell<State>,
    layout_engine_manager: &RefCell<LayoutEngineManager>,
    manipulator: &M,
) {
    // Collect display IDs first to avoid borrow issues
    let display_ids: Vec<_> = state.borrow().displays.keys().copied().collect();

    for display_id in display_ids {
        retile_single_display(
            state,
            layout_engine_manager,
            manipulator,
            display_id,
            RetileOptions::FULL,
        );
    }
}

/// Which windows a retile touches.
#[derive(Clone, Copy)]
struct RetileOptions {
    /// Leave this window where it is.
    skip: Option<WindowId>,
    /// Only move windows whose target frame differs from the last one applied.
    only_changed: bool,
}

impl RetileOptions {
    const FULL: Self = Self {
        skip: None,
        only_changed: false,
    };
}

/// Live retile of one display during a mouse drag: skips the dragged window (moving
/// it would fight the app's own resize/move loop) and only moves windows whose
/// target frame changed, to keep each frame of the drag cheap. The full retile when
/// the drag ends re-applies everything.
pub fn do_live_drag_retile<M: WindowManipulator>(
    state: &RefCell<State>,
    layout_engine_manager: &RefCell<LayoutEngineManager>,
    manipulator: &M,
    display_id: DisplayId,
    dragged: WindowId,
) {
    if !state.borrow().displays.contains_key(&display_id) {
        return;
    }
    retile_single_display(
        state,
        layout_engine_manager,
        manipulator,
        display_id,
        RetileOptions {
            skip: Some(dragged),
            only_changed: true,
        },
    );
}

/// Retile every display but leave `skip` where it is. Used for live retiles during
/// a mouse resize: setting the frame of the window the user is dragging would fight
/// the app's own resize loop.
pub fn do_retile_except<M: WindowManipulator>(
    state: &RefCell<State>,
    layout_engine_manager: &RefCell<LayoutEngineManager>,
    manipulator: &M,
    skip: WindowId,
) {
    let display_ids: Vec<_> = state.borrow().displays.keys().copied().collect();
    for display_id in display_ids {
        retile_single_display(
            state,
            layout_engine_manager,
            manipulator,
            display_id,
            RetileOptions {
                skip: Some(skip),
                only_changed: false,
            },
        );
    }
}

pub fn do_retile_display<M: WindowManipulator>(
    state: &RefCell<State>,
    layout_engine_manager: &RefCell<LayoutEngineManager>,
    manipulator: &M,
    display_id: DisplayId,
) {
    if !state.borrow().displays.contains_key(&display_id) {
        return;
    }
    retile_single_display(
        state,
        layout_engine_manager,
        manipulator,
        display_id,
        RetileOptions::FULL,
    );
}

fn retile_single_display<M: WindowManipulator>(
    state: &RefCell<State>,
    layout_engine_manager: &RefCell<LayoutEngineManager>,
    manipulator: &M,
    display_id: DisplayId,
    options: RetileOptions,
) {
    if state.borrow().is_on_fullscreen_space(display_id) {
        tracing::debug!(
            "Skipping retile of display {}: showing a fullscreen Space",
            display_id
        );
        return;
    }

    // First, handle any fullscreen windows on this display
    let fullscreen_data = {
        let state = state.borrow();
        let Some(display) = state.displays.get(&display_id) else {
            return;
        };
        let Some(area) = state.tiling_area(display_id) else {
            return;
        };
        let fullscreen_windows: Vec<_> = state
            .windows
            .values()
            .filter(|w| {
                w.display_id == display_id
                    && w.is_fullscreen
                    && w.tags.intersects(display.visible_tags)
                    && !w.is_hidden()
            })
            .map(|w| (w.id, w.pid))
            .collect();

        if fullscreen_windows.is_empty() {
            None
        } else {
            let (frame_x, frame_y, frame_width, frame_height) =
                (area.x, area.y, area.width, area.height);
            Some((
                fullscreen_windows,
                frame_x,
                frame_y,
                frame_width,
                frame_height,
            ))
        }
    };

    if let Some((fullscreen_windows, frame_x, frame_y, frame_width, frame_height)) = fullscreen_data
    {
        // Apply fullscreen with outer gap
        for (window_id, pid) in &fullscreen_windows {
            manipulator.set_window_frame(
                *window_id,
                *pid,
                frame_x,
                frame_y,
                frame_width,
                frame_height,
            );
        }

        // Update State window frames for fullscreen windows
        let mut state_mut = state.borrow_mut();
        for (window_id, _) in fullscreen_windows {
            if let Some(window) = state_mut.windows.get_mut(&window_id) {
                let frame = crate::core::Rect {
                    x: frame_x,
                    y: frame_y,
                    width: frame_width,
                    height: frame_height,
                };
                window.update_frame_if_visible(frame);
            }
            state_mut.record_frame_write(window_id);
        }
    }

    // Get layout parameters with immutable borrow
    let (window_ids, usable_width, usable_height, display_frame, layout_name, offset) = {
        let state = state.borrow();
        let Some(display) = state.displays.get(&display_id) else {
            return;
        };
        let visible_windows = state.visible_windows_on_display(display_id);
        if visible_windows.is_empty() {
            return;
        }
        let window_ids: Vec<u32> = visible_windows.iter().map(|w| w.id).collect();
        let layout_name = state.current_layout_for_display(display_id).to_string();
        // The layout engine tiles the area left after outer gaps, from (0, 0).
        let Some(area) = state.tiling_area(display_id) else {
            return;
        };
        (
            window_ids,
            area.width,
            area.height,
            display.frame,
            layout_name,
            (area.x - display.frame.x, area.y - display.frame.y),
        )
    };

    let mut manager = layout_engine_manager.borrow_mut();
    match manager.request_layout(&layout_name, usable_width, usable_height, &window_ids) {
        Ok(geometries) => {
            let absolute = |g: &yashiki_ipc::WindowGeometry| Rect {
                x: display_frame.x + g.x,
                y: display_frame.y + g.y,
                width: g.width,
                height: g.height,
            };
            // Offset geometries from the tiling area to the display frame
            let (adjusted_geometries, pids) = {
                let state = state.borrow();
                let adjusted: Vec<_> = geometries
                    .into_iter()
                    .filter(|g| Some(g.id) != options.skip)
                    .map(|mut g| {
                        g.x += offset.0;
                        g.y += offset.1;
                        g
                    })
                    .filter(|g| {
                        !options.only_changed
                            || state.windows.get(&g.id).map(|w| w.frame) != Some(absolute(g))
                    })
                    .collect();
                let pids: HashMap<u32, i32> = adjusted
                    .iter()
                    .filter_map(|g| state.windows.get(&g.id).map(|w| (g.id, w.pid)))
                    .collect();
                (adjusted, pids)
            };
            if adjusted_geometries.is_empty() {
                return;
            }
            // Apply layout using manipulator
            manipulator.apply_layout(display_id, &display_frame, &adjusted_geometries, &pids);

            // Update State window frames to match applied layout
            {
                let mut state = state.borrow_mut();
                for geom in &adjusted_geometries {
                    if let Some(window) = state.windows.get_mut(&geom.id) {
                        window.update_frame_if_visible(absolute(geom));
                    }
                    state.record_frame_write(geom.id);
                }
            }
        }
        Err(e) => {
            tracing::error!("Layout request failed for display {}: {}", display_id, e);
        }
    }
}
