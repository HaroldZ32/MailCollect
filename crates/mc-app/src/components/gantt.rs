//! Self-drawn Gantt chart for the timeline page (AC-M1-17).
//!
//! The reference implementation handed this job to `dhtmlx-gantt`; AC-M1-17
//! asks for a *self-drawn* chart, so this module owns the geometry and the
//! interaction math, and the page owns the drawing:
//!
//! * [`entries`] turns the task list into drawable rows using the reference's
//!   rules — only confirmed tasks owned by me with a resolved time are drawn;
//!   `windowStart..windowEnd` is a window bar, a lone `windowStart` gets the
//!   reference's two-hour fallback, and a lone `dueAt` becomes a "due" bar that
//!   starts one day before the deadline.
//! * [`links`] derives dependency arrows from the thread: consecutive tasks of
//!   the same thread are linked when the later one starts after the earlier one
//!   ends, exactly like the reference's `buildLinks`.
//! * [`Layout`] fits the time span to the available width for a zoom level and
//!   maps time ⇄ pixels.
//! * [`hit_test`] + [`reschedule`] implement the two drag gestures: dragging
//!   the body moves the task, dragging the right edge changes its duration.
//!   Both round to a quarter of an hour and never leave a bar shorter than one
//!   hour.
//! * [`patch`] is the `PATCH /api/tasks/:id` body for a dragged entry: a due
//!   task writes `dueAt` and clears the window, a window task writes
//!   `windowStart`/`windowEnd` and clears `dueAt` (reference parity).
//!
//! Everything here is pure, so the drag math is unit-tested without a window:
//! see the tests at the bottom, including a 100-task layout/hit-test pass.

use std::ops::Range;

use iced::widget::canvas::{self, Path, Stroke, Text};
use iced::widget::{column, container, text};
use iced::{Element, Length, Pixels, Point, Rectangle, Size, Vector, mouse};
use jiff::{SignedDuration, Timestamp};
use mc_shared::api::UpdateTaskInput;
use mc_shared::domain::{Task, TaskOwner, TaskStatus};
use viewport::Painter as Frame;

use crate::theme;

mod viewport;

/// Height of one task row in logical pixels.
pub const ROW_HEIGHT: f32 = 44.0;

/// Height of the date scale above the rows.
pub const HEADER_HEIGHT: f32 = 34.0;

/// Width of the label column (title, start and end).
pub const LABEL_WIDTH: f32 = 330.0;

/// Height of a bar inside its row.
pub const BAR_HEIGHT: f32 = 22.0;

/// Padding between the bar and the label column.
pub const BAR_INSET: f32 = 8.0;

/// The reference's fallback length for a task that only has a start.
pub const FALLBACK_WINDOW: SignedDuration = SignedDuration::from_hours(2);

/// How far before the deadline a due-only bar starts (reference parity).
pub const DUE_LEAD: SignedDuration = SignedDuration::from_hours(24);

/// Drag granularity in minutes.
pub const STEP_MINUTES: i64 = 15;

/// A resize may never leave a bar shorter than this.
pub const MIN_DURATION: SignedDuration = SignedDuration::from_hours(1);

/// Width of the right-edge resize zone inside a bar.
pub const RESIZE_GRAB: f32 = 8.0;

/// Resolution of the timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Zoom {
    /// Day granularity: a tight window around the tasks.
    Day,
    /// Week granularity.
    Week,
    /// Month granularity.
    Month,
}

impl Zoom {
    /// Every level, in toolbar order.
    pub const ALL: [Self; 3] = [Self::Day, Self::Week, Self::Month];

    /// The CJK toolbar label.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Day => "日",
            Self::Week => "周",
            Self::Month => "月",
        }
    }

    /// Empty time kept on either side of the task span, per level.
    #[must_use]
    pub const fn padding(self) -> SignedDuration {
        match self {
            Self::Day => SignedDuration::from_hours(12),
            Self::Week => SignedDuration::from_hours(3 * 24),
            Self::Month => SignedDuration::from_hours(10 * 24),
        }
    }

    /// The grid spacing in hours, per level.
    #[must_use]
    pub const fn tick_hours(self) -> i64 {
        match self {
            Self::Day => 6,
            Self::Week => 24,
            Self::Month => 24 * 7,
        }
    }
}

/// One task that can be drawn as a bar.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    /// Task id (`PATCH /api/tasks/:id`).
    pub task_id: String,
    /// Bar label.
    pub title: String,
    /// Bar start.
    pub start: Timestamp,
    /// Bar end.
    pub end: Timestamp,
    /// The deadline to pin on the bar, when the task has one.
    pub due_at: Option<Timestamp>,
    /// True when the bar is only a deadline (start is derived, not stored).
    pub due_only: bool,
    /// Thread used to derive dependency arrows.
    pub thread_id: Option<String>,
    /// False for a candidate bar (drawn as an outline).
    pub confirmed: bool,
}

impl Entry {
    /// The duration of the bar. The canvas draws the bounds directly; the
    /// geometry and page tests use this to assert the derived durations.
    #[cfg(test)]
    #[must_use]
    pub fn duration(&self) -> SignedDuration {
        self.end - self.start
    }
}

/// A dependency arrow between two drawn rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Link {
    /// Index of the predecessor entry.
    pub from: usize,
    /// Index of the successor entry.
    pub to: usize,
}

/// Parses an RFC 3339 stamp, keeping the UTC instant.
#[must_use]
pub fn parse_stamp(stamp: &str) -> Option<Timestamp> {
    mc_shared::time::parse_instant(stamp).ok()
}

/// Formats an instant the way the reference grid does (`MM-DD HH:MM`).
#[must_use]
pub fn format_stamp(at: Timestamp) -> String {
    at.strftime("%m-%d %H:%M").to_string()
}

/// Builds the drawable rows for `tasks`.
///
/// Only tasks owned by me with a resolved time are drawn; `include_candidates`
/// keeps candidate rows (drawn as outlines) so the timeline can show what is
/// awaiting confirmation.
#[must_use]
pub fn entries(tasks: &[Task], include_candidates: bool) -> Vec<Entry> {
    let mut rows: Vec<Entry> = tasks
        .iter()
        .filter(|task| task.status == TaskStatus::Confirmed || include_candidates)
        .filter(|task| task.status != TaskStatus::Dismissed && task.status != TaskStatus::Done)
        .filter(|task| task.owner != TaskOwner::Other)
        .filter_map(entry_for)
        .collect();

    rows.sort_by(|left, right| {
        left.start
            .cmp(&right.start)
            .then_with(|| left.end.cmp(&right.end))
            .then_with(|| left.task_id.cmp(&right.task_id))
    });

    rows
}

fn entry_for(task: &Task) -> Option<Entry> {
    let time = task.time.as_ref()?;

    let window_start = time.window_start.as_deref().and_then(parse_stamp);
    let window_end = time.window_end.as_deref().and_then(parse_stamp);
    let due_at = time.due_at.as_deref().and_then(parse_stamp);

    let (start, end, due_only) = match (window_start, window_end) {
        (Some(start), Some(end)) if end > start => (start, end, false),
        (Some(start), None) => (start, start.checked_add(FALLBACK_WINDOW).ok()?, false),
        (_, _) => {
            let due = due_at?;
            (due.checked_sub(DUE_LEAD).ok()?, due, true)
        }
    };

    Some(Entry {
        task_id: task.id.clone(),
        title: task.title.clone(),
        start,
        end,
        due_at,
        due_only,
        thread_id: task.thread_id.clone(),
        confirmed: task.status == TaskStatus::Confirmed,
    })
}

/// Derives dependency arrows from the thread grouping.
///
/// Consecutive tasks of one thread are linked when the successor starts at or
/// after the predecessor ends; overlapping work is not chained.
#[must_use]
pub fn links(entries: &[Entry]) -> Vec<Link> {
    let mut by_thread: Vec<(&str, Vec<usize>)> = Vec::new();

    for (index, entry) in entries.iter().enumerate() {
        let Some(thread) = entry.thread_id.as_deref() else {
            continue;
        };

        match by_thread.iter_mut().find(|(key, _)| *key == thread) {
            Some((_, indexes)) => indexes.push(index),
            None => by_thread.push((thread, vec![index])),
        }
    }

    let mut links = Vec::new();
    for (_, mut indexes) in by_thread {
        indexes.sort_by_key(|index| (entries[*index].start, entries[*index].end));

        for pair in indexes.windows(2) {
            let [previous, next] = [pair[0], pair[1]];
            if entries[next].start >= entries[previous].end {
                links.push(Link {
                    from: previous,
                    to: next,
                });
            }
        }
    }

    links
}

/// The time⇄pixel mapping of one drawing of the chart.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Layout {
    /// Left edge of the drawing area (after the label column).
    pub left: f32,
    /// Right edge of the drawing area.
    pub right: f32,
    /// Earliest visible instant.
    pub origin: Timestamp,
    /// Latest visible instant.
    pub horizon: Timestamp,
    /// Vertical position of the first row.
    pub top: f32,
    /// Rows drawn.
    pub rows: usize,
    /// Row height.
    pub row_height: f32,
}

impl Layout {
    /// Fits `entries` into a chart of `width` pixels at `zoom`.
    #[must_use]
    pub fn fit(entries: &[Entry], zoom: Zoom, width: f32) -> Self {
        let left = LABEL_WIDTH + BAR_INSET;
        let right = (width - BAR_INSET).max(left + 1.0);

        let (origin, horizon) = match (entries.first(), entries.last()) {
            (Some(_), Some(_)) => {
                let start = entries
                    .iter()
                    .map(|entry| entry.start)
                    .min()
                    .unwrap_or_else(Timestamp::now);
                let end = entries.iter().map(|entry| entry.end).max().unwrap_or(start);
                (
                    start.checked_sub(zoom.padding()).unwrap_or(Timestamp::MIN),
                    end.checked_add(zoom.padding()).unwrap_or(Timestamp::MAX),
                )
            }
            _ => {
                let now = Timestamp::now();
                (now - zoom.padding(), now + zoom.padding())
            }
        };

        Self {
            left,
            right,
            origin,
            horizon: horizon.max(
                origin
                    .checked_add(SignedDuration::from_hours(1))
                    .unwrap_or(Timestamp::MAX),
            ),
            top: HEADER_HEIGHT,
            rows: entries.len(),
            row_height: ROW_HEIGHT,
        }
    }

    /// Total height needed by the chart.
    #[must_use]
    pub fn height(&self) -> f32 {
        self.top + self.rows as f32 * self.row_height
    }

    /// Width of the drawing area.
    #[must_use]
    pub fn span(&self) -> f32 {
        (self.right - self.left).max(1.0)
    }

    /// Pixels per hour.
    #[must_use]
    pub fn px_per_hour(&self) -> f32 {
        let hours = (self.horizon - self.origin).as_secs() as f32 / 3600.0;
        self.span() / hours.max(0.001)
    }

    /// The x coordinate of `at`, clamped to the drawing area.
    #[must_use]
    pub fn x(&self, at: Timestamp) -> f32 {
        let hours = (at - self.origin).as_secs() as f32 / 3600.0;
        (self.left + hours * self.px_per_hour()).clamp(self.left, self.right)
    }

    /// The instant at `x`. The drag math never needs the inverse mapping, so
    /// this stays with the geometry tests that pin the x⇄time round trip.
    #[cfg(test)]
    #[must_use]
    pub fn time_at(&self, x: f32) -> Timestamp {
        let hours = (x - self.left) / self.px_per_hour().max(0.001);
        self.origin + SignedDuration::from_secs((hours * 3600.0).round() as i64)
    }

    /// The bounds of one row (label column included).
    #[must_use]
    pub fn row_bounds(&self, index: usize) -> Rectangle {
        Rectangle {
            x: 0.0,
            y: self.top + index as f32 * self.row_height,
            width: self.right + BAR_INSET,
            height: self.row_height,
        }
    }

    fn visible_rows(&self, visible: Rectangle) -> Range<usize> {
        let first = ((visible.y - self.top) / self.row_height).floor().max(0.0) as usize;
        let end = ((visible.y + visible.height - self.top) / self.row_height)
            .ceil()
            .max(0.0) as usize;
        first.min(self.rows)..end.min(self.rows)
    }

    /// The bounds of the bar of `entry` at `index`.
    #[must_use]
    pub fn bar_bounds(&self, index: usize, entry: &Entry) -> Rectangle {
        let row = self.row_bounds(index);
        let start = self.x(entry.start);
        let end = self.x(entry.end).max(start + 2.0);

        Rectangle {
            x: start,
            y: row.y + (self.row_height - BAR_HEIGHT) / 2.0,
            width: end - start,
            height: BAR_HEIGHT,
        }
    }

    /// The x coordinate of a deadline pin.
    #[must_use]
    pub fn due_x(&self, entry: &Entry) -> Option<f32> {
        entry.due_at.map(|due| self.x(due))
    }

    /// The grid ticks (instant + x) across the drawing area.
    #[must_use]
    pub fn ticks(&self, zoom: Zoom) -> Vec<(Timestamp, f32)> {
        let step = SignedDuration::from_hours(zoom.tick_hours().max(1));
        let mut at = self.origin;
        let mut ticks = Vec::new();

        while at <= self.horizon && ticks.len() < 512 {
            ticks.push((at, self.x(at)));
            let Ok(next) = at.checked_add(step) else {
                break;
            };
            at = next;
        }

        ticks
    }
}

/// Which part of a bar a pointer is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edge {
    /// Body: dragging moves the task.
    Body,
    /// Right edge: dragging changes the duration.
    End,
}

/// A bar under the pointer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hit {
    /// Index into the entry list.
    pub index: usize,
    /// Which gesture the pointer starts.
    pub edge: Edge,
}

/// Finds the bar under `point`, if any.
#[must_use]
pub fn hit_test(entries: &[Entry], layout: &Layout, point: Point) -> Option<Hit> {
    if point.y < layout.top {
        return None;
    }

    let index = ((point.y - layout.top) / layout.row_height).floor() as usize;
    let entry = entries.get(index)?;
    let bar = layout.bar_bounds(index, entry);

    let inside = point.y >= bar.y
        && point.y <= bar.y + bar.height
        && point.x >= bar.x - RESIZE_GRAB
        && point.x <= bar.x + bar.width + RESIZE_GRAB;

    if !inside {
        return None;
    }

    // A bar narrower than three grab zones has no room for a resize handle, so
    // the whole bar stays a move handle instead of being all handle.
    let grab = if bar.width > RESIZE_GRAB * 1.5 {
        RESIZE_GRAB
    } else {
        0.0
    };

    let edge = if grab > 0.0 && point.x >= bar.x + bar.width - grab {
        Edge::End
    } else {
        Edge::Body
    };

    Some(Hit { index, edge })
}

/// Rounds `at` down to the whole minute and then to the nearest step.
#[must_use]
pub fn round_to_step(at: Timestamp) -> Timestamp {
    let total_minutes = at.as_nanosecond().div_euclid(60_000_000_000);
    let Ok(minutes_since_epoch) = i64::try_from(total_minutes) else {
        return at;
    };
    let seconds = minutes_since_epoch * 60;
    let minutes = seconds.div_euclid(60).rem_euclid(60);
    let rounded = ((minutes + STEP_MINUTES / 2) / STEP_MINUTES) * STEP_MINUTES;
    Timestamp::from_second(seconds + (rounded - minutes) * 60).unwrap_or(at)
}

/// Applies a horizontal drag of `delta_hours` to `entry`.
///
/// Returns the new `(start, end)`; a body drag shifts both, an edge drag moves
/// the end only and never below [`MIN_DURATION`].
#[must_use]
pub fn reschedule(entry: &Entry, edge: Edge, delta_hours: f32) -> (Timestamp, Timestamp) {
    let steps = (delta_hours * 60.0 / STEP_MINUTES as f32).round() as i64;
    let Some(delta) = SignedDuration::try_from_mins(steps.saturating_mul(STEP_MINUTES)) else {
        return (entry.start, entry.end);
    };
    let (Ok(shifted_end), Ok(shifted_start)) = (
        entry.end.checked_add(delta),
        entry.start.checked_add(if edge == Edge::Body {
            delta
        } else {
            SignedDuration::ZERO
        }),
    ) else {
        return (entry.start, entry.end);
    };

    match edge {
        Edge::Body => {
            let start = round_to_step(shifted_start);
            let end = round_to_step(shifted_end);
            (
                start,
                end.max(start.checked_add(MIN_DURATION).unwrap_or(Timestamp::MAX)),
            )
        }
        Edge::End => {
            let start = round_to_step(entry.start);
            let end = round_to_step(shifted_end);
            (
                start,
                end.max(start.checked_add(MIN_DURATION).unwrap_or(Timestamp::MAX)),
            )
        }
    }
}

/// The `PATCH` body a nudge gesture on `task_id` produces.
///
/// `None` when the row is not drawable any more (the list changed under the
/// press). The nudge buttons and the drag gestures share this path.
#[cfg(test)]
#[must_use]
pub fn nudge_patch(
    entries: &[Entry],
    task_id: &str,
    edge: Edge,
    minutes: i64,
) -> Option<UpdateTaskInput> {
    let entry = entries.iter().find(|entry| entry.task_id == task_id)?;
    let (start, end) = reschedule(entry, edge, minutes as f32 / 60.0);
    Some(patch(entry, start, end))
}

/// The `PATCH /api/tasks/:id` body for a dragged entry.
#[must_use]
pub fn patch(entry: &Entry, start: Timestamp, end: Timestamp) -> UpdateTaskInput {
    let stamp = |at: Timestamp| format!("{at:.0}");

    if entry.due_only {
        UpdateTaskInput {
            due_at: Some(Some(stamp(end))),
            window_start: Some(None),
            window_end: Some(None),
            ..UpdateTaskInput::default()
        }
    } else {
        UpdateTaskInput {
            due_at: Some(None),
            window_start: Some(Some(stamp(start))),
            window_end: Some(Some(stamp(end))),
            ..UpdateTaskInput::default()
        }
    }
}

/* --------------------------------- drawing --------------------------------- */

/// What a chart interaction publishes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Interaction {
    /// A bar was clicked; the page shows its nudge controls.
    Select {
        /// The clicked task.
        task_id: String,
    },
    /// The user nudged a bar by `minutes`.
    ///
    /// `edge` selects the gesture: [`Edge::Body`] moves the task,
    /// [`Edge::End`] changes its duration. This is the keyboard-free form of
    /// the two drags the AC names, so the same [`reschedule`] math runs.
    Nudge {
        /// Task to move.
        task_id: String,
        /// Which gesture.
        edge: Edge,
        /// Signed offset in minutes (a multiple of [`STEP_MINUTES`]).
        minutes: i64,
    },
    /// A canvas drag finished and the bar should move to `start..end`.
    ///
    /// The program computes the snapped pair with [`reschedule`], so a drag
    /// and a nudge share one rounding and one one-hour floor; the page turns
    /// it into the same [`patch`] body a nudge produces.
    Reschedule {
        /// Task to move.
        task_id: String,
        /// Snapped start.
        start: Timestamp,
        /// Snapped end.
        end: Timestamp,
    },
}

/// The drag in flight: which bar, which gesture, and the snapped preview.
#[derive(Debug, Clone)]
struct Drag {
    task_id: String,
    edge: Edge,
    press_x: f32,
    px_per_hour: f32,
    original: (Timestamp, Timestamp),
    /// Snapped `(start, end)` under the current pointer.
    preview: (Timestamp, Timestamp),
}

/// The canvas state: the drag in flight, if any.
#[derive(Debug, Default)]
pub struct ChartState {
    /// `Some` while a bar is being dragged.
    drag: Option<Drag>,
    pointer: Option<Point>,
}

/// The self-drawn Gantt program (AC-M1-17).
///
/// [`Canvas`] hands it the real widget bounds, so the layout is recomputed from
/// the live width instead of a `responsive` guess. Everything the chart draws
/// (header, grid, rows, bars, due pins, dependency arrows, today line) and
/// every gesture (press on the body/right edge, move, release) lives here.
pub struct Chart<'a, Message> {
    entries: &'a [Entry],
    zoom: Zoom,
    today: Timestamp,
    links: Vec<Link>,
    viewport: Option<iced::widget::scrollable::Viewport>,
    on_reschedule: Box<dyn Fn(Interaction) -> Message + 'a>,
}

impl<'a, Message> Chart<'a, Message> {
    /// Builds the program; every interaction is sent through `on_reschedule`.
    pub fn new(
        entries: &'a [Entry],
        zoom: Zoom,
        today: Timestamp,
        on_reschedule: impl Fn(Interaction) -> Message + 'a,
    ) -> Self {
        Self {
            entries,
            zoom,
            today,
            links: links(entries),
            viewport: None,
            on_reschedule: Box::new(on_reschedule),
        }
    }

    /// The time⇄pixel mapping for these bounds.
    fn layout(&self, bounds: Rectangle) -> Layout {
        Layout::fit(self.entries, self.zoom, bounds.width)
    }

    fn pressed_point(
        &self,
        state: &ChartState,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Option<Point> {
        let Some(pointer) = state.pointer else {
            return cursor.position_in(bounds);
        };
        let translated = if let Some(viewport) = self.viewport {
            if !viewport.bounds().contains(pointer) {
                return None;
            }
            let offset = viewport.absolute_offset();
            pointer + Vector::new(offset.x, offset.y)
        } else {
            cursor.position()?;
            pointer
        };
        bounds
            .contains(translated)
            .then(|| Point::new(translated.x - bounds.x, translated.y - bounds.y))
    }

    fn dragged_entry(&self, drag: &Drag) -> Option<&Entry> {
        self.entries.iter().find(|entry| {
            entry.task_id == drag.task_id && (entry.start, entry.end) == drag.original
        })
    }

    fn draw_background(
        &self,
        frame: &mut Frame,
        layout: &Layout,
        visible: Rectangle,
        rows: Range<usize>,
    ) {
        frame.fill_rectangle(
            Point::new(0.0, visible.y),
            visible.size(),
            theme::tokens().surface_sunken,
        );
        frame.fill_rectangle(
            Point::new(0.0, visible.y),
            Size::new(LABEL_WIDTH, visible.height),
            theme::tokens().surface,
        );
        if visible.y < HEADER_HEIGHT {
            frame.fill_rectangle(
                Point::ORIGIN,
                Size::new(visible.width, HEADER_HEIGHT),
                theme::tokens().accent_soft,
            );
        }
        for index in rows {
            if index % 2 == 1 {
                let row = layout.row_bounds(index);
                frame.fill_rectangle(
                    Point::new(0.0, row.y),
                    Size::new(frame.size().width, row.height),
                    theme::tokens().surface_sunken,
                );
            }
        }
    }

    fn draw_ticks(&self, frame: &mut Frame, layout: &Layout, visible: Rectangle) {
        for (at, x) in layout.ticks(self.zoom) {
            if visible.y < HEADER_HEIGHT {
                frame.fill_text(Text {
                    content: at.strftime("%m-%d %H:%M").to_string(),
                    position: Point::new(x + 4.0, 9.0),
                    color: theme::tokens().text_faint,
                    size: Pixels::from(10),
                    max_width: (visible.width - x - 4.0).min(80.0),
                    ..Text::default()
                });
            }
        }
        if visible.y < HEADER_HEIGHT {
            frame.fill_rectangle(
                Point::new(0.0, HEADER_HEIGHT - 1.0),
                Size::new(visible.width, 1.0),
                theme::tokens().divider,
            );
        }
    }

    fn draw_rows(&self, frame: &mut Frame, layout: &Layout, rows: Range<usize>) {
        for index in rows {
            let Some(entry) = self.entries.get(index) else {
                break;
            };
            let row = layout.row_bounds(index);
            frame.fill_text(Text {
                content: truncate_title(&entry.title),
                position: Point::new(12.0, row.y + 7.0),
                color: theme::tokens().text,
                size: Pixels::from(12),
                max_width: LABEL_WIDTH - 20.0,
                ..Text::default()
            });
            let span = if entry.due_only {
                format!("—  → {}", format_stamp(entry.end))
            } else {
                format!(
                    "{} → {}",
                    format_stamp(entry.start),
                    format_stamp(entry.end)
                )
            };
            frame.fill_text(Text {
                content: span,
                position: Point::new(12.0, row.y + 24.0),
                color: theme::tokens().text_faint,
                size: Pixels::from(10),
                max_width: LABEL_WIDTH - 20.0,
                ..Text::default()
            });
            frame.fill_rectangle(
                Point::new(0.0, row.y + row.height - 1.0),
                Size::new(frame.size().width, 1.0),
                theme::tokens().divider,
            );
        }
    }

    fn draw_links(&self, frame: &mut Frame, layout: &Layout, rows: Range<usize>) {
        for link in self.links.iter().filter(|link| {
            link.from.min(link.to) < rows.end && link.from.max(link.to) >= rows.start
        }) {
            let (Some(from), Some(to)) = (self.entries.get(link.from), self.entries.get(link.to))
            else {
                continue;
            };
            let from_bar = layout.bar_bounds(link.from, from);
            let to_bar = layout.bar_bounds(link.to, to);
            let start = Point::new(
                from_bar.x + from_bar.width,
                from_bar.y + from_bar.height / 2.0,
            );
            let end = Point::new(to_bar.x, to_bar.y + to_bar.height / 2.0);
            let elbow = (start.x + end.x) / 2.0;

            let path = Path::new(|builder| {
                builder.move_to(start);
                builder.line_to(Point::new(elbow, start.y));
                builder.line_to(Point::new(elbow, end.y));
                builder.line_to(end);
            });
            frame.stroke(
                &path,
                Stroke::default()
                    .with_color(theme::tokens().iris)
                    .with_width(1.5),
            );

            // A small filled head so the direction is readable at a glance.
            let head = Path::new(|builder| {
                builder.move_to(end);
                builder.line_to(Point::new(end.x - 6.0, end.y - 4.0));
                builder.line_to(Point::new(end.x - 6.0, end.y + 4.0));
                builder.close();
            });
            frame.fill(&head, theme::tokens().iris);
        }
    }

    fn draw_bars(
        &self,
        frame: &mut Frame,
        layout: &Layout,
        state: &ChartState,
        rows: Range<usize>,
    ) {
        for index in rows {
            let Some(entry) = self.entries.get(index) else {
                break;
            };
            let mut bar = layout.bar_bounds(index, entry);
            let mut fill = if entry.due_only {
                theme::tokens().warning
            } else if entry.confirmed {
                theme::tokens().accent
            } else {
                theme::tokens().iris
            };

            // While dragging, the bar itself follows the pointer (the snapped
            // preview), so the gesture is visible before the release.
            if let Some(drag) = state.drag.as_ref().filter(|drag| {
                drag.task_id == entry.task_id && drag.original == (entry.start, entry.end)
            }) {
                let start = layout.x(drag.preview.0);
                let end = layout.x(drag.preview.1).max(start + 2.0);
                bar.x = start;
                bar.width = end - start;
                fill = theme::tokens().accent_strong;
            }

            let mut border = iced::Border::default().rounded(6.0);
            if !entry.confirmed {
                border = border.color(theme::tokens().accent_strong).width(1.5);
            }
            frame.draw_quad(bar, fill, border);

            if bar.width > 40.0 {
                frame.fill_text(Text {
                    content: truncate_title(&entry.title),
                    position: Point::new(bar.x + 6.0, bar.y + 4.0),
                    color: theme::tokens().text_inverse,
                    size: Pixels::from(10),
                    max_width: bar.width - 12.0,
                    ..Text::default()
                });
            }

            // The resize grip makes the right-edge gesture discoverable.
            if bar.width > RESIZE_GRAB * 2.0 {
                frame.fill_rectangle(
                    Point::new(bar.x + bar.width - 4.0, bar.y + 5.0),
                    Size::new(2.0, bar.height - 10.0),
                    theme::tokens().text_inverse,
                );
            }

            // The due marker: a pin on the deadline the bar is measured from.
            if let Some(due_x) = layout.due_x(entry) {
                let pin = Path::new(|builder| {
                    builder.move_to(Point::new(due_x, bar.y - 7.0));
                    builder.line_to(Point::new(due_x - 5.0, bar.y));
                    builder.line_to(Point::new(due_x + 5.0, bar.y));
                    builder.close();
                });
                frame.fill(&pin, theme::tokens().danger);
            }
        }
    }

    fn draw_today(&self, frame: &mut Frame, layout: &Layout, visible: Rectangle) {
        if self.today < layout.origin || self.today > layout.horizon {
            return;
        }
        let x = layout.x(self.today);
        let top = visible.y.max(HEADER_HEIGHT);
        let bottom = (visible.y + visible.height).min(layout.height());
        if bottom > top {
            frame.fill_rectangle(
                Point::new(x - 0.75, top),
                Size::new(1.5, bottom - top),
                theme::tokens().today,
            );
        }
        if visible.y < HEADER_HEIGHT {
            frame.fill_text(Text {
                content: format!("今天 {}", self.today.strftime("%m-%d")),
                position: Point::new((x + 4.0).min(visible.width - 70.0), 4.0),
                color: theme::tokens().today,
                size: Pixels::from(10),
                ..Text::default()
            });
        }
    }
}

impl<Message> Chart<'_, Message> {
    fn update(
        &self,
        state: &mut ChartState,
        event: &canvas::Event,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Option<canvas::Action<Message>> {
        match event {
            canvas::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                let point = self.pressed_point(state, bounds, cursor)?;
                let layout = self.layout(bounds);
                let hit = hit_test(self.entries, &layout, point)?;
                let entry = self.entries.get(hit.index)?;
                let original = (entry.start, entry.end);
                state.drag = Some(Drag {
                    task_id: entry.task_id.clone(),
                    edge: hit.edge,
                    press_x: state
                        .pointer
                        .map_or(point.x + bounds.x, |pointer| pointer.x),
                    px_per_hour: layout.px_per_hour().max(0.001),
                    original,
                    preview: original,
                });
                Some(canvas::Action::capture())
            }
            canvas::Event::Mouse(mouse::Event::CursorMoved { position }) => {
                // Iced supplies the latest cursor to the whole event batch.
                state.pointer = Some(*position);
                let drag = state.drag.as_mut()?;
                let entry = self.dragged_entry(drag)?;
                let delta_hours = (position.x - drag.press_x) / drag.px_per_hour;
                drag.preview = reschedule(entry, drag.edge, delta_hours);
                Some(canvas::Action::request_redraw().and_capture())
            }
            canvas::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) => {
                let drag = state.drag.take()?;
                let entry = self.dragged_entry(&drag)?;
                let (start, end) = drag.preview;
                let interaction = if start == entry.start && end == entry.end {
                    Interaction::Select {
                        task_id: entry.task_id.clone(),
                    }
                } else {
                    Interaction::Reschedule {
                        task_id: entry.task_id.clone(),
                        start,
                        end,
                    }
                };
                Some(canvas::Action::publish((self.on_reschedule)(interaction)).and_capture())
            }
            canvas::Event::Mouse(mouse::Event::CursorLeft) => {
                state.drag = None;
                state.pointer = None;
                Some(canvas::Action::request_redraw())
            }
            _ => None,
        }
    }

    fn draw_visible(
        &self,
        state: &ChartState,
        frame: &mut Frame<'_>,
        bounds: Rectangle,
        visible: Rectangle,
    ) {
        let layout = self.layout(bounds);
        let rows = layout.visible_rows(visible);
        self.draw_background(frame, &layout, visible, rows.clone());
        frame.draw_scale(&layout, self.zoom);
        self.draw_ticks(frame, &layout, visible);
        self.draw_rows(frame, &layout, rows.clone());
        self.draw_links(frame, &layout, rows.clone());
        frame.foreground(|frame| {
            self.draw_bars(frame, &layout, state, rows);
            self.draw_today(frame, &layout, visible);
        });
    }

    fn mouse_interaction(
        &self,
        state: &ChartState,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> mouse::Interaction {
        if state.drag.is_some() {
            return mouse::Interaction::Grabbing;
        }
        let Some(point) = cursor.position_in(bounds) else {
            return mouse::Interaction::default();
        };
        let layout = self.layout(bounds);
        match hit_test(self.entries, &layout, point) {
            Some(Hit {
                edge: Edge::End, ..
            }) => mouse::Interaction::ResizingHorizontally,
            Some(Hit {
                edge: Edge::Body, ..
            }) => mouse::Interaction::Grab,
            None => mouse::Interaction::default(),
        }
    }
}

/// Renders the chart for `zoom` as a real canvas (AC-M1-17).
///
/// The canvas receives the live widget bounds, so the layout follows the
/// scrolled width without a `responsive` pass; the page sizes a scrollable
/// around the fixed row height.
pub fn chart<'a, Message: Clone + 'a>(
    entries: &'a [Entry],
    zoom: Zoom,
    today: Timestamp,
    viewport: Option<iced::widget::scrollable::Viewport>,
    on_reschedule: impl Fn(Interaction) -> Message + 'a,
) -> Element<'a, Message> {
    if entries.is_empty() {
        return container(
            column![
                text("线").size(30).color(theme::tokens().accent),
                text("还没有可以排期的待办").size(15),
                text("确认带时间的待办后，它们会按开始与结束时间铺在这里。")
                    .size(12)
                    .color(theme::tokens().text_muted),
            ]
            .spacing(8)
            .align_x(iced::Center),
        )
        .width(Length::Fill)
        .padding(28)
        .center_x(Length::Fill)
        .center_y(Length::Fill)
        .style(theme::card_style)
        .into();
    }

    let height = HEADER_HEIGHT + entries.len() as f32 * ROW_HEIGHT + 12.0;
    let mut program = Chart::new(entries, zoom, today, on_reschedule);
    program.viewport = viewport;
    Element::new(viewport::ChartCanvas { program, height })
}

fn truncate_title(title: &str) -> String {
    if title.chars().count() <= 14 {
        return title.to_owned();
    }

    let mut cut: String = title.chars().take(14).collect();
    cut.push('…');
    cut
}

#[cfg(test)]
mod tests {
    use super::*;
    use mc_shared::domain::{BroadcastKind, TaskKind, TaskTime};

    fn task(id: &str, status: TaskStatus, time: Option<TaskTime>) -> Task {
        Task {
            id: id.to_owned(),
            user_id: "u1".to_owned(),
            title: format!("任务 {id}"),
            detail: None,
            owner: TaskOwner::Me,
            owner_name: None,
            kind: TaskKind::Window,
            status,
            origin: BroadcastKind::Personal,
            confidence: 0.9,
            evidence_quote: "请周三前给出预算".to_owned(),
            source_email_id: "e1".to_owned(),
            thread_id: None,
            time,
            created_at: "2026-11-01T00:00:00Z".to_owned(),
            updated_at: "2026-11-01T00:00:00Z".to_owned(),
        }
    }

    fn window_task(id: &str, start: &str, end: &str) -> Task {
        task(
            id,
            TaskStatus::Confirmed,
            Some(TaskTime {
                phrase: Some("周三到周五".to_owned()),
                due_at: None,
                window_start: Some(start.to_owned()),
                window_end: Some(end.to_owned()),
                timezone: "Asia/Shanghai".to_owned(),
                confidence: 0.8,
            }),
        )
    }

    fn due_task(id: &str, due: &str) -> Task {
        task(
            id,
            TaskStatus::Confirmed,
            Some(TaskTime {
                phrase: Some("周五下班前".to_owned()),
                due_at: Some(due.to_owned()),
                window_start: None,
                window_end: None,
                timezone: "Asia/Shanghai".to_owned(),
                confidence: 0.7,
            }),
        )
    }

    fn candidate_window(id: &str, start: &str, end: &str) -> Task {
        let mut task = window_task(id, start, end);
        task.status = TaskStatus::Candidate;
        task
    }

    #[test]
    fn only_confirmed_tasks_owned_by_me_are_drawn() {
        let tasks = vec![
            window_task("a", "2026-11-02T01:00:00Z", "2026-11-02T05:00:00Z"),
            task("b", TaskStatus::Candidate, None),
            task("c", TaskStatus::Dismissed, None),
            task("d", TaskStatus::Done, None),
            task("e", TaskStatus::Confirmed, None),
        ];

        let rows = entries(&tasks, false);

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].task_id, "a");
        assert!(rows[0].confirmed);
    }

    #[test]
    fn candidates_are_optional_and_drawn_as_outlines() {
        let tasks = vec![
            window_task("a", "2026-11-02T01:00:00Z", "2026-11-02T05:00:00Z"),
            candidate_window("b", "2026-11-03T01:00:00Z", "2026-11-03T03:00:00Z"),
        ];

        let rows = entries(&tasks, true);

        assert_eq!(rows.len(), 2);
        assert!(rows.iter().any(|row| row.task_id == "b" && !row.confirmed));
    }

    #[test]
    fn a_due_only_task_gets_the_day_lead_and_a_pin() {
        let rows = entries(&[due_task("a", "2026-11-06T10:00:00Z")], false);

        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert!(row.due_only);
        assert_eq!(row.start, parse_stamp("2026-11-05T10:00:00Z").unwrap());
        assert_eq!(row.due_at, parse_stamp("2026-11-06T10:00:00Z"));
        assert_eq!(row.duration(), DUE_LEAD);
    }

    #[test]
    fn a_lone_window_start_gets_the_two_hour_fallback() {
        let tasks = vec![task(
            "a",
            TaskStatus::Confirmed,
            Some(TaskTime {
                phrase: Some("周三".to_owned()),
                due_at: None,
                window_start: Some("2026-11-04T01:00:00Z".to_owned()),
                window_end: None,
                timezone: "Asia/Shanghai".to_owned(),
                confidence: 0.6,
            }),
        )];

        let rows = entries(&tasks, false);

        assert_eq!(rows.len(), 1);
        assert!(!rows[0].due_only);
        assert_eq!(rows[0].duration(), FALLBACK_WINDOW);
    }

    #[test]
    fn tasks_without_a_time_are_not_drawable() {
        let tasks = vec![task("a", TaskStatus::Confirmed, None)];
        assert!(entries(&tasks, true).is_empty());
    }

    #[test]
    fn links_chain_threaded_tasks_only_when_they_do_not_overlap() {
        let mut first = window_task("a", "2026-11-02T01:00:00Z", "2026-11-02T03:00:00Z");
        first.thread_id = Some("t1".to_owned());
        let mut second = window_task("b", "2026-11-02T04:00:00Z", "2026-11-02T06:00:00Z");
        second.thread_id = Some("t1".to_owned());
        let mut overlapping = window_task("c", "2026-11-02T01:00:00Z", "2026-11-02T04:00:00Z");
        overlapping.thread_id = Some("t2".to_owned());
        let mut other = window_task("d", "2026-11-02T02:00:00Z", "2026-11-02T03:00:00Z");
        other.thread_id = Some("t2".to_owned());

        let rows = entries(&[first, second, overlapping, other], false);
        let chain = links(&rows);

        assert_eq!(chain.len(), 1);
        assert_eq!(rows[chain[0].from].task_id, "a");
        assert_eq!(rows[chain[0].to].task_id, "b");
    }

    #[test]
    fn layout_maps_time_to_pixels_and_back() {
        let rows = entries(
            &[window_task(
                "a",
                "2026-11-02T01:00:00Z",
                "2026-11-02T05:00:00Z",
            )],
            false,
        );
        let layout = Layout::fit(&rows, Zoom::Week, 1200.0);

        let at = parse_stamp("2026-11-02T03:00:00Z").unwrap();
        let x = layout.x(at);

        assert!(x > layout.left && x < layout.right);
        assert_eq!(layout.x(layout.origin), layout.left);
        assert!((layout.time_at(x) - at).as_mins().abs() <= 1);
        assert!(layout.px_per_hour() > 0.0);
    }

    #[test]
    fn zoom_changes_the_resolution() {
        let rows = entries(
            &[window_task(
                "a",
                "2026-11-02T01:00:00Z",
                "2026-11-02T05:00:00Z",
            )],
            false,
        );

        let day = Layout::fit(&rows, Zoom::Day, 1200.0);
        let month = Layout::fit(&rows, Zoom::Month, 1200.0);

        assert!(day.px_per_hour() > month.px_per_hour());
        assert_eq!(Zoom::Day.tick_hours(), 6);
        assert_eq!(Zoom::Month.tick_hours(), 168);
    }

    #[test]
    fn hit_test_distinguishes_body_edge_header_and_outside() {
        let rows = entries(
            &[window_task(
                "a",
                "2026-11-02T01:00:00Z",
                "2026-11-02T05:00:00Z",
            )],
            false,
        );
        let layout = Layout::fit(&rows, Zoom::Week, 1200.0);
        let bar = layout.bar_bounds(0, &rows[0]);

        let body = hit_test(
            &rows,
            &layout,
            Point::new(bar.x + bar.width / 2.0, bar.y + bar.height / 2.0),
        );
        assert_eq!(
            body,
            Some(Hit {
                index: 0,
                edge: Edge::Body
            })
        );

        let edge = hit_test(
            &rows,
            &layout,
            Point::new(bar.x + bar.width - 2.0, bar.y + bar.height / 2.0),
        );
        assert_eq!(
            edge,
            Some(Hit {
                index: 0,
                edge: Edge::End
            })
        );

        assert_eq!(hit_test(&rows, &layout, Point::new(bar.x, 2.0)), None);
        assert_eq!(
            hit_test(&rows, &layout, Point::new(layout.left - 40.0, bar.y)),
            None
        );
    }

    #[test]
    fn a_body_drag_shifts_both_ends_on_quarter_hours() {
        let rows = entries(
            &[window_task(
                "a",
                "2026-11-02T01:00:00Z",
                "2026-11-02T05:00:00Z",
            )],
            false,
        );
        let layout = Layout::fit(&rows, Zoom::Week, 1200.0);

        let delta_hours = 30.0 / layout.px_per_hour();
        let (start, end) = reschedule(&rows[0], Edge::Body, delta_hours);

        assert_eq!(end - start, rows[0].duration());
        assert_eq!(jiff::tz::TimeZone::UTC.to_datetime(start).minute() % 15, 0);
        assert_eq!(jiff::tz::TimeZone::UTC.to_datetime(end).minute() % 15, 0);
        assert!(start > rows[0].start);
    }

    #[test]
    fn an_edge_drag_changes_the_duration_and_respects_the_minimum() {
        let rows = entries(
            &[window_task(
                "a",
                "2026-11-02T01:00:00Z",
                "2026-11-02T05:00:00Z",
            )],
            false,
        );

        let (start, end) = reschedule(&rows[0], Edge::End, 1.0);
        assert_eq!(start, round_to_step(rows[0].start));
        assert!(end > rows[0].end);

        let (_start, collapsed) = reschedule(&rows[0], Edge::End, -1000.0);
        assert!(collapsed - start >= MIN_DURATION);
    }

    #[test]
    fn the_patch_follows_the_due_vs_window_rule() {
        let due = entries(&[due_task("a", "2026-11-06T10:00:00Z")], false).remove(0);
        let when = parse_stamp("2026-11-06T15:00:00Z").unwrap();
        let body = patch(&due, when - DUE_LEAD, when);

        assert_eq!(body.due_at, Some(Some("2026-11-06T15:00:00Z".to_owned())));
        assert_eq!(body.window_start, Some(None));
        assert_eq!(body.window_end, Some(None));

        let window = entries(
            &[window_task(
                "b",
                "2026-11-02T01:00:00Z",
                "2026-11-02T05:00:00Z",
            )],
            false,
        )
        .remove(0);
        let body = patch(&window, when, when + SignedDuration::from_hours(2));

        assert_eq!(body.due_at, Some(None));
        assert_eq!(
            body.window_start,
            Some(Some("2026-11-06T15:00:00Z".to_owned()))
        );
        assert_eq!(
            body.window_end,
            Some(Some("2026-11-06T17:00:00Z".to_owned()))
        );
    }

    #[test]
    fn a_nudge_produces_the_same_patch_as_a_drag() {
        let rows = entries(
            &[window_task(
                "a",
                "2026-11-12T01:00:00Z",
                "2026-11-12T05:00:00Z",
            )],
            false,
        );

        let body = nudge_patch(&rows, "a", Edge::Body, 30).expect("a patch");

        assert_eq!(
            body.window_start,
            Some(Some("2026-11-12T01:30:00Z".to_owned()))
        );
        assert_eq!(
            body.window_end,
            Some(Some("2026-11-12T05:30:00Z".to_owned()))
        );
        assert_eq!(body.due_at, Some(None));
        assert_eq!(nudge_patch(&rows, "missing", Edge::Body, 30), None);
    }

    #[test]
    fn a_due_only_nudge_moves_its_deadline_only() {
        let rows = entries(&[due_task("a", "2026-11-13T10:00:00Z")], false);

        let body = nudge_patch(&rows, "a", Edge::End, 60).expect("a patch");

        assert_eq!(body.due_at, Some(Some("2026-11-13T11:00:00Z".to_owned())));
        assert_eq!(body.window_start, Some(None));
        assert_eq!(body.window_end, Some(None));
    }

    #[test]
    fn a_hundred_tasks_layout_and_hit_test_cleanly() {
        let tasks: Vec<Task> = (0..100)
            .map(|index| {
                let start = format!("2026-11-{:02}T{:02}:00:00Z", 2 + index / 24, index % 24);
                let end = format!("2026-11-{:02}T{:02}:00:00Z", 2 + index / 24, index % 24 + 1);
                window_task(&format!("t{index:03}"), &start, &end)
            })
            .collect();

        let rows = entries(&tasks, false);
        assert_eq!(rows.len(), 100);

        let layout = Layout::fit(&rows, Zoom::Week, 1200.0);
        assert_eq!(layout.rows, 100);
        assert_eq!(layout.height(), HEADER_HEIGHT + 100.0 * ROW_HEIGHT);

        for (index, row) in rows.iter().enumerate() {
            let bar = layout.bar_bounds(index, row);
            let hit = hit_test(
                &rows,
                &layout,
                Point::new(bar.x + 4.0, bar.y + bar.height / 2.0),
            );
            assert_eq!(
                hit,
                Some(Hit {
                    index,
                    edge: Edge::Body
                }),
                "row {index} must hit itself"
            );
        }
    }

    #[test]
    fn visible_rows_keep_full_scroll_coordinates_at_a_thousand_tasks() {
        let layout = Layout {
            rows: 1_000,
            ..Layout::fit(&[], Zoom::Week, 1_200.0)
        };
        let viewport = |y, height| Rectangle {
            x: 0.0,
            y,
            width: 1_200.0,
            height,
        };
        assert_eq!(layout.visible_rows(viewport(0.0, HEADER_HEIGHT)), 0..0);
        assert_eq!(
            layout.visible_rows(viewport(0.0, HEADER_HEIGHT + ROW_HEIGHT)),
            0..1
        );
        assert_eq!(
            layout.visible_rows(viewport(
                HEADER_HEIGHT + 900.0 * ROW_HEIGHT + 5.0,
                ROW_HEIGHT
            )),
            900..902
        );
        assert_eq!(
            layout.visible_rows(viewport(HEADER_HEIGHT + 999.0 * ROW_HEIGHT, 800.0)),
            999..1000
        );
        assert_eq!(
            layout.visible_rows(viewport(layout.height(), 12.0)),
            1000..1000
        );
    }

    fn chart_program(rows: &[Entry]) -> Chart<'_, Interaction> {
        Chart::new(
            rows,
            Zoom::Week,
            parse_stamp("2026-11-02T03:00:00Z").expect("today"),
            |interaction| interaction,
        )
    }

    fn program_bounds() -> Rectangle {
        Rectangle::new(Point::ORIGIN, Size::new(1200.0, 400.0))
    }

    fn press_at(
        program: &Chart<'_, Interaction>,
        state: &mut ChartState,
        bounds: Rectangle,
        point: Point,
    ) {
        let event = canvas::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));
        let action = program.update(state, &event, bounds, mouse::Cursor::Available(point));
        assert!(action.is_some(), "a press on a bar must be captured");
    }

    fn move_to(
        program: &Chart<'_, Interaction>,
        state: &mut ChartState,
        bounds: Rectangle,
        point: Point,
    ) {
        let event = canvas::Event::Mouse(mouse::Event::CursorMoved { position: point });
        let action = program.update(state, &event, bounds, mouse::Cursor::Available(point));
        assert!(
            action.is_some(),
            "a move during a drag must request a redraw"
        );
    }

    fn release_at(
        program: &Chart<'_, Interaction>,
        state: &mut ChartState,
        bounds: Rectangle,
        point: Point,
    ) -> Option<Interaction> {
        let event = canvas::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left));
        let action = program.update(state, &event, bounds, mouse::Cursor::Available(point))?;
        let (message, _, _) = action.into_inner();
        message
    }

    #[test]
    fn canvas_body_drag_publishes_a_reschedule() {
        let rows = entries(
            &[window_task(
                "a",
                "2026-11-02T01:00:00Z",
                "2026-11-02T05:00:00Z",
            )],
            false,
        );
        let program = chart_program(&rows);
        let bounds = program_bounds();
        let layout = Layout::fit(&rows, Zoom::Week, bounds.width);
        let bar = layout.bar_bounds(0, &rows[0]);
        let press = Point::new(bar.x + bar.width / 2.0, bar.y + bar.height / 2.0);
        let moved = Point::new(press.x + layout.px_per_hour(), press.y);
        let mut state = ChartState::default();

        press_at(&program, &mut state, bounds, press);
        move_to(&program, &mut state, bounds, moved);
        let published = release_at(&program, &mut state, bounds, moved).expect("publishes");

        assert_eq!(
            published,
            Interaction::Reschedule {
                task_id: "a".to_owned(),
                start: parse_stamp("2026-11-02T02:00:00Z").expect("start"),
                end: parse_stamp("2026-11-02T06:00:00Z").expect("end"),
            }
        );
        assert!(state.drag.is_none(), "the drag ends on release");
    }

    #[test]
    fn batched_drag_uses_ordered_positions_and_survives_row_reordering() {
        let rows = entries(
            &[
                window_task("a", "2026-11-02T01:00:00Z", "2026-11-02T05:00:00Z"),
                window_task("b", "2026-11-02T07:00:00Z", "2026-11-02T11:00:00Z"),
            ],
            false,
        );
        let program = chart_program(&rows);
        let bounds = program_bounds();
        let layout = Layout::fit(&rows, Zoom::Week, bounds.width);
        let bar = layout.bar_bounds(0, &rows[0]);
        let press = Point::new(bar.x + bar.width / 2.0, bar.y + bar.height / 2.0);
        let moved = Point::new(press.x + layout.px_per_hour() * 8.0, press.y + ROW_HEIGHT);
        let mut state = ChartState::default();

        let _ = program.update(
            &mut state,
            &canvas::Event::Mouse(mouse::Event::CursorMoved { position: press }),
            bounds,
            mouse::Cursor::Available(moved),
        );
        press_at(&program, &mut state, bounds, moved);

        let reordered = [rows[1].clone(), rows[0].clone()];
        let program = chart_program(&reordered);
        move_to(&program, &mut state, bounds, moved);
        let published = release_at(&program, &mut state, bounds, moved).expect("publishes");
        assert_eq!(
            published,
            Interaction::Reschedule {
                task_id: "a".to_owned(),
                start: parse_stamp("2026-11-02T09:00:00Z").expect("start"),
                end: parse_stamp("2026-11-02T13:00:00Z").expect("end"),
            }
        );
    }

    #[test]
    fn canvas_edge_drag_changes_only_the_duration() {
        let rows = entries(
            &[window_task(
                "a",
                "2026-11-02T01:00:00Z",
                "2026-11-02T05:00:00Z",
            )],
            false,
        );
        let program = chart_program(&rows);
        let bounds = program_bounds();
        let layout = Layout::fit(&rows, Zoom::Week, bounds.width);
        let bar = layout.bar_bounds(0, &rows[0]);
        let press = Point::new(bar.x + bar.width - 2.0, bar.y + bar.height / 2.0);
        let moved = Point::new(press.x + layout.px_per_hour(), press.y);
        let mut state = ChartState::default();

        press_at(&program, &mut state, bounds, press);
        move_to(&program, &mut state, bounds, moved);
        let published = release_at(&program, &mut state, bounds, moved).expect("publishes");

        assert_eq!(
            published,
            Interaction::Reschedule {
                task_id: "a".to_owned(),
                start: parse_stamp("2026-11-02T01:00:00Z").expect("start"),
                end: parse_stamp("2026-11-02T06:00:00Z").expect("end"),
            }
        );
    }

    #[test]
    fn canvas_click_without_movement_selects_the_bar() {
        let rows = entries(
            &[window_task(
                "a",
                "2026-11-02T01:00:00Z",
                "2026-11-02T05:00:00Z",
            )],
            false,
        );
        let program = chart_program(&rows);
        let bounds = program_bounds();
        let layout = Layout::fit(&rows, Zoom::Week, bounds.width);
        let bar = layout.bar_bounds(0, &rows[0]);
        let press = Point::new(bar.x + bar.width / 2.0, bar.y + bar.height / 2.0);
        let mut state = ChartState::default();

        press_at(&program, &mut state, bounds, press);
        let published = release_at(&program, &mut state, bounds, press).expect("publishes");

        assert_eq!(
            published,
            Interaction::Select {
                task_id: "a".to_owned(),
            }
        );
    }

    #[test]
    fn ticks_cover_the_horizon_with_the_zoom_spacing() {
        let rows = entries(
            &[window_task(
                "a",
                "2026-11-02T01:00:00Z",
                "2026-11-02T05:00:00Z",
            )],
            false,
        );

        for zoom in Zoom::ALL {
            let layout = Layout::fit(&rows, zoom, 1200.0);
            let ticks = layout.ticks(zoom);

            assert!(ticks.len() >= 2, "{zoom:?} needs at least two ticks");
            assert!(ticks.windows(2).all(|pair| pair[1].0 > pair[0].0));
            assert_eq!(ticks[0].0, layout.origin);
        }
    }
}
