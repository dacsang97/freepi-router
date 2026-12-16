//! Single-line scrolling marquee element for the bottom sponsor strip.

use gpui::{
    App, Bounds, ContentMask, Element, ElementId, GlobalElementId, LayoutId, Pixels, ShapedLine,
    Style, TextAlign, TextRun, Window, point, px, relative,
};

pub struct MarqueeText {
    text: String,
    color: gpui::Hsla,
    offset_px: f32,
}

impl MarqueeText {
    pub fn new(text: impl Into<String>, color: impl Into<gpui::Hsla>, offset_px: f32) -> Self {
        Self {
            text: text.into(),
            color: color.into(),
            offset_px,
        }
    }
}

impl Element for MarqueeText {
    type RequestLayoutState = ();
    type PrepaintState = ShapedLine;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = px(20.).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        _cx: &mut App,
    ) -> Self::PrepaintState {
        let style = window.text_style();
        let font_size = px(12.5);
        let run = TextRun {
            len: self.text.len(),
            font: style.font(),
            color: self.color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        window
            .text_system()
            .shape_line(self.text.clone().into(), font_size, &[run], None)
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        line: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let gap = px(48.);
        let cycle = line.width + gap;
        let cycle_f: f32 = cycle / px(1.);
        let shift = if cycle_f > 0. {
            px(self.offset_px.rem_euclid(cycle_f))
        } else {
            px(0.)
        };
        let line_height = px(18.);
        let y = bounds.top() + ((bounds.size.height - line_height).max(px(0.)) / 2.);

        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            let mut x = bounds.left() - shift;
            while x < bounds.right() {
                let _ = line.paint(point(x, y), line_height, TextAlign::Left, None, window, cx);
                x += cycle;
            }
        });
    }
}
