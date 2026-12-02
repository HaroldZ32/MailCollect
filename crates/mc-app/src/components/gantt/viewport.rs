//! Draw the visible interval supplied by iced's scrollable widget. Logical
//! chart coordinates and gesture state still span the entire scroll content.

use iced::advanced::graphics::geometry::Renderer as _;
use iced::advanced::text::{Renderer as _, Text as RendererText};
use iced::advanced::{
    Clipboard, Layout, Renderer as _, Shell, Widget, layout, renderer, widget::Tree, widget::tree,
};
use iced::widget::canvas::{Cache, Frame, Path, Stroke, Text};
use iced::{
    Border, Color, Event, Length, Point, Rectangle, Renderer, Size, Theme, Vector, event, mouse,
};
use std::cell::Cell;

use super::{Chart, ChartState, HEADER_HEIGHT, Layout as ChartLayout, Zoom};

pub(super) struct ChartCanvas<'a, Message> {
    pub(super) program: Chart<'a, Message>,
    pub(super) height: f32,
}

impl<Message> Widget<Message, Theme, Renderer> for ChartCanvas<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<WidgetState>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(WidgetState::default())
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Fixed(self.height))
    }

    fn layout(&mut self, _: &mut Tree, _: &Renderer, limits: &layout::Limits) -> layout::Node {
        layout::atomic(limits, Length::Fill, Length::Fixed(self.height))
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _: &Renderer,
        _: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        _: &Rectangle,
    ) {
        let state = &mut tree.state.downcast_mut::<WidgetState>().chart;
        if let Some(action) = self.program.update(state, event, layout.bounds(), cursor) {
            let (message, redraw, status) = action.into_inner();
            shell.request_redraw_at(redraw);
            if let Some(message) = message {
                shell.publish(message);
            }
            if status == event::Status::Captured {
                shell.capture_event();
            }
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _: &Rectangle,
        _: &Renderer,
    ) -> mouse::Interaction {
        self.program.mouse_interaction(
            &tree.state.downcast_ref::<WidgetState>().chart,
            layout.bounds(),
            cursor,
        )
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        _: &Theme,
        _: &renderer::Style,
        layout: Layout<'_>,
        _: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let bounds = layout.bounds();
        let Some(clip) = bounds.intersection(viewport) else {
            return;
        };
        if clip.height < 1.0 || clip.width < 1.0 {
            return;
        }
        // Chart width still determines the time scale. Only the vertical
        // drawing extent changes; the scrollable clips the horizontal edges.
        let visible = Rectangle {
            x: 0.0,
            y: clip.y - bounds.y,
            width: bounds.width,
            height: clip.height,
        };
        let state = tree.state.downcast_ref::<WidgetState>();
        renderer.with_translation(Vector::new(bounds.x, bounds.y), |renderer| {
            let mut painter = Painter {
                renderer,
                visible,
                paths: None,
                scale: &state.scale,
            };
            self.program
                .draw_visible(&state.chart, &mut painter, bounds, visible);
        });
    }
}

#[derive(Default)]
struct WidgetState {
    chart: ChartState,
    scale: ScaleCache,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct ScaleKey {
    viewport: Rectangle,
    layout: ChartLayout,
    zoom: Zoom,
}

#[derive(Default)]
struct ScaleCache {
    key: Cell<Option<ScaleKey>>,
    geometry: Cache,
}

pub(super) struct Painter<'a> {
    renderer: &'a mut Renderer,
    visible: Rectangle,
    paths: Option<Frame>,
    scale: &'a ScaleCache,
}

impl Painter<'_> {
    pub(super) fn draw_scale(&mut self, layout: &ChartLayout, zoom: Zoom) {
        let top = self.visible.y.max(HEADER_HEIGHT);
        let bottom = (self.visible.y + self.visible.height).min(layout.height());
        if bottom <= top {
            return;
        }
        let key = ScaleKey {
            viewport: self.visible,
            layout: *layout,
            zoom,
        };
        if self.scale.key.replace(Some(key)) != Some(key) {
            self.scale.geometry.clear();
        }
        let geometry = self
            .scale
            .geometry
            .draw(self.renderer, self.visible.size(), |frame| {
                let y = top - self.visible.y;
                let height = bottom - top;
                for (_, x) in layout.ticks(zoom) {
                    frame.fill_rectangle(
                        Point::new(x - 0.5, y),
                        Size::new(1.0, height),
                        crate::theme::TOKENS.divider,
                    );
                }
            });
        self.renderer
            .with_translation(Vector::new(0.0, self.visible.y), |renderer| {
                renderer.draw_geometry(geometry)
            });
    }

    pub(super) fn foreground(&mut self, draw: impl FnOnce(&mut Self)) {
        let has_links = self.paths.is_some();
        self.flush_paths();
        if has_links {
            self.renderer.start_layer(self.visible);
        }
        draw(self);
        self.flush_paths();
        if has_links {
            self.renderer.end_layer();
        }
    }

    fn flush_paths(&mut self) {
        if let Some(paths) = self.paths.take() {
            self.renderer
                .with_translation(Vector::new(0.0, self.visible.y), |renderer| {
                    renderer.draw_geometry(paths.into_geometry());
                });
        }
    }

    pub(super) fn size(&self) -> Size {
        self.visible.size()
    }

    pub(super) fn draw_quad(&mut self, bounds: Rectangle, color: Color, border: Border) {
        self.renderer.fill_quad(
            renderer::Quad {
                bounds,
                border,
                ..renderer::Quad::default()
            },
            color,
        );
    }

    pub(super) fn fill_rectangle(&mut self, position: Point, size: Size, color: Color) {
        if let Some(bounds) = Rectangle::new(position, size).intersection(&self.visible) {
            self.draw_quad(bounds, color, Border::default());
        }
    }

    pub(super) fn fill_text(&mut self, text: Text) {
        let bounds = Size::new(
            text.max_width.min(self.visible.width),
            text.line_height.to_absolute(text.size).0 + 1.0,
        );
        if bounds.width < 1.0
            || text.position.y < self.visible.y
            || text.position.y + bounds.height > self.visible.y + self.visible.height
        {
            return;
        }
        let Some(clip) = Rectangle::new(text.position, bounds).intersection(&self.visible) else {
            return;
        };
        self.renderer.fill_text(
            RendererText {
                content: text.content,
                bounds,
                size: text.size,
                line_height: text.line_height,
                font: text.font,
                align_x: text.align_x,
                align_y: text.align_y,
                shaping: text.shaping,
                wrapping: Default::default(),
            },
            text.position,
            text.color,
            clip,
        );
    }

    fn paths(&mut self) -> &mut Frame {
        self.paths.get_or_insert_with(|| {
            let mut frame = Frame::new(self.renderer, self.visible.size());
            frame.translate(Vector::new(0.0, -self.visible.y));
            frame
        })
    }

    pub(super) fn fill(&mut self, path: &Path, color: Color) {
        self.paths().fill(path, color);
    }

    pub(super) fn stroke(&mut self, path: &Path, stroke: Stroke<'_>) {
        self.paths().stroke(path, stroke);
    }
}
