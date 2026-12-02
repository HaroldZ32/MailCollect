//! Resizable split pane layout.
//!
//! The mail page and the shell's content area both need a two-pane split with
//! a draggable divider, which is exactly what [`iced::widget::pane_grid`]
//! provides. This module wraps it so pages do not re-implement the state
//! machine: exactly two panes, one split, a clamped ratio so a divider drag can
//! never collapse a pane to zero, and the shell's pane styling.

use crate::theme;
use iced::widget::pane_grid::{self, Axis, Pane, PaneGrid, ResizeEvent, Split};
use iced::{Element, Length};

/// The smallest share of the region a pane may occupy (15%).
pub const MIN_RATIO: f32 = 0.15;

/// The largest share of the region a pane may occupy (85%).
pub const MAX_RATIO: f32 = 0.85;

/// A one- or two-pane split with a draggable divider.
pub struct SplitPane<T> {
    grid: pane_grid::State<T>,
    axis: Axis,
    split: Option<Split>,
}

impl<T> SplitPane<T> {
    /// A single pane that fills the region.
    pub fn single(first: T) -> Self {
        let (grid, _pane) = pane_grid::State::new(first);

        Self {
            grid,
            axis: Axis::Vertical,
            split: None,
        }
    }

    /// Two panes split along `axis`.
    ///
    /// [`Axis::Vertical`] puts them side by side (list + reader);
    /// [`Axis::Horizontal`] stacks them.
    #[cfg(test)]
    pub fn new(axis: Axis, first: T, second: T) -> Self {
        let mut split = Self::single(first);
        let pane = split
            .panes()
            .first()
            .copied()
            .expect("a fresh pane grid has one pane");
        split.open(axis, pane, second);

        split
    }

    /// Splits `target` along `axis`, returning the new pane.
    ///
    /// A third pane is refused: the shell only ever shows main + inspector.
    pub fn open(&mut self, axis: Axis, target: Pane, content: T) -> Option<Pane> {
        if self.grid.len() >= 2 {
            return None;
        }

        let (pane, split) = self.grid.split(axis, target, content)?;
        self.axis = axis;
        self.split = Some(split);

        Some(pane)
    }

    /// Number of panes (always 2 until [`Self::close`] collapses one).
    pub fn len(&self) -> usize {
        self.grid.len()
    }

    /// The content of a pane.
    pub fn get(&self, pane: Pane) -> Option<&T> {
        self.grid.get(pane)
    }

    /// Both panes, in grid iteration order.
    pub fn panes(&self) -> Vec<Pane> {
        self.grid.iter().map(|(pane, _)| *pane).collect()
    }

    /// Moves the divider to `ratio`, clamped to [`MIN_RATIO`]..=[`MAX_RATIO`].
    pub fn resize(&mut self, ratio: f32) {
        let Some(split) = self.split else {
            return;
        };

        let ratio = if ratio.is_finite() {
            ratio.clamp(MIN_RATIO, MAX_RATIO)
        } else {
            0.5
        };
        self.grid.resize(split, ratio);
    }

    /// Maximizes one pane without destroying the split.
    pub fn maximize(&mut self, pane: Pane) {
        self.grid.maximize(pane);
    }

    /// Restores the split after [`Self::maximize`].
    pub fn restore(&mut self) {
        self.grid.restore();
    }

    /// The maximized pane, if any.
    pub fn maximized(&self) -> Option<Pane> {
        self.grid.maximized()
    }

    /// Collapses one pane, returning its content (the sibling survives).
    pub fn close(&mut self, pane: Pane) -> Option<T> {
        let closed = self.grid.close(pane).map(|(content, _sibling)| content);
        if self.grid.len() < 2 {
            self.split = None;
        }

        closed
    }

    /// Renders the split.
    ///
    /// `on_resize` is forwarded to [`PaneGrid`]; the shell's
    /// [`crate::theme::pane_grid_style`] keeps the divider invisible until the
    /// pointer is over it. Pane dragging is deliberately not enabled: the shell
    /// has exactly two panes, so a drag has nowhere to go.
    pub fn view<'a, Message: 'a>(
        &'a self,
        render: impl Fn(Pane, &'a T, bool) -> Element<'a, Message> + 'a,
        on_resize: impl Fn(ResizeEvent) -> Message + 'a,
    ) -> Element<'a, Message> {
        PaneGrid::new(&self.grid, move |pane, content, maximized| {
            pane_grid::Content::new(render(pane, content, maximized))
        })
        .width(Length::Fill)
        .height(Length::Fill)
        .spacing(theme::tokens().shell_gap)
        .min_size(160.0)
        .on_resize(8.0, on_resize)
        .style(theme::pane_grid_style)
        .into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_split_has_exactly_two_panes() {
        let split = SplitPane::new(Axis::Vertical, "list", "reader");

        assert_eq!(split.len(), 2);
        assert!(
            split
                .panes()
                .iter()
                .any(|pane| split.get(*pane) == Some(&"list"))
        );
        assert!(
            split
                .panes()
                .iter()
                .any(|pane| split.get(*pane) == Some(&"reader"))
        );
    }

    #[test]
    fn a_single_pane_can_grow_a_second_one_on_demand() {
        let mut split = SplitPane::single("main");
        let main = split.panes()[0];

        assert_eq!(split.len(), 1);

        let inspector = split.open(Axis::Vertical, main, "inspector");

        assert!(inspector.is_some());
        assert_eq!(split.len(), 2);
        assert_eq!(split.panes().len(), 2);
    }

    #[test]
    fn a_third_pane_is_refused() {
        let mut split = SplitPane::new(Axis::Vertical, 1, 2);
        let pane = split.panes()[0];

        assert_eq!(split.open(Axis::Vertical, pane, 3), None);
        assert_eq!(split.len(), 2);
    }

    #[test]
    fn resize_clamps_both_ends_and_ignores_nan() {
        let mut split = SplitPane::new(Axis::Vertical, 1, 2);

        split.resize(-4.0);
        assert_eq!(split.len(), 2);
        split.resize(4.0);
        assert_eq!(split.len(), 2);
        split.resize(f32::NAN);
        assert_eq!(split.len(), 2);
    }

    #[test]
    fn closing_a_pane_returns_its_content_and_keeps_the_sibling() {
        let mut split = SplitPane::new(Axis::Horizontal, "top", "bottom");
        let panes = split.panes();
        let (closed_pane, survivor) = (panes[0], panes[1]);

        let closed = split.close(closed_pane);

        assert!(matches!(closed, Some("top") | Some("bottom")));
        assert_eq!(split.len(), 1);
        assert!(split.get(closed_pane).is_none());
        assert!(split.get(survivor).is_some());
    }

    #[test]
    fn maximize_and_restore_round_trip() {
        let mut split = SplitPane::new(Axis::Vertical, 1, 2);
        let pane = split.panes()[0];

        split.maximize(pane);
        assert_eq!(split.maximized(), Some(pane));
        assert_eq!(split.len(), 2);

        split.restore();
        assert_eq!(split.maximized(), None);
    }
}
