use std::io::{self, BufRead, Write};

use anyhow::Result;

use yashiki_ipc::layout::{LayoutMessage, LayoutResult, WindowGeometry};

struct LayoutState {
    main_count: u32,
    main_ratio: f64,
    inner_gap: u32,
    main_window_id: Option<u32>,
    focused_window_id: Option<u32>,
    /// Snapshot of the most recent layout, used to interpret `drag-edge`.
    last_layout: Option<LastLayout>,
}

/// What the most recent layout looked like, so a dragged window edge can be
/// mapped back onto the parameter that produced it.
#[derive(Debug, Clone, Default)]
struct LastLayout {
    width: u32,
    main_ids: Vec<u32>,
    stack_ids: Vec<u32>,
}

impl Default for LayoutState {
    fn default() -> Self {
        Self {
            main_count: 1,
            main_ratio: 0.5,
            inner_gap: 0,
            main_window_id: None,
            focused_window_id: None,
            last_layout: None,
        }
    }
}

fn main() -> Result<()> {
    let stdin = io::stdin();
    let mut stdout = io::stdout();
    let mut state = LayoutState::default();

    for line in stdin.lock().lines() {
        let line = line?;
        let msg: LayoutMessage = serde_json::from_str(&line)?;
        let result = handle_message(&mut state, msg);
        serde_json::to_writer(&mut stdout, &result)?;
        writeln!(stdout)?;
        stdout.flush()?;
    }

    Ok(())
}

fn handle_message(state: &mut LayoutState, msg: LayoutMessage) -> LayoutResult {
    match msg {
        LayoutMessage::Layout {
            width,
            height,
            windows,
        } => {
            let geometries = generate_layout(state, width, height, &windows);
            state.last_layout = Some(last_layout_from(state, width, &geometries));
            LayoutResult::Layout {
                windows: geometries,
            }
        }
        LayoutMessage::Command { cmd, args } => handle_command(state, &cmd, &args),
    }
}

fn handle_command(state: &mut LayoutState, cmd: &str, args: &[String]) -> LayoutResult {
    match cmd {
        "set-main-ratio" => {
            if let Some(ratio) = args.first().and_then(|s| s.parse::<f64>().ok()) {
                if (0.1..=0.9).contains(&ratio) {
                    state.main_ratio = ratio;
                    return LayoutResult::Ok;
                }
            }
            LayoutResult::Error {
                message: "invalid ratio (must be 0.1-0.9)".to_string(),
            }
        }
        "inc-main-ratio" => {
            let delta = args
                .first()
                .and_then(|s| s.parse::<f64>().ok())
                .unwrap_or(0.05);
            state.main_ratio = (state.main_ratio + delta).min(0.9);
            LayoutResult::Ok
        }
        "dec-main-ratio" => {
            let delta = args
                .first()
                .and_then(|s| s.parse::<f64>().ok())
                .unwrap_or(0.05);
            state.main_ratio = (state.main_ratio - delta).max(0.1);
            LayoutResult::Ok
        }
        "inc-main-count" => {
            state.main_count = state.main_count.saturating_add(1);
            LayoutResult::Ok
        }
        "dec-main-count" => {
            if state.main_count > 1 {
                state.main_count -= 1;
            }
            LayoutResult::Ok
        }
        "set-main-count" => {
            if let Some(count) = args.first().and_then(|s| s.parse::<u32>().ok()) {
                if count >= 1 {
                    state.main_count = count;
                    return LayoutResult::Ok;
                }
            }
            LayoutResult::Error {
                message: "invalid count (must be >= 1)".to_string(),
            }
        }
        "set-inner-gap" => {
            if let Some(gap) = args.first().and_then(|s| s.parse::<u32>().ok()) {
                state.inner_gap = gap;
                return LayoutResult::Ok;
            }
            LayoutResult::Error {
                message: "invalid gap value".to_string(),
            }
        }
        "inc-inner-gap" => {
            let delta = args
                .first()
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(1);
            state.inner_gap = state.inner_gap.saturating_add(delta);
            LayoutResult::Ok
        }
        "dec-inner-gap" => {
            let delta = args
                .first()
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(1);
            state.inner_gap = state.inner_gap.saturating_sub(delta);
            LayoutResult::Ok
        }
        "drag-edge" => drag_edge(state, args),
        "focus-changed" => {
            if let Some(id) = args.first().and_then(|s| s.parse::<u32>().ok()) {
                state.focused_window_id = Some(id);
                LayoutResult::Ok
            } else {
                LayoutResult::Error {
                    message: "usage: focus-changed <window_id>".to_string(),
                }
            }
        }
        "zoom" => {
            let id = args
                .first()
                .and_then(|s| s.parse::<u32>().ok())
                .or(state.focused_window_id);
            if let Some(id) = id {
                state.main_window_id = Some(id);
                LayoutResult::Ok
            } else {
                LayoutResult::Error {
                    message: "no window to zoom (use: zoom <window_id> or focus a window first)"
                        .to_string(),
                }
            }
        }
        _ => LayoutResult::Error {
            message: format!("unknown command: {}", cmd),
        },
    }
}

const MIN_RATIO: f64 = 0.1;
const MAX_RATIO: f64 = 0.9;

fn last_layout_from(state: &LayoutState, width: u32, geometries: &[WindowGeometry]) -> LastLayout {
    // generate_layout emits main windows first, then the stack.
    let main_count = (state.main_count as usize).min(geometries.len());
    LastLayout {
        width,
        main_ids: geometries[..main_count].iter().map(|g| g.id).collect(),
        stack_ids: geometries[main_count..].iter().map(|g| g.id).collect(),
    }
}

/// `drag-edge <window_id> <left|right|top|bottom> <position>`
///
/// The user dragged one edge of a window to `position` (in the same coordinate
/// space as layout results). Tatami only models the main/stack divider, so the
/// main windows' right edge and the stack windows' left edge move the ratio;
/// every other edge is rejected and snaps back on the next layout.
fn drag_edge(state: &mut LayoutState, args: &[String]) -> LayoutResult {
    let usage = || LayoutResult::Error {
        message: "usage: drag-edge <window_id> <left|right|top|bottom> <position>".to_string(),
    };
    let (Some(id), Some(edge), Some(position)) = (
        args.first().and_then(|s| s.parse::<u32>().ok()),
        args.get(1).map(String::as_str),
        args.get(2).and_then(|s| s.parse::<f64>().ok()),
    ) else {
        return usage();
    };
    let Some(last) = state.last_layout.as_ref() else {
        return LayoutResult::Error {
            message: "no layout yet".to_string(),
        };
    };
    if last.stack_ids.is_empty() {
        return LayoutResult::Error {
            message: "no main/stack divider with a single column".to_string(),
        };
    }

    let main_width = match edge {
        "right" if last.main_ids.contains(&id) => position,
        "left" if last.stack_ids.contains(&id) => position - state.inner_gap as f64,
        "left" | "right" | "top" | "bottom" => {
            return LayoutResult::Error {
                message: format!("{} edge of window {} is not adjustable", edge, id),
            }
        }
        _ => return usage(),
    };

    let available = last.width.saturating_sub(state.inner_gap);
    if available == 0 {
        return LayoutResult::Error {
            message: "layout area too small".to_string(),
        };
    }
    state.main_ratio = (main_width / available as f64).clamp(MIN_RATIO, MAX_RATIO);
    LayoutResult::Ok
}

fn generate_layout(
    state: &LayoutState,
    width: u32,
    height: u32,
    window_ids: &[u32],
) -> Vec<WindowGeometry> {
    if window_ids.is_empty() {
        return vec![];
    }

    // Reorder windows so main_window_id is first (if present)
    let window_ids: Vec<u32> = if let Some(main_id) = state.main_window_id {
        if window_ids.contains(&main_id) {
            let mut reordered = vec![main_id];
            reordered.extend(window_ids.iter().filter(|&&id| id != main_id));
            reordered
        } else {
            window_ids.to_vec()
        }
    } else {
        window_ids.to_vec()
    };

    let window_count = window_ids.len() as u32;
    let inner_gap = state.inner_gap;

    let main_count = state.main_count.min(window_count);
    let stack_count = window_count - main_count;

    // Calculate main/stack widths
    // Total: main_width + inner_gap + stack_width = width (when stack exists)
    let (main_width, stack_width) = if stack_count > 0 {
        let available_for_windows = width.saturating_sub(inner_gap);
        let mw = (available_for_windows as f64 * state.main_ratio) as u32;
        let sw = available_for_windows.saturating_sub(mw);
        (mw, sw)
    } else {
        (width, 0)
    };

    let mut windows = Vec::with_capacity(window_ids.len());

    // Main area - vertically stacked
    // Total: n * h + (n-1) * gap = height
    // h = (height - (n-1) * gap) / n
    let main_total_gaps = inner_gap.saturating_mul(main_count.saturating_sub(1));
    let main_window_height = height.saturating_sub(main_total_gaps) / main_count.max(1);

    for (i, &window_id) in window_ids.iter().enumerate().take(main_count as usize) {
        let y = i as u32 * (main_window_height + inner_gap);
        // Last window in main fills remaining space to handle rounding
        let h = if i == main_count as usize - 1 {
            height.saturating_sub(y)
        } else {
            main_window_height
        };
        windows.push(WindowGeometry {
            id: window_id,
            x: 0,
            y: y as i32,
            width: main_width,
            height: h,
        });
    }

    // Stack area - vertically stacked
    if stack_count > 0 {
        let stack_total_gaps = inner_gap.saturating_mul(stack_count.saturating_sub(1));
        let stack_window_height = height.saturating_sub(stack_total_gaps) / stack_count;
        let stack_x = main_width + inner_gap;

        for i in 0..stack_count as usize {
            let idx = main_count as usize + i;
            let y = i as u32 * (stack_window_height + inner_gap);
            // Last window fills remaining space to handle rounding
            let h = if i == stack_count as usize - 1 {
                height.saturating_sub(y)
            } else {
                stack_window_height
            };
            windows.push(WindowGeometry {
                id: window_ids[idx],
                x: stack_x as i32,
                y: y as i32,
                width: stack_width,
                height: h,
            });
        }
    }

    windows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(state: &mut LayoutState, width: u32, windows: &[u32]) -> Vec<WindowGeometry> {
        match handle_message(
            state,
            LayoutMessage::Layout {
                width,
                height: 1000,
                windows: windows.to_vec(),
            },
        ) {
            LayoutResult::Layout { windows } => windows,
            other => panic!("unexpected {:?}", other),
        }
    }

    fn drag(state: &mut LayoutState, id: u32, edge: &str, pos: f64) -> LayoutResult {
        handle_command(
            state,
            "drag-edge",
            &[id.to_string(), edge.to_string(), pos.to_string()],
        )
    }

    #[test]
    fn drag_main_right_edge_sets_ratio() {
        let mut state = LayoutState {
            inner_gap: 10,
            ..Default::default()
        };
        layout(&mut state, 1010, &[1, 2, 3]);
        assert!(matches!(
            drag(&mut state, 1, "right", 600.0),
            LayoutResult::Ok
        ));
        assert!((state.main_ratio - 0.6).abs() < 1e-9);
        let geoms = layout(&mut state, 1010, &[1, 2, 3]);
        assert_eq!(geoms[0].width, 600);
        assert_eq!(geoms[1].x, 610);
    }

    #[test]
    fn drag_stack_left_edge_accounts_for_gap() {
        let mut state = LayoutState {
            inner_gap: 10,
            ..Default::default()
        };
        layout(&mut state, 1010, &[1, 2]);
        assert!(matches!(
            drag(&mut state, 2, "left", 310.0),
            LayoutResult::Ok
        ));
        assert!((state.main_ratio - 0.3).abs() < 1e-9);
    }

    #[test]
    fn drag_clamps_ratio() {
        let mut state = LayoutState::default();
        layout(&mut state, 1000, &[1, 2]);
        drag(&mut state, 1, "right", 5.0);
        assert_eq!(state.main_ratio, MIN_RATIO);
        drag(&mut state, 1, "right", 2000.0);
        assert_eq!(state.main_ratio, MAX_RATIO);
    }

    #[test]
    fn drag_rejects_non_divider_edges() {
        let mut state = LayoutState::default();
        layout(&mut state, 1000, &[1, 2, 3]);
        for (id, edge) in [(1, "left"), (2, "right"), (2, "bottom"), (3, "top")] {
            assert!(
                matches!(
                    drag(&mut state, id, edge, 100.0),
                    LayoutResult::Error { .. }
                ),
                "{} {} should be rejected",
                id,
                edge
            );
        }
        assert_eq!(state.main_ratio, 0.5);
    }

    #[test]
    fn drag_rejects_single_column() {
        let mut state = LayoutState::default();
        layout(&mut state, 1000, &[1]);
        assert!(matches!(
            drag(&mut state, 1, "right", 600.0),
            LayoutResult::Error { .. }
        ));
    }

    #[test]
    fn drag_respects_zoomed_main_window() {
        let mut state = LayoutState::default();
        handle_command(&mut state, "zoom", &["3".to_string()]);
        layout(&mut state, 1000, &[1, 2, 3]);
        assert!(matches!(
            drag(&mut state, 3, "right", 700.0),
            LayoutResult::Ok
        ));
        assert!(matches!(
            drag(&mut state, 1, "right", 700.0),
            LayoutResult::Error { .. }
        ));
    }
}
