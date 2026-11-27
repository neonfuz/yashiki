use crate::core::Rect;

/// Live frame of a window that was moved/resized while the left mouse button
/// was held, captured from the AX notification. Used by mouse resize.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DraggedFrame {
    pub window_id: u32,
    pub frame: Rect,
}

#[derive(Debug, Clone)]
pub enum Event {
    WindowCreated {
        pid: i32,
    },
    WindowDestroyed {
        pid: i32,
    },
    /// Synthetic: re-sync an app's windows a little after one was destroyed,
    /// once its close animation has finished (see `app::destroy_recheck`).
    RecheckWindows {
        pid: i32,
    },
    FocusedWindowChanged,
    WindowMoved {
        pid: i32,
        drag: Option<DraggedFrame>,
    },
    WindowResized {
        pid: i32,
        drag: Option<DraggedFrame>,
    },
    WindowMiniaturized {
        pid: i32,
    },
    WindowDeminiaturized {
        pid: i32,
    },
    ApplicationActivated {
        pid: i32,
    },
    ApplicationDeactivated,
    ApplicationHidden,
    ApplicationShown,
}
