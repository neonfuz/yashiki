//! Mouse resize controller: drives a drag of a tiled window edge.
//!
//! Lifecycle:
//! 1. The AX observer reports a move/resize of a window while the left mouse button
//!    is held ([`on_drag_frame`]). If the window is tiled and its size changed from
//!    its laid-out frame, a [`ResizeSession`] starts along with a repeating timer.
//! 2. Further frames update the session. Every `mouse_resize_interval_ms` the timer
//!    applies the pending adjustments (outer gap / layout `drag-edge`) and retiles
//!    every window except the one being dragged, so the native resize isn't fought.
//! 3. When the button is released (polled on each tick, so a lost mouse-up can't
//!    leave a drag stuck), the final frame is applied and everything is retiled.

use std::cell::RefCell;
use std::ffi::c_void;
use std::time::{Duration, Instant};

use core_foundation::base::TCFType;
use core_foundation::date::CFAbsoluteTimeGetCurrent;
use core_foundation::runloop::{
    kCFRunLoopCommonModes, CFRunLoop, CFRunLoopTimer, CFRunLoopTimerContext, CFRunLoopTimerRef,
};
use core_foundation_sys::runloop::CFRunLoopTimerInvalidate;
use yashiki_ipc::{MouseModifier, MouseMoveMode, MouseResizeMode};

use super::retile::{do_live_drag_retile, do_retile};
use super::RunLoopContext;
use crate::core::mouse_resize::{
    apply_gap_adjustments, cursor_grabs_moved_edge, is_move, is_resize, point_in_rect,
    press_on_moved_edge, DragKind, EdgeAdjustment, GapFrame, ResizeSession,
};
use crate::core::{Rect, State, WindowId};
use crate::event::DraggedFrame;
use crate::layout::LayoutEngineManager;
use crate::macos::{
    current_cursor_position, get_on_screen_windows, is_left_mouse_button_down, is_modifier_down,
    last_mouse_gesture, mouse_button_watcher_running, DisplayId, DRAG_GESTURE_GRACE,
};

/// Minimum time the dragged window must stop changing (with the button up)
/// before a drag ends.
const MIN_SETTLE_MS: u64 = 150;

#[derive(Default)]
pub(super) struct MouseResizeController {
    session: Option<ResizeSession>,
    timer: Option<CFRunLoopTimer>,
    /// Mouse-down time of the press that started the last drag. A press starts at
    /// most one drag, so late notifications after release can't start another.
    last_used_press: Option<Instant>,
}

impl MouseResizeController {
    /// The window currently being dragged, if any.
    pub(super) fn active_window(&self) -> Option<WindowId> {
        self.session.as_ref().map(|s| s.window_id)
    }
}

impl Drop for MouseResizeController {
    fn drop(&mut self) {
        if let Some(timer) = self.timer.take() {
            invalidate(&timer);
        }
    }
}

/// Handle a frame captured from a move/resize notification while the mouse was down.
pub(super) fn on_drag_frame(ctx: &RunLoopContext, pid: i32, drag: DraggedFrame) {
    if !any_drag_enabled(&ctx.state.borrow()) {
        return;
    }

    {
        let mut controller = ctx.mouse_resize.borrow_mut();
        if let Some(session) = controller.session.as_mut() {
            // Only the window that started the drag matters. Other windows report
            // moves too, because live retiles reposition them.
            if session.window_id == drag.window_id {
                session.update(drag.frame);
            }
            return;
        }
    }

    let last_used_press = ctx.mouse_resize.borrow().last_used_press;
    let Some(session) = try_start_session(&ctx.state.borrow(), pid, drag, last_used_press) else {
        return;
    };
    tracing::info!(
        "Mouse {:?} started: window {} on display {} (tile {:?}, at press {:?} -> {:?})",
        session.kind,
        session.window_id,
        session.display_id,
        session.baseline,
        session.start,
        session.latest
    );
    let interval_ms = ctx.state.borrow().config.mouse_resize_interval_ms;
    let timer = start_timer(ctx, interval_ms);
    crate::macos::set_active_drag_window(Some(session.window_id));
    let mut controller = ctx.mouse_resize.borrow_mut();
    controller.last_used_press = last_mouse_gesture().map(|g| g.down_time);
    controller.session = Some(session);
    controller.timer = Some(timer);
}

/// Decide whether this frame is the start of a user resize of a tiled window.
fn try_start_session(
    state: &State,
    pid: i32,
    drag: DraggedFrame,
    last_used_press: Option<Instant>,
) -> Option<ResizeSession> {
    let window = state.windows.get(&drag.window_id)?;
    if window.pid != pid {
        return None;
    }
    // Yashiki itself just moved this window: the notification is our own write.
    if state.should_suppress_frame_write(window.id) {
        return None;
    }
    let display_id = window.display_id;
    if state.is_on_fullscreen_space(display_id) {
        return None;
    }
    // Only tiled windows that are currently laid out (not floating/fullscreen/hidden).
    if !state
        .visible_windows_on_display(display_id)
        .iter()
        .any(|w| w.id == window.id)
    {
        return None;
    }
    // Where the window really was when the button went down. The tile can differ
    // from that (fixed-size apps, apps that snap to character cells), and comparing
    // a title-bar drag against the tile would make it look like a resize.
    let start = last_mouse_gesture()
        .and_then(|g| g.frame_at_press(window.id))
        .map(|b| Rect::from_bounds(&b))
        .unwrap_or(window.frame);
    let config = &state.config;
    let kind = if is_resize(&start, &drag.frame) {
        if config.mouse_resize_mode != MouseResizeMode::Enabled {
            return None;
        }
        // A held button isn't enough: apps also resize themselves (e.g. a browser
        // adjusting its height) while the user clicks somewhere else. Only count
        // it when the user pressed on an edge that actually moved.
        if !user_grabbed_moved_edge(window.id, &start, &drag.frame, last_used_press) {
            return None;
        }
        DragKind::Resize
    } else if config.mouse_move_mode == MouseMoveMode::Enabled && is_move(&start, &drag.frame) {
        // A plain title-bar drag stays a plain move; only a drag started with the
        // modifier held moves the whole layout.
        if !user_started_layout_move(
            window.id,
            &start,
            config.mouse_move_modifier,
            last_used_press,
        ) {
            return None;
        }
        DragKind::Move
    } else {
        tracing::debug!(
            "Mouse resize: window {} moved, not resized ({:?} -> {:?}); ignoring",
            window.id,
            start,
            drag.frame
        );
        return None;
    };
    let display = state.displays.get(&display_id)?;
    Some(ResizeSession {
        kind,
        window_id: window.id,
        display_id,
        baseline: window.frame,
        start,
        gap_frame: GapFrame {
            origin: display.gap_origin(state.config.outer_gap_origin),
            usable: display.frame,
        },
        baseline_gap: state.outer_gap_for(display_id),
        layout_name: state.current_layout_for_display(display_id).to_string(),
        latest: drag.frame,
        dirty: true,
        started_at: Instant::now(),
        last_change: Instant::now(),
    })
}

fn any_drag_enabled(state: &State) -> bool {
    state.config.mouse_resize_mode == MouseResizeMode::Enabled
        || state.config.mouse_move_mode == MouseMoveMode::Enabled
}

fn kind_enabled(state: &State, kind: DragKind) -> bool {
    match kind {
        DragKind::Resize => state.config.mouse_resize_mode == MouseResizeMode::Enabled,
        DragKind::Move => state.config.mouse_move_mode == MouseMoveMode::Enabled,
    }
}

/// Did the user start this drag inside the window with the move modifier held?
fn user_started_layout_move(
    window_id: WindowId,
    start: &Rect,
    modifier: MouseModifier,
    last_used_press: Option<Instant>,
) -> bool {
    if mouse_button_watcher_running() {
        let Some(gesture) = last_mouse_gesture() else {
            return false;
        };
        if last_used_press == Some(gesture.down_time) || !gesture.is_recent(DRAG_GESTURE_GRACE) {
            return false;
        }
        if !gesture.had_modifier(modifier) {
            tracing::debug!(
                "Mouse move: window {} moved without {:?} held; ignoring",
                window_id,
                modifier
            );
            return false;
        }
        let inside = point_in_rect(start, gesture.down_at);
        if !inside {
            tracing::debug!(
                "Mouse move: window {} moved but press at {:?} was outside it; ignoring",
                window_id,
                gesture.down_at
            );
        }
        return inside;
    }
    // No recorded press: fall back to the live modifier state.
    is_modifier_down(modifier)
}

/// Did the user press on the edge that moved? Uses the recorded mouse-down location
/// when the button watcher is running (timing-independent), otherwise the live cursor.
fn user_grabbed_moved_edge(
    window_id: WindowId,
    start: &Rect,
    current: &Rect,
    last_used_press: Option<Instant>,
) -> bool {
    if mouse_button_watcher_running() {
        let Some(gesture) = last_mouse_gesture() else {
            tracing::debug!(
                "Mouse resize: window {} resized with no recorded press; ignoring",
                window_id
            );
            return false;
        };
        if last_used_press == Some(gesture.down_time) {
            tracing::debug!(
                "Mouse resize: window {} resized after its press already ended a drag; ignoring",
                window_id
            );
            return false;
        }
        if !gesture.is_recent(DRAG_GESTURE_GRACE) {
            tracing::debug!(
                "Mouse resize: window {} resized long after the last press; ignoring",
                window_id
            );
            return false;
        }
        let ok = press_on_moved_edge(start, current, gesture.down_at);
        if !ok {
            tracing::debug!(
                "Mouse resize: window {} resized ({:?} -> {:?}) but press at {:?} was not on a moved edge; ignoring",
                window_id, start, current, gesture.down_at
            );
        }
        return ok;
    }
    let Some(cursor) = current_cursor_position() else {
        tracing::debug!("Mouse resize: cursor position unavailable, ignoring resize");
        return false;
    };
    let ok = cursor_grabs_moved_edge(start, current, cursor);
    if !ok {
        tracing::debug!(
            "Mouse resize: window {} resized ({:?} -> {:?}) but cursor at {:?} is not on a moved edge; ignoring",
            window_id, start, current, cursor
        );
    }
    ok
}

fn invalidate(timer: &CFRunLoopTimer) {
    unsafe { CFRunLoopTimerInvalidate(timer.as_concrete_TypeRef()) };
}

fn start_timer(ctx: &RunLoopContext, interval_ms: u64) -> CFRunLoopTimer {
    let interval = (interval_ms.max(1) as f64) / 1000.0;
    let mut context = CFRunLoopTimerContext {
        version: 0,
        info: ctx as *const RunLoopContext as *mut c_void,
        retain: None,
        release: None,
        copyDescription: None,
    };
    let timer = CFRunLoopTimer::new(
        unsafe { CFAbsoluteTimeGetCurrent() } + interval,
        interval,
        0,
        0,
        timer_callback,
        &mut context,
    );
    CFRunLoop::get_current().add_timer(&timer, unsafe { kCFRunLoopCommonModes });
    timer
}

extern "C" fn timer_callback(_timer: CFRunLoopTimerRef, info: *mut c_void) {
    let ctx = unsafe { &*(info as *const RunLoopContext) };
    tick(ctx);
}

/// Periodic work while a drag is active.
fn tick(ctx: &RunLoopContext) {
    let Some(kind) = ctx.mouse_resize.borrow().session.as_ref().map(|s| s.kind) else {
        return;
    };
    let (enabled, interval_ms) = {
        let state = ctx.state.borrow();
        (
            kind_enabled(&state, kind),
            state.config.mouse_resize_interval_ms,
        )
    };
    if !enabled {
        finish(ctx);
        return;
    }

    let session = {
        let mut controller = ctx.mouse_resize.borrow_mut();
        let Some(session) = controller.session.as_mut() else {
            return;
        };
        // The drag is over once the button is up *and* the window has stopped
        // changing. Some apps (seen with Firefox-based browsers) report the button
        // as released while the user is still resizing, so a released button alone
        // would end the drag early and snap the window back mid-gesture.
        let settle = Duration::from_millis((interval_ms * 2).max(MIN_SETTLE_MS));
        if !is_left_mouse_button_down() && session.last_change.elapsed() >= settle {
            drop(controller);
            finish(ctx);
            return;
        }
        if !session.dirty {
            return;
        }
        session.dirty = false;
        session.clone()
    };

    let started = Instant::now();
    apply_adjustments(&ctx.state, &ctx.layout_engine_manager, &session);
    // Only the dragged display: other displays sharing the layout engine catch up
    // in the full retile when the drag ends.
    do_live_drag_retile(
        &ctx.state,
        &ctx.layout_engine_manager,
        &ctx.window_manipulator,
        session.display_id,
        session.window_id,
    );
    tracing::debug!(
        "Mouse {:?}: live retile took {:.1}ms",
        session.kind,
        started.elapsed().as_secs_f64() * 1000.0
    );
}

/// End the active drag (if any): apply its final frame and retile everything,
/// including the dragged window, which snaps into its computed slot.
pub(super) fn finish(ctx: &RunLoopContext) {
    let (session, timer) = {
        let mut controller = ctx.mouse_resize.borrow_mut();
        (controller.session.take(), controller.timer.take())
    };
    if let Some(timer) = timer {
        invalidate(&timer);
    }
    let Some(mut session) = session else {
        return;
    };
    crate::macos::set_active_drag_window(None);

    // Notifications after mouse-up carry no frame, so read where the window ended up.
    if let Some(frame) = current_frame(session.window_id) {
        session.update(frame);
    }
    tracing::info!(
        "Mouse {:?} finished: window {} after {}ms ({:?} -> {:?})",
        session.kind,
        session.window_id,
        session.started_at.elapsed().as_millis(),
        session.baseline,
        session.latest
    );

    // A window that closed mid-drag has nothing left to apply.
    if ctx.state.borrow().windows.contains_key(&session.window_id) {
        apply_adjustments(&ctx.state, &ctx.layout_engine_manager, &session);
    }
    do_retile(
        &ctx.state,
        &ctx.layout_engine_manager,
        &ctx.window_manipulator,
    );
}

fn current_frame(window_id: WindowId) -> Option<Rect> {
    get_on_screen_windows()
        .into_iter()
        .find(|w| w.window_id == window_id)
        .map(|w| Rect::from_bounds(&w.bounds))
}

/// Push the session's adjustments into state (outer gap) and the layout engine.
fn apply_adjustments(
    state: &RefCell<State>,
    layout_engine_manager: &RefCell<LayoutEngineManager>,
    session: &ResizeSession,
) {
    let adjustments = session.adjustments();

    // Gap sides are recomputed from the drag's starting gap every time, so dragging
    // an edge back to where it started restores the original value.
    let new_gap = apply_gap_adjustments(session.baseline_gap, &adjustments);
    {
        let mut state = state.borrow_mut();
        // Gaps set by dragging apply to the dragged window's display only.
        if state.outer_gap_for(session.display_id) != new_gap {
            tracing::debug!(
                "Mouse resize: outer gap {} on display {}",
                new_gap,
                session.display_id
            );
            state.set_display_outer_gap(session.display_id, new_gap);
        }
    }

    let layout_edges: Vec<_> = adjustments
        .iter()
        .filter_map(|a| match *a {
            EdgeAdjustment::Layout { edge, position } => Some((edge, position)),
            EdgeAdjustment::OuterGap { .. } => None,
        })
        .collect();
    if layout_edges.is_empty() {
        return;
    }

    let mut manager = layout_engine_manager.borrow_mut();
    // `drag-edge` positions refer to the engine's most recent layout. One engine
    // process can serve several displays, so lay out this window's display first.
    if let Some((width, height, window_ids)) =
        layout_request_for_display(&state.borrow(), session.display_id)
    {
        if let Err(e) = manager.request_layout(&session.layout_name, width, height, &window_ids) {
            tracing::warn!("Mouse resize: layout request failed: {}", e);
            return;
        }
    }
    for (edge, position) in layout_edges {
        let args = [
            session.window_id.to_string(),
            edge.as_str().to_string(),
            position.to_string(),
        ];
        if let Err(e) = manager.send_command(&session.layout_name, "drag-edge", &args) {
            // Expected for edges the layout doesn't model; they snap back on release.
            tracing::debug!("Mouse resize: drag-edge {:?} not applied: {}", args, e);
        }
    }
}

/// Same inputs a retile would send for `display_id`: usable size and tiled windows.
fn layout_request_for_display(
    state: &State,
    display_id: DisplayId,
) -> Option<(u32, u32, Vec<u32>)> {
    let area = state.tiling_area(display_id)?;
    let window_ids: Vec<u32> = state
        .visible_windows_on_display(display_id)
        .iter()
        .map(|w| w.id)
        .collect();
    if window_ids.is_empty() {
        return None;
    }
    Some((area.width, area.height, window_ids))
}
