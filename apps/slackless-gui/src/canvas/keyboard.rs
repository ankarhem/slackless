//! Pure keyboard focus region & block navigation state machine for Canvases
//! (`F-COLLAB-194`, `F-COLLAB-195`, `F-COLLAB-196`).

use crate::canvas::model::{CanvasBlock, CanvasDoc, CanvasEmbedKind, MediaKind};

/// Keyboard focus regions cycled with `F6` / `Shift+F6` (`F-COLLAB-194`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CanvasFocusRegion {
    #[default]
    Header,
    Outline,
    Document,
    Comments,
}

/// Per-canvas keyboard focus & section-menu state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CanvasKeyboardState {
    pub region: CanvasFocusRegion,
    pub focused_block: Option<usize>,
    pub section_menu_block: Option<usize>,
}

/// Action triggered by pressing `Enter` or `Space` on a focused canvas block (`F-COLLAB-195`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CanvasActivation {
    ToggleChecklist {
        block_ix: usize,
        item_ix: usize,
    },
    OpenMedia {
        block_ix: usize,
        kind: MediaKind,
        url: String,
    },
    OpenDocEmbed {
        block_ix: usize,
        kind: CanvasEmbedKind,
        file_id: String,
        url: String,
    },
    OpenProfile {
        block_ix: usize,
        user_id: String,
    },
}

/// Cycle keyboard focus forward (`F6`) or backward (`Shift+F6`) across currently visible regions
/// (`F-COLLAB-194`).
pub fn cycle_region(
    current: CanvasFocusRegion,
    forward: bool,
    has_outline: bool,
    comments_open: bool,
) -> CanvasFocusRegion {
    let mut regions = Vec::with_capacity(4);
    regions.push(CanvasFocusRegion::Header);
    if has_outline {
        regions.push(CanvasFocusRegion::Outline);
    }
    regions.push(CanvasFocusRegion::Document);
    if comments_open {
        regions.push(CanvasFocusRegion::Comments);
    }

    let pos = regions.iter().position(|r| *r == current).unwrap_or(0);
    let len = regions.len();
    let next = if forward {
        (pos + 1) % len
    } else {
        (pos + len - 1) % len
    };
    regions[next]
}

/// Move `focused_block` by `delta` (`-1` for Up, `+1` for Down) within `0..block_count`
/// (`F-COLLAB-194`).
#[cfg(test)]
pub fn step_block(current: Option<usize>, delta: isize, block_count: usize) -> Option<usize> {
    if block_count == 0 {
        return None;
    }
    match current {
        None => {
            if delta >= 0 {
                Some(0)
            } else {
                Some(block_count - 1)
            }
        }
        Some(ix) => {
            let clamped = (ix as isize + delta).clamp(0, (block_count - 1) as isize);
            Some(clamped as usize)
        }
    }
}

/// Compute the keyboard activation action for the focused block (`Enter` / `Space`, `F-COLLAB-195`).
pub fn activate_focused_block(
    doc: &CanvasDoc,
    focused_block: Option<usize>,
) -> Option<CanvasActivation> {
    let block_ix = focused_block?;
    let block = doc.blocks.get(block_ix)?;
    match block {
        CanvasBlock::Checklist(items) if !items.is_empty() => {
            // Toggle the first unchecked item, or item 0 if all are checked.
            let item_ix = items.iter().position(|(done, _)| !*done).unwrap_or(0);
            Some(CanvasActivation::ToggleChecklist { block_ix, item_ix })
        }
        CanvasBlock::MediaEmbed { kind, url, .. } => Some(CanvasActivation::OpenMedia {
            block_ix,
            kind: *kind,
            url: url.clone(),
        }),
        CanvasBlock::DocEmbed {
            kind, file_id, url, ..
        } => Some(CanvasActivation::OpenDocEmbed {
            block_ix,
            kind: *kind,
            file_id: file_id.clone(),
            url: url.clone(),
        }),
        CanvasBlock::ProfileCard { user_id, .. } => Some(CanvasActivation::OpenProfile {
            block_ix,
            user_id: user_id.clone(),
        }),
        _ => None,
    }
}

/// Clamp `current` to a visible block index: keeps `current` if it is still visible,
/// otherwise resets to the first visible block (or `None` when no blocks match the filter).
pub(crate) fn clamp_visible_block(
    current: Option<usize>,
    visible_indices: &[usize],
) -> Option<usize> {
    if let Some(ix) = current
        && visible_indices.contains(&ix)
    {
        return Some(ix);
    }
    visible_indices.first().copied()
}

/// Move `focused_block` by `delta` (`-1` for Up, `+1` for Down) strictly across `visible_indices`
/// (`F-COLLAB-194`). If `current` is `None` or currently filtered out, selects the first visible
/// block for downward movement or the last visible block for upward movement.
pub(crate) fn step_visible_block(
    current: Option<usize>,
    delta: isize,
    visible_indices: &[usize],
) -> Option<usize> {
    if visible_indices.is_empty() {
        return None;
    }
    match current.and_then(|cur| visible_indices.iter().position(|&ix| ix == cur)) {
        None => {
            if delta >= 0 {
                visible_indices.first().copied()
            } else {
                visible_indices.last().copied()
            }
        }
        Some(pos) => {
            let next_pos = (pos as isize + delta).clamp(0, (visible_indices.len() - 1) as isize);
            visible_indices.get(next_pos as usize).copied()
        }
    }
}

/// Toggle the inline Section Actions menu strictly for a visible block (`Cmd+Shift+.` / `.`,
/// `F-COLLAB-196`). Resets focus to the first visible block if the previously focused block is
/// hidden, and closes the menu when no blocks are visible.
pub(crate) fn toggle_section_actions_visible(
    state: &mut CanvasKeyboardState,
    visible_indices: &[usize],
) -> Option<usize> {
    let Some(target) = clamp_visible_block(state.focused_block, visible_indices) else {
        state.focused_block = None;
        state.section_menu_block = None;
        return None;
    };
    state.region = CanvasFocusRegion::Document;
    state.focused_block = Some(target);
    if state.section_menu_block == Some(target) {
        state.section_menu_block = None;
    } else {
        state.section_menu_block = Some(target);
    }
    state.section_menu_block
}

/// Toggle the inline Section Actions menu for the focused block (`Cmd+Shift+.` / `.`, `F-COLLAB-196`).
/// Returns the block index whose menu is now open, or `None` if closed.
#[cfg(test)]
pub fn toggle_section_actions_shortcut(
    state: &mut CanvasKeyboardState,
    block_count: usize,
) -> Option<usize> {
    if block_count == 0 {
        state.section_menu_block = None;
        return None;
    }
    let target = state
        .focused_block
        .map(|ix| ix.min(block_count - 1))
        .unwrap_or(0);
    state.region = CanvasFocusRegion::Document;
    state.focused_block = Some(target);
    if state.section_menu_block == Some(target) {
        state.section_menu_block = None;
    } else {
        state.section_menu_block = Some(target);
    }
    state.section_menu_block
}

#[cfg(test)]
mod visible_navigation_tests {
    use super::*;

    #[test]
    fn step_visible_block_navigates_only_filtered_indices_and_clamps_hidden_focus() {
        let visible = [2, 5, 9];
        assert_eq!(step_visible_block(None, 1, &visible), Some(2));
        assert_eq!(step_visible_block(None, -1, &visible), Some(9));
        assert_eq!(step_visible_block(Some(2), 1, &visible), Some(5));
        assert_eq!(step_visible_block(Some(5), 1, &visible), Some(9));
        assert_eq!(step_visible_block(Some(9), 1, &visible), Some(9));
        assert_eq!(step_visible_block(Some(9), -1, &visible), Some(5));
        assert_eq!(step_visible_block(Some(2), -1, &visible), Some(2));

        // Previously focused block filtered out -> resets cleanly to visible range.
        assert_eq!(step_visible_block(Some(4), 1, &visible), Some(2));
        assert_eq!(step_visible_block(Some(4), -1, &visible), Some(9));
        assert_eq!(step_visible_block(Some(2), 1, &[]), None);
    }

    #[test]
    fn toggle_section_actions_visible_skips_hidden_blocks_and_handles_empty_filter() {
        let mut kb = CanvasKeyboardState {
            region: CanvasFocusRegion::Document,
            focused_block: Some(1), // hidden
            section_menu_block: Some(1),
        };
        assert_eq!(toggle_section_actions_visible(&mut kb, &[3, 6]), Some(3));
        assert_eq!(kb.focused_block, Some(3));
        assert_eq!(kb.section_menu_block, Some(3));

        // Pressing again closes menu on block 3.
        assert_eq!(toggle_section_actions_visible(&mut kb, &[3, 6]), None);
        assert_eq!(kb.section_menu_block, None);

        // Empty filter clears focus and section menu.
        kb.section_menu_block = Some(3);
        assert_eq!(toggle_section_actions_visible(&mut kb, &[]), None);
        assert_eq!(kb.focused_block, None);
        assert_eq!(kb.section_menu_block, None);
    }
}
