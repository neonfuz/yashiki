use yashiki_ipc::{
    AutoRaiseMode, CursorWarpMode, MenuBarMode, MouseResizeMode, OuterGap,
    DEFAULT_MOUSE_RESIZE_INTERVAL_MS,
};

/// Application configuration settings.
/// Grouped separately from window/display state for clarity.
#[derive(Debug, Clone)]
pub struct Config {
    pub exec_path: String,
    pub cursor_warp: CursorWarpMode,
    pub auto_raise_mode: AutoRaiseMode,
    pub auto_raise_delay_ms: u64,
    pub mouse_resize_mode: MouseResizeMode,
    /// Minimum time between live retiles while a window edge is being dragged.
    pub mouse_resize_interval_ms: u64,
    pub menu_bar: MenuBarMode,
    pub outer_gap: OuterGap,
    pub init_completed: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            exec_path: String::new(),
            cursor_warp: CursorWarpMode::default(),
            auto_raise_mode: AutoRaiseMode::default(),
            auto_raise_delay_ms: 0,
            mouse_resize_mode: MouseResizeMode::default(),
            mouse_resize_interval_ms: DEFAULT_MOUSE_RESIZE_INTERVAL_MS,
            menu_bar: MenuBarMode::default(),
            outer_gap: OuterGap::default(),
            init_completed: false,
        }
    }
}

impl Config {
    pub fn new() -> Self {
        Self::default()
    }
}
