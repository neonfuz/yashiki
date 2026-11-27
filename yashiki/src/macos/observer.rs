use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::Arc;

use core_foundation::base::TCFType;
use core_foundation::runloop::{
    kCFRunLoopDefaultMode, CFRunLoop, CFRunLoopGetMain, CFRunLoopSourceRef, CFRunLoopSourceSignal,
    CFRunLoopWakeUp,
};
use core_foundation::string::{CFString, CFStringRef};

use crate::core::Rect;
use crate::event::{DraggedFrame, Event};
use crate::macos::accessibility::{
    notification, AXObserver, AXObserverRef, AXUIElement, AXUIElementRef,
};
use crate::macos::display::get_on_screen_windows;
use crate::macos::{is_left_mouse_button_down, last_mouse_gesture, DRAG_GESTURE_GRACE};

/// Whether move/resize notifications should capture the live window frame while
/// the mouse button is held. Mirrors `config.mouse_resize_mode` so the AX
/// callback avoids extra AX round-trips when the feature is off.
static CAPTURE_DRAG_FRAMES: AtomicBool = AtomicBool::new(false);

/// Window currently being mouse-resized (0 = none). While set, only this window's
/// frame is captured; the other windows moved by live retiles are skipped.
static ACTIVE_DRAG_WINDOW: AtomicU32 = AtomicU32::new(0);

/// Cap on each AX read made from the observer callback during a drag, so an app
/// that is slow to answer mid live-resize can't stall the main thread.
/// Only applies while a press is held or was just released, so a busy app can be
/// given time without slowing anything down the rest of the time.
const DRAG_FRAME_AX_TIMEOUT_SECS: f32 = 0.3;

pub fn set_capture_drag_frames(enabled: bool) {
    CAPTURE_DRAG_FRAMES.store(enabled, Ordering::Relaxed);
}

pub fn set_active_drag_window(window_id: Option<u32>) {
    ACTIVE_DRAG_WINDOW.store(window_id.unwrap_or(0), Ordering::Relaxed);
}

/// Read the window ID and frame of `element` if the user is currently dragging.
///
/// Outside a drag this requires a left-button press that is still held or was
/// released only moments ago (the notification may be handled late under load),
/// falling back to polling the button if the watcher isn't running. Once a drag is active,
/// frames for the dragged window are captured regardless of the button state: some
/// apps report the button as released while the user is still resizing, and the
/// controller decides when the drag is over.
fn capture_drag_frame(element: AXUIElementRef) -> Option<DraggedFrame> {
    if !CAPTURE_DRAG_FRAMES.load(Ordering::Relaxed) || element.is_null() {
        return None;
    }
    let active = ACTIVE_DRAG_WINDOW.load(Ordering::Relaxed);
    if active == 0 {
        let recent_press = last_mouse_gesture().is_some_and(|g| g.is_recent(DRAG_GESTURE_GRACE));
        if !recent_press && !is_left_mouse_button_down() {
            return None;
        }
    }
    let element = unsafe { AXUIElement::wrap_under_get_rule(element) };
    element.set_messaging_timeout(DRAG_FRAME_AX_TIMEOUT_SECS);
    let window_id = element.window_id()?;
    if active != 0 && active != window_id {
        return None;
    }
    let (pos, size) = match (element.position(), element.size()) {
        (Ok(pos), Ok(size)) => (pos, size),
        (pos, size) => {
            tracing::debug!(
                "Mouse resize: could not read frame of window {} (position: {:?}, size: {:?})",
                window_id,
                pos.err(),
                size.err()
            );
            return None;
        }
    };
    Some(DraggedFrame {
        window_id,
        frame: Rect {
            x: pos.x.round() as i32,
            y: pos.y.round() as i32,
            width: size.width.max(0.0).round() as u32,
            height: size.height.max(0.0).round() as u32,
        },
    })
}

pub struct ObserverManager {
    observers: HashMap<i32, (AXObserver, *mut c_void)>,
    incomplete_observers: HashSet<i32>,
    event_tx: std_mpsc::Sender<Event>,
    source_ptr: Arc<AtomicPtr<c_void>>,
}

struct CallbackContext {
    pid: i32,
    event_tx: std_mpsc::Sender<Event>,
    source_ptr: Arc<AtomicPtr<c_void>>,
}

impl ObserverManager {
    pub fn new(event_tx: std_mpsc::Sender<Event>, source_ptr: Arc<AtomicPtr<c_void>>) -> Self {
        Self {
            observers: HashMap::new(),
            incomplete_observers: HashSet::new(),
            event_tx,
            source_ptr,
        }
    }

    pub fn start(&mut self) {
        let windows = get_on_screen_windows();
        let mut pids: Vec<i32> = windows.iter().map(|w| w.pid).collect();
        pids.sort();
        pids.dedup();

        tracing::info!("Starting observers for {} applications", pids.len());

        for pid in pids {
            if let Err(e) = self.add_observer(pid) {
                tracing::warn!("Failed to add observer for pid {}: {}", pid, e);
            }
        }
    }

    pub fn add_observer(&mut self, pid: i32) -> Result<(), i32> {
        if self.observers.contains_key(&pid) {
            return Ok(());
        }

        let observer = AXObserver::new(pid, observer_callback)?;
        let app = AXUIElement::application(pid);

        let context = Box::new(CallbackContext {
            pid,
            event_tx: self.event_tx.clone(),
            source_ptr: self.source_ptr.clone(),
        });
        let refcon = Box::into_raw(context) as *mut c_void;

        let notifications = [
            notification::WINDOW_CREATED,
            notification::WINDOW_MOVED,
            notification::WINDOW_RESIZED,
            notification::WINDOW_MINIATURIZED,
            notification::WINDOW_DEMINIATURIZED,
            notification::FOCUSED_WINDOW_CHANGED,
            notification::UI_ELEMENT_DESTROYED,
            notification::APPLICATION_ACTIVATED,
            notification::APPLICATION_DEACTIVATED,
            notification::APPLICATION_HIDDEN,
            notification::APPLICATION_SHOWN,
        ];

        let mut has_failure = false;
        for notif in notifications {
            if let Err(e) = observer.add_notification(&app, notif, refcon) {
                tracing::debug!(
                    "Failed to add notification {} for pid {}: {}",
                    notif,
                    pid,
                    e
                );
                has_failure = true;
            }
        }

        let run_loop = CFRunLoop::get_current();
        let source = observer.run_loop_source();
        run_loop.add_source(&source, unsafe { kCFRunLoopDefaultMode });

        self.observers.insert(pid, (observer, refcon));

        if has_failure {
            self.incomplete_observers.insert(pid);
            tracing::debug!("Added observer for pid {} (incomplete)", pid);
        } else {
            self.incomplete_observers.remove(&pid);
            tracing::debug!("Added observer for pid {}", pid);
        }

        Ok(())
    }

    pub fn remove_observer(&mut self, pid: i32) {
        if let Some((observer, refcon)) = self.observers.remove(&pid) {
            // The run loop retains the observer's source, so dropping the observer alone does
            // not stop callbacks. Detach the source first; otherwise a later notification
            // would dereference the CallbackContext freed below (use-after-free).
            let source = observer.run_loop_source();
            CFRunLoop::get_current().remove_source(&source, unsafe { kCFRunLoopDefaultMode });
            drop(observer);
            unsafe { drop(Box::from_raw(refcon as *mut CallbackContext)) };
            self.incomplete_observers.remove(&pid);
            tracing::debug!("Removed observer for pid {}", pid);
        }
    }

    /// Queue a synthetic event as if an observer had reported it.
    pub fn inject(&self, event: Event) {
        send_event(&self.event_tx, &self.source_ptr, event);
    }

    pub fn has_observer(&self, pid: i32) -> bool {
        self.observers.contains_key(&pid)
    }

    pub fn has_incomplete_observer(&self, pid: i32) -> bool {
        self.incomplete_observers.contains(&pid)
    }

    pub fn reregister_observer(&mut self, pid: i32) -> Result<(), i32> {
        self.remove_observer(pid);
        self.add_observer(pid)
    }
}

extern "C" fn observer_callback(
    _observer: AXObserverRef,
    element: AXUIElementRef,
    notification: CFStringRef,
    refcon: *mut c_void,
) {
    if refcon.is_null() {
        return;
    }

    let context = unsafe { &*(refcon as *const CallbackContext) };
    let notif = unsafe { CFString::wrap_under_get_rule(notification) };
    let notif_str = notif.to_string();

    let event = match notif_str.as_str() {
        notification::WINDOW_CREATED => Some(Event::WindowCreated { pid: context.pid }),
        notification::UI_ELEMENT_DESTROYED => Some(Event::WindowDestroyed { pid: context.pid }),
        notification::FOCUSED_WINDOW_CHANGED => Some(Event::FocusedWindowChanged),
        notification::WINDOW_MOVED => Some(Event::WindowMoved {
            pid: context.pid,
            drag: capture_drag_frame(element),
        }),
        notification::WINDOW_RESIZED => Some(Event::WindowResized {
            pid: context.pid,
            drag: capture_drag_frame(element),
        }),
        notification::WINDOW_MINIATURIZED => Some(Event::WindowMiniaturized { pid: context.pid }),
        notification::WINDOW_DEMINIATURIZED => {
            Some(Event::WindowDeminiaturized { pid: context.pid })
        }
        notification::APPLICATION_ACTIVATED => {
            Some(Event::ApplicationActivated { pid: context.pid })
        }
        notification::APPLICATION_DEACTIVATED => Some(Event::ApplicationDeactivated),
        notification::APPLICATION_HIDDEN => Some(Event::ApplicationHidden),
        notification::APPLICATION_SHOWN => Some(Event::ApplicationShown),
        _ => {
            tracing::debug!("Unknown notification: {}", notif_str);
            None
        }
    };

    if let Some(event) = event {
        tracing::debug!("Observer event: {:?}", event);
        send_event(&context.event_tx, &context.source_ptr, event);
    }
}

/// Queue an event for the main thread and wake its run loop source.
fn send_event(event_tx: &std_mpsc::Sender<Event>, source_ptr: &AtomicPtr<c_void>, event: Event) {
    if let Err(e) = event_tx.send(event) {
        tracing::error!("Failed to send event: {}", e);
    }

    // Signal the CFRunLoopSource to wake up the main thread
    let source = source_ptr.load(Ordering::Acquire);
    if !source.is_null() {
        unsafe {
            CFRunLoopSourceSignal(source as CFRunLoopSourceRef);
            CFRunLoopWakeUp(CFRunLoopGetMain());
        }
    }
}
