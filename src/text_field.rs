use gpui::{
    Bounds, Context, ElementInputHandler, EntityInputHandler, FocusHandle, Pixels, Point,
    UTF16Selection, Window, WindowAppearance, canvas, div, prelude::*, px, rgb,
    utf8_to_utf16_offset, utf16_to_utf8_offset,
};
use std::ops::Range;
use zeroize::{Zeroize, Zeroizing};

pub struct TextField {
    focus_handle: FocusHandle,
    value: Zeroizing<String>,
    placeholder: String,
    secret: bool,
    multiline: bool,
    selection: Range<usize>,
    marked: Option<Range<usize>>,
}

impl TextField {
    pub fn new(cx: &mut Context<Self>, placeholder: &str, secret: bool) -> Self {
        Self {
            focus_handle: cx.focus_handle().tab_stop(true),
            value: Zeroizing::new(String::new()),
            placeholder: placeholder.to_owned(),
            secret,
            multiline: false,
            selection: 0..0,
            marked: None,
        }
    }

    pub fn multiline(cx: &mut Context<Self>, placeholder: &str) -> Self {
        let mut field = Self::new(cx, placeholder, false);
        field.multiline = true;
        field
    }

    pub fn value(&self) -> &str {
        self.value.as_str()
    }

    pub fn set_value(&mut self, value: &str) {
        self.value.zeroize();
        self.value.push_str(value);
        self.marked = None;
        let end = self.value.len();
        self.set_caret(end);
    }

    pub fn take_value(&mut self) -> Zeroizing<String> {
        self.selection = 0..0;
        self.marked = None;
        Zeroizing::new(std::mem::take(&mut *self.value))
    }

    fn byte_range(&self, range: Option<Range<usize>>) -> Range<usize> {
        let range = range.unwrap_or_else(|| {
            self.marked
                .clone()
                .unwrap_or_else(|| self.selection.clone())
        });
        utf16_to_utf8_offset(self.value.as_str(), range.start)
            ..utf16_to_utf8_offset(self.value.as_str(), range.end)
    }

    fn set_caret(&mut self, byte_index: usize) {
        let index = utf8_to_utf16_offset(self.value.as_str(), byte_index);
        self.selection = index..index;
    }
}

impl EntityInputHandler for TextField {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        *adjusted_range = Some(range.clone());
        self.value
            .get(self.byte_range(Some(range)))
            .map(str::to_owned)
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.selection.clone(),
            reversed: false,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.marked.as_ref().map(|range| {
            utf8_to_utf16_offset(self.value.as_str(), range.start)
                ..utf8_to_utf16_offset(self.value.as_str(), range.end)
        })
    }

    fn unmark_text(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {
        self.marked = None;
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = self.byte_range(range);
        let caret = range.start + text.len();
        self.value.replace_range(range, text);
        self.marked = None;
        self.set_caret(caret);
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        new_text: &str,
        new_selected_range: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = self.byte_range(range);
        let start = range.start;
        self.value.replace_range(range, new_text);
        self.marked = Some(start..start + new_text.len());
        let selected = new_selected_range
            .unwrap_or(new_text.encode_utf16().count()..new_text.encode_utf16().count());
        let base = utf8_to_utf16_offset(self.value.as_str(), start);
        self.selection = base + selected.start..base + selected.end;
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        _range_utf16: Range<usize>,
        element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        Some(element_bounds)
    }

    fn character_index_for_point(
        &mut self,
        _point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        Some(utf8_to_utf16_offset(self.value.as_str(), self.value.len()))
    }

    fn set_selected_text_range(
        &mut self,
        range_utf16: Range<usize>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selection = range_utf16;
        cx.notify();
    }

    fn text_length_utf16(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.value.encode_utf16().count())
    }
}

impl Render for TextField {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity();
        let focus_handle = self.focus_handle.clone();
        let click_focus_handle = focus_handle.clone();
        let (background, ink, border, placeholder_color) = match window.appearance() {
            WindowAppearance::Dark | WindowAppearance::VibrantDark => {
                (rgb(0x171717), rgb(0xf4f4f4), rgb(0x3a3a3a), rgb(0x858585))
            }
            WindowAppearance::Light | WindowAppearance::VibrantLight => {
                (rgb(0xffffff), rgb(0x181818), rgb(0xd0d0d0), rgb(0x858585))
            }
        };
        let visible_text = if self.secret && !self.value.is_empty() {
            "•".repeat(self.value.chars().count())
        } else if self.value.is_empty() {
            self.placeholder.clone()
        } else {
            self.value.to_string()
        };
        let is_placeholder = self.value.is_empty();

        div()
            .relative()
            .id(self.placeholder.clone())
            .track_focus(&self.focus_handle)
            .role(gpui::Role::TextInput)
            .aria_label(self.placeholder.clone())
            .w_full()
            .flex()
            .px_3()
            .rounded_md()
            .border_1()
            .border_color(border)
            .bg(background)
            .text_size(px(13.0))
            .text_color(if is_placeholder {
                placeholder_color
            } else {
                ink
            })
            .cursor_text()
            .when(self.multiline, |field| {
                field.h(px(240.0)).items_start().py_3()
            })
            .when(!self.multiline, |field| field.h(px(38.0)).items_center())
            .on_click(move |_, window, cx| window.focus(&click_focus_handle, cx))
            .child(visible_text)
            .child(
                canvas(
                    |_, _, _| {},
                    move |bounds, _, window, cx| {
                        window.handle_input(
                            &focus_handle,
                            ElementInputHandler::new(bounds, view),
                            cx,
                        );
                    },
                )
                .absolute()
                .top_0()
                .left_0()
                .size_full(),
            )
    }
}
