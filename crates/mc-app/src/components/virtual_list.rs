//! Virtualized list widget.
//!
//! AC-M1-19 and C8 require a 10k+ row list that never builds all rows: `iced`
//! has no stock virtualized list, so the windowing is self-drawn. The widget
//! keeps only the scroll offset ([`VirtualListState`]) and, for every frame,
//! renders the rows inside [`visible_range`] between two spacer heights that
//! preserve the full scroll extent. With a 24px row and a 600px viewport that
//! is ~26 rows constructed out of 10 000 — see the tests.
//!
//! Rows must have exactly [`VirtualList::row_height`]; the caller (the mail
//! page) is responsible for that, which is what makes the offset→index
//! arithmetic O(1) instead of O(n).

use crate::theme;
use iced::widget::{column, container, responsive, scrollable, space, text};
use iced::{Element, Length};

use std::ops::Range;
use std::rc::Rc;

/// The scroll state of one virtual list.
///
/// Only the absolute vertical offset is stored: the viewport height is read
/// from [`iced::widget::responsive`] at render time, so a window resize
/// re-windows without the caller doing anything.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct VirtualListState {
    offset: f32,
}

impl VirtualListState {
    /// A list scrolled to the top.
    pub fn new() -> Self {
        Self::default()
    }

    /// The current absolute vertical offset in pixels.
    pub fn offset(&self) -> f32 {
        self.offset
    }

    /// Stores a new absolute vertical offset, clamping negative values to 0.
    pub fn scroll_to(&mut self, absolute_offset_y: f32) {
        self.offset = if absolute_offset_y.is_finite() {
            absolute_offset_y.max(0.0)
        } else {
            0.0
        };
    }

    /// Returns to the top.
    pub fn reset(&mut self) {
        self.offset = 0.0;
    }
}

/// The half-open row window a viewport shows for a fixed row height.
///
/// `overscan` rows are rendered above and below the visible window so a fast
/// scroll does not show a blank band; the result is always clamped to `len`.
pub fn visible_range(
    offset: f32,
    viewport_height: f32,
    row_height: f32,
    len: usize,
    overscan: usize,
) -> Range<usize> {
    if len == 0 || !row_height.is_finite() || row_height <= 0.0 || !viewport_height.is_finite() {
        return 0..0;
    }

    let offset = if offset.is_finite() {
        offset.max(0.0)
    } else {
        0.0
    };
    let first = (offset / row_height).floor() as usize;
    let visible = ((viewport_height.max(row_height)) / row_height).ceil() as usize + 1;

    let start = first.saturating_sub(overscan).min(len);
    let end = first
        .saturating_add(visible)
        .saturating_add(overscan)
        .min(len);

    start..end
}

/// A self-drawn, windowed list over `items`.
pub struct VirtualList<'a, T, Message> {
    items: &'a [T],
    state: &'a VirtualListState,
    row_height: f32,
    overscan: usize,
    width: Length,
    height: Length,
    empty: Element<'a, Message>,
    render: Box<dyn Fn(usize, &'a T) -> Element<'a, Message> + 'a>,
    on_scroll: Option<Rc<dyn Fn(scrollable::Viewport) -> Message + 'a>>,
}

/// Builds a [`VirtualList`] over `items`.
///
/// `render` is called only for rows inside the window, with the row index and
/// the row itself.
pub fn virtual_list<'a, T, Message: 'a>(
    items: &'a [T],
    state: &'a VirtualListState,
    row_height: f32,
    render: impl Fn(usize, &'a T) -> Element<'a, Message> + 'a,
) -> VirtualList<'a, T, Message> {
    VirtualList {
        items,
        state,
        row_height,
        overscan: 4,
        width: Length::Fill,
        height: Length::Fill,
        empty: text("").into(),
        render: Box::new(render),
        on_scroll: None,
    }
}

impl<'a, T, Message: 'a> VirtualList<'a, T, Message> {
    /// Rows rendered above and below the visible window (default 4).
    #[cfg(test)]
    pub fn overscan(mut self, rows: usize) -> Self {
        self.overscan = rows;
        self
    }

    /// What to show when `items` is empty; the shell's contract requires a
    /// non-blank empty state, so the default is an empty text (see
    /// [`Self::empty`] callers for the real copy).
    pub fn empty(mut self, content: impl Into<Element<'a, Message>>) -> Self {
        self.empty = content.into();
        self
    }

    /// Reports the scroll viewport so the caller can store the new offset.
    pub fn on_scroll(mut self, f: impl Fn(scrollable::Viewport) -> Message + 'a) -> Self {
        self.on_scroll = Some(Rc::new(f));
        self
    }

    /// Renders the list.
    pub fn view(self) -> Element<'a, Message> {
        if self.items.is_empty() {
            return container(self.empty)
                .width(self.width)
                .height(self.height)
                .center_x(Length::Fill)
                .center_y(Length::Fill)
                .padding(theme::tokens().radii.card)
                .into();
        }

        let VirtualList {
            items,
            state,
            row_height,
            overscan,
            width,
            height,
            render,
            on_scroll,
            ..
        } = self;

        let make = move |size: iced::Size| -> Element<'a, Message> {
            let range = visible_range(state.offset, size.height, row_height, items.len(), overscan);
            let above = range.start as f32 * row_height;
            let below = (items.len() - range.end) as f32 * row_height;

            let mut body = column![].width(Length::Fill);
            if above > 0.0 {
                body = body.push(space::vertical().height(above));
            }
            for index in range {
                body = body.push(render(index, &items[index]));
            }
            if below > 0.0 {
                body = body.push(space::vertical().height(below));
            }

            let mut list = scrollable(body).width(width).height(height).direction(
                scrollable::Direction::Vertical(scrollable::Scrollbar::default()),
            );
            if let Some(on_scroll) = &on_scroll {
                let on_scroll = Rc::clone(on_scroll);
                list = list.on_scroll(move |viewport| on_scroll(viewport));
            }

            list.into()
        };

        responsive(make).width(width).height(height).into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_list_renders_nothing() {
        assert_eq!(visible_range(0.0, 600.0, 24.0, 0, 4), 0..0);
    }

    #[test]
    fn top_of_a_ten_thousand_row_list_builds_a_window_only() {
        let range = visible_range(0.0, 600.0, 24.0, 10_000, 4);

        assert_eq!(range.start, 0);
        assert_eq!(range.end, 30);
        assert!(range.len() <= 36, "built {} rows", range.len());
        assert!(range.end < 10_000);
    }

    #[test]
    fn middle_of_the_list_is_centred_on_the_offset() {
        let range = visible_range(24.0 * 1_000.0, 600.0, 24.0, 10_000, 4);

        assert_eq!(range.start, 996);
        assert_eq!(range.end, 1_030);
        assert!(range.len() <= 36, "built {} rows", range.len());
    }

    #[test]
    fn overscan_widens_the_window_by_exactly_that_many_rows() {
        let none = visible_range(24.0 * 500.0, 480.0, 24.0, 10_000, 0);
        let four = visible_range(24.0 * 500.0, 480.0, 24.0, 10_000, 4);

        assert_eq!(four.start, none.start - 4);
        assert_eq!(four.end, none.end + 4);
    }

    #[test]
    fn an_offset_past_the_end_clamps_instead_of_panicking() {
        let range = visible_range(1_000_000.0, 600.0, 24.0, 1_000, 4);
        assert!(range.start <= range.end);
        assert_eq!(range.end, 1_000);
    }

    #[test]
    fn a_zero_row_height_is_a_no_op() {
        assert_eq!(visible_range(0.0, 600.0, 0.0, 10, 4), 0..0);
    }

    #[test]
    fn scroll_to_clamps_negative_and_non_finite_offsets() {
        let mut state = VirtualListState::new();
        state.scroll_to(-12.0);
        assert_eq!(state.offset(), 0.0);
        state.scroll_to(f32::NAN);
        assert_eq!(state.offset(), 0.0);
        state.scroll_to(48.0);
        assert_eq!(state.offset(), 48.0);
        state.reset();
        assert_eq!(state.offset(), 0.0);
    }

    #[test]
    fn the_widget_builds_from_ten_thousand_rows() {
        let rows = vec![0u8; 10_000];
        let state = VirtualListState::new();
        let widget = virtual_list::<u8, ()>(&rows, &state, 24.0, |_, _| text("row").into())
            .overscan(6)
            .empty(text("空"));

        let _element = widget.view();
    }
}
