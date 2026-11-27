//! Delayed re-sync of an app's windows after one of them is destroyed.
//!
//! `AXUIElementDestroyed` fires while macOS is still playing the window's close
//! animation, and the closing window stays in the on-screen window list until the
//! animation ends. The sync triggered by the notification therefore still sees the
//! window, and since nothing else fires afterwards, the layout keeps a hole for it
//! until something unrelated (a tag switch, quitting the app) re-syncs.
//!
//! So after a destroy notification for an app with tracked windows, re-check that
//! app a little later, and once more after that for slow animations. Rechecks are
//! delivered as [`Event::RecheckWindows`] through the observer event queue, so
//! they take the normal path (sync, focus fallback, retile, state events), and
//! being a different event they never schedule further rechecks.

use std::collections::HashSet;
use std::ffi::c_void;
use std::time::{Duration, Instant};

use core_foundation::base::TCFType;
use core_foundation::date::CFAbsoluteTimeGetCurrent;
use core_foundation::runloop::{
    kCFRunLoopCommonModes, CFRunLoop, CFRunLoopTimer, CFRunLoopTimerContext, CFRunLoopTimerRef,
};
use core_foundation_sys::runloop::CFRunLoopTimerInvalidate;

use super::RunLoopContext;
use crate::event::Event;

/// When to re-check after a destroy notification. The close animation usually
/// takes ~200ms; the second pass covers slow or busy apps.
const RECHECK_DELAYS: [Duration; 2] = [Duration::from_millis(300), Duration::from_millis(1000)];

/// Pending rechecks, independent of the run loop (unit-testable).
#[derive(Default)]
struct RecheckQueue {
    /// (due, pid)
    entries: Vec<(Instant, i32)>,
}

impl RecheckQueue {
    /// Queue rechecks for `pid`. A burst of destroy notifications for the same
    /// app is covered by the rechecks already queued, so those don't queue more
    /// (and an app that keeps reporting destroys can't postpone them forever).
    fn schedule(&mut self, pid: i32, now: Instant) -> bool {
        if self.entries.iter().any(|&(_, p)| p == pid) {
            return false;
        }
        self.entries
            .extend(RECHECK_DELAYS.iter().map(|&delay| (now + delay, pid)));
        true
    }

    /// Remove and return the pids whose rechecks are due (each pid once).
    fn take_due(&mut self, now: Instant) -> Vec<i32> {
        let mut due = HashSet::new();
        self.entries.retain(|&(at, pid)| {
            if at <= now {
                due.insert(pid);
                false
            } else {
                true
            }
        });
        let mut pids: Vec<i32> = due.into_iter().collect();
        pids.sort_unstable();
        pids
    }

    fn next_due(&self) -> Option<Instant> {
        self.entries.iter().map(|&(at, _)| at).min()
    }
}

#[derive(Default)]
pub(super) struct DestroyRecheck {
    queue: RecheckQueue,
    timer: Option<CFRunLoopTimer>,
}

impl Drop for DestroyRecheck {
    fn drop(&mut self) {
        if let Some(timer) = self.timer.take() {
            unsafe { CFRunLoopTimerInvalidate(timer.as_concrete_TypeRef()) };
        }
    }
}

/// Call for every `WindowDestroyed` notification after it has been handled.
pub(super) fn on_window_destroyed(ctx: &RunLoopContext, pid: i32) {
    // Only apps Yashiki manages windows for; other apps' destroy notifications
    // (e.g. transient UI elements) can't leave a stale tile behind.
    if !ctx.state.borrow().has_windows_for_pid(pid) {
        return;
    }
    let mut recheck = ctx.destroy_recheck.borrow_mut();
    if recheck.queue.schedule(pid, Instant::now()) {
        arm(ctx, &mut recheck);
    }
}

/// (Re)arm the one-shot timer for the earliest pending recheck.
fn arm(ctx: &RunLoopContext, recheck: &mut DestroyRecheck) {
    if let Some(timer) = recheck.timer.take() {
        unsafe { CFRunLoopTimerInvalidate(timer.as_concrete_TypeRef()) };
    }
    let Some(due) = recheck.queue.next_due() else {
        return;
    };
    let delay = due.saturating_duration_since(Instant::now()).as_secs_f64();
    let mut context = CFRunLoopTimerContext {
        version: 0,
        info: ctx as *const RunLoopContext as *mut c_void,
        retain: None,
        release: None,
        copyDescription: None,
    };
    let timer = CFRunLoopTimer::new(
        unsafe { CFAbsoluteTimeGetCurrent() } + delay,
        0.0,
        0,
        0,
        timer_callback,
        &mut context,
    );
    CFRunLoop::get_current().add_timer(&timer, unsafe { kCFRunLoopCommonModes });
    recheck.timer = Some(timer);
}

extern "C" fn timer_callback(_timer: CFRunLoopTimerRef, info: *mut c_void) {
    let ctx = unsafe { &*(info as *const RunLoopContext) };
    let due = {
        let mut recheck = ctx.destroy_recheck.borrow_mut();
        let due = recheck.queue.take_due(Instant::now());
        arm(ctx, &mut recheck);
        due
    };
    // Queued, not handled inline: the observer source processes them next, with
    // the same bookkeeping as real notifications.
    let observers = ctx.observer_manager.borrow();
    for pid in due {
        tracing::debug!(
            "Re-checking windows of pid {} after a window was destroyed",
            pid
        );
        observers.inject(Event::RecheckWindows { pid });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedules_both_passes_once_per_burst() {
        let t0 = Instant::now();
        let mut q = RecheckQueue::default();
        assert!(q.schedule(42, t0));
        // More destroys from the same app while rechecks are pending: no-op.
        assert!(!q.schedule(42, t0 + Duration::from_millis(100)));
        assert_eq!(q.entries.len(), 2);
        assert_eq!(q.next_due(), Some(t0 + RECHECK_DELAYS[0]));
    }

    #[test]
    fn takes_due_pids_in_passes() {
        let t0 = Instant::now();
        let mut q = RecheckQueue::default();
        q.schedule(1, t0);
        q.schedule(2, t0 + Duration::from_millis(50));

        assert!(q.take_due(t0 + Duration::from_millis(100)).is_empty());
        assert_eq!(q.take_due(t0 + Duration::from_millis(400)), vec![1, 2]);
        assert_eq!(q.next_due(), Some(t0 + RECHECK_DELAYS[1]));
        assert_eq!(q.take_due(t0 + Duration::from_secs(2)), vec![1, 2]);
        assert_eq!(q.next_due(), None);
    }

    #[test]
    fn can_schedule_again_after_rechecks_ran() {
        let t0 = Instant::now();
        let mut q = RecheckQueue::default();
        q.schedule(7, t0);
        q.take_due(t0 + Duration::from_secs(2));
        assert!(q.schedule(7, t0 + Duration::from_secs(3)));
    }
}
