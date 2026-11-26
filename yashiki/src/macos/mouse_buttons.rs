//! Records left mouse-button gestures (press location and timing) for mouse resize.
//!
//! The AX notifications that report a window resize are processed on the main
//! thread, which can lag well behind the user under load: by the time a resize is
//! handled, the button may already be released and the cursor elsewhere. Asking
//! "is the button down / where is the cursor *now*?" at that point misses quick
//! drags.
//!
//! Instead, a listen-only event tap on its own thread records each press as it
//! happens. A session event tap sees events before they reach the target app, so the
//! press is recorded before the app can start resizing. Mouse resize then asks
//! where the press was and whether it is still held or was released only
//! moments ago.

use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::macos::{on_screen_window_frames, Bounds};
use core_foundation::base::TCFType;
use core_foundation::runloop::{kCFRunLoopCommonModes, CFRunLoop};
use core_foundation_sys::mach_port::CFMachPortRef;
use core_graphics::event::{
    CGEventTap, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement, CGEventType,
    CallbackResult,
};
use yashiki_ipc::MouseModifier;

extern "C" {
    fn CGEventTapEnable(tap: CFMachPortRef, enable: bool);
    fn CGEventSourceFlagsState(state_id: i32) -> u64;
}

/// `CGEventFlags` bit for each modifier.
fn modifier_mask(modifier: MouseModifier) -> u64 {
    match modifier {
        MouseModifier::Shift => 0x0002_0000,
        MouseModifier::Ctrl => 0x0004_0000,
        MouseModifier::Alt => 0x0008_0000,
        MouseModifier::Cmd => 0x0010_0000,
    }
}

/// Whether `modifier` is held right now. Fallback for when no press was recorded.
pub fn is_modifier_down(modifier: MouseModifier) -> bool {
    const COMBINED_SESSION_STATE: i32 = 0;
    unsafe { CGEventSourceFlagsState(COMBINED_SESSION_STATE) & modifier_mask(modifier) != 0 }
}

/// One press of the left mouse button.
#[derive(Debug, Clone, PartialEq)]
pub struct MouseGesture {
    /// Where the button went down, in global display coordinates (top-left origin).
    pub down_at: (f64, f64),
    pub down_time: Instant,
    /// When the button was released, or `None` while it is still held.
    pub up_time: Option<Instant>,
    /// Actual on-screen window frames at the moment of the press. Lets mouse resize
    /// compare a drag against where the window really was, which can differ from
    /// its tile (fixed-size apps, apps that snap to character cells).
    pub window_frames: Arc<HashMap<u32, Bounds>>,
    /// Modifier keys held when the button went down (`CGEventFlags` bits).
    pub modifier_flags: u64,
}

impl MouseGesture {
    /// Actual frame of `window_id` when the button went down, if it was on screen.
    pub fn frame_at_press(&self, window_id: u32) -> Option<Bounds> {
        self.window_frames.get(&window_id).copied()
    }

    /// Whether `modifier` was held when the button went down.
    pub fn had_modifier(&self, modifier: MouseModifier) -> bool {
        self.modifier_flags & modifier_mask(modifier) != 0
    }

    /// True while the button is held, or if it was released within `grace`.
    pub fn is_recent(&self, grace: Duration) -> bool {
        match self.up_time {
            None => true,
            Some(up) => up.elapsed() <= grace,
        }
    }
}

/// How long after release a press still counts. Covers resize notifications that
/// the main thread only gets to after the user has already let go.
pub const DRAG_GESTURE_GRACE: Duration = Duration::from_millis(1000);

static LAST_GESTURE: Mutex<Option<MouseGesture>> = Mutex::new(None);
static STARTED: AtomicBool = AtomicBool::new(false);
static RUNNING: AtomicBool = AtomicBool::new(false);

/// The most recent left-button gesture, if the watcher is running and saw one.
pub fn last_mouse_gesture() -> Option<MouseGesture> {
    if !RUNNING.load(Ordering::Acquire) {
        return None;
    }
    LAST_GESTURE.lock().unwrap().clone()
}

/// Whether the watcher thread's tap is up. If not, callers fall back to polling.
pub fn mouse_button_watcher_running() -> bool {
    RUNNING.load(Ordering::Acquire)
}

/// Start the button watcher thread (idempotent). It only receives left-button
/// down/up events and never blocks or modifies them, so it is left running once
/// started rather than torn down when the feature is disabled.
pub fn start_mouse_button_watcher() {
    if STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("yashiki-mouse-buttons".into())
        .spawn(run_watcher);
    if let Err(e) = spawned {
        tracing::error!("Failed to spawn mouse button watcher thread: {}", e);
        STARTED.store(false, Ordering::Release);
    }
}

fn run_watcher() {
    let mach_port: Arc<AtomicPtr<c_void>> = Arc::new(AtomicPtr::new(ptr::null_mut()));
    let mach_port_cb = Arc::clone(&mach_port);

    let tap = CGEventTap::new(
        CGEventTapLocation::Session,
        CGEventTapPlacement::HeadInsertEventTap,
        CGEventTapOptions::ListenOnly,
        vec![CGEventType::LeftMouseDown, CGEventType::LeftMouseUp],
        move |_proxy, event_type, event| {
            match event_type {
                CGEventType::LeftMouseDown => {
                    let p = event.location();
                    let down_time = Instant::now();
                    // Snapshot before the press reaches the app (a session tap sees it
                    // first), so frames are from before any move or resize begins.
                    let window_frames = Arc::new(on_screen_window_frames());
                    let modifier_flags = event.get_flags().bits();
                    *LAST_GESTURE.lock().unwrap() = Some(MouseGesture {
                        down_at: (p.x, p.y),
                        down_time,
                        up_time: None,
                        window_frames,
                        modifier_flags,
                    });
                }
                CGEventType::LeftMouseUp => {
                    if let Some(g) = LAST_GESTURE.lock().unwrap().as_mut() {
                        g.up_time.get_or_insert_with(Instant::now);
                    }
                }
                CGEventType::TapDisabledByTimeout | CGEventType::TapDisabledByUserInput => {
                    tracing::warn!("Mouse button watcher tap disabled, re-enabling");
                    let port = mach_port_cb.load(Ordering::Acquire);
                    if !port.is_null() {
                        unsafe { CGEventTapEnable(port as CFMachPortRef, true) };
                    }
                }
                _ => {}
            }
            CallbackResult::Keep
        },
    );
    let tap = match tap {
        Ok(tap) => tap,
        Err(_) => {
            tracing::error!(
                "Failed to create mouse button watcher tap; mouse resize falls back to polling"
            );
            return;
        }
    };
    mach_port.store(
        tap.mach_port().as_concrete_TypeRef() as *mut c_void,
        Ordering::Release,
    );
    let source = match tap.mach_port().create_runloop_source(0) {
        Ok(source) => source,
        Err(_) => {
            tracing::error!("Failed to create run loop source for mouse button watcher");
            return;
        }
    };
    let run_loop = CFRunLoop::get_current();
    run_loop.add_source(&source, unsafe { kCFRunLoopCommonModes });
    tap.enable();
    RUNNING.store(true, Ordering::Release);
    tracing::info!("Mouse button watcher started");

    CFRunLoop::run_current();

    RUNNING.store(false, Ordering::Release);
    tracing::warn!("Mouse button watcher run loop exited");
}
