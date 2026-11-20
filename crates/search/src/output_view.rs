use crate::{
    BufferSearchBar,
    buffer_search::{Deploy, DivRegistrar},
};
use editor::Editor;
use gpui::{
    App, Context, Entity, EventEmitter, FocusHandle, Focusable, KeyContext, SharedString, Window,
};
use language::{Buffer, Capability};
use multi_buffer::MultiBuffer;
use ui::{Tooltip, prelude::*};
use workspace::ToolbarItemView as _;

pub enum OutputEvent {
    Clear,
    Close,
}

pub struct OutputView {
    title: &'static str,
    key_context: &'static str,
    focus: FocusHandle,
    buffer: Entity<Buffer>,
    editor: Entity<Editor>,
    search_bar: Entity<BufferSearchBar>,
    controls: Option<Box<dyn Fn(&App) -> gpui::AnyElement>>,
    status: Option<SharedString>,
}

impl OutputView {
    pub fn new(
        title: &'static str,
        key_context: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let buffer = cx.new(|cx| {
            let mut buffer = Buffer::local("", cx);
            buffer.set_capability(Capability::ReadOnly, cx);
            buffer
        });
        let multibuffer = cx.new(|cx| MultiBuffer::singleton(buffer.clone(), cx));
        let editor = cx.new(|cx| {
            let mut editor = Editor::for_multibuffer(multibuffer, None, window, cx);
            editor.set_read_only(true);
            editor.set_should_serialize(false, cx);
            editor
        });
        let search_bar = cx.new(|cx| {
            let mut search_bar = BufferSearchBar::new(None, window, cx);
            search_bar.set_active_pane_item(Some(&editor), window, cx);
            search_bar
        });
        cx.observe(&search_bar, |_, _, cx| cx.notify()).detach();
        cx.observe(&editor, |_, _, cx| cx.notify()).detach();
        Self {
            title,
            key_context,
            focus: cx.focus_handle(),
            buffer,
            editor,
            search_bar,
            controls: None,
            status: None,
        }
    }

    pub fn set_controls(&mut self, controls: impl Fn(&App) -> gpui::AnyElement + 'static) {
        self.controls = Some(Box::new(controls));
    }

    pub fn set_status(&mut self, status: Option<SharedString>, cx: &mut Context<Self>) {
        if self.status != status {
            self.status = status;
            cx.notify();
        }
    }

    pub fn append(&mut self, text: String, cx: &mut Context<Self>) {
        self.buffer.update(cx, |buffer, cx| {
            buffer.append(text, cx);
        });
    }

    pub fn replace(&mut self, text: String, cx: &mut Context<Self>) {
        self.buffer.update(cx, |buffer, cx| {
            buffer.set_text(text, cx);
        });
    }

    pub fn replace_prefix(&mut self, bytes: usize, text: &str, cx: &mut Context<Self>) {
        self.buffer.update(cx, |buffer, cx| {
            buffer.edit([(0..bytes, text)], None, cx);
        });
    }

    pub fn editor(&self) -> &Entity<Editor> {
        &self.editor
    }

    pub fn buffer(&self) -> &Entity<Buffer> {
        &self.buffer
    }

    pub fn search_bar(&self) -> &Entity<BufferSearchBar> {
        &self.search_bar
    }
}

impl Focusable for OutputView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl EventEmitter<OutputEvent> for OutputView {}

impl Render for OutputView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut key_context = KeyContext::new_with_defaults(cx.platform_info().os);
        key_context.add(self.key_context);
        self.search_bar
            .read(cx)
            .contribute_context(&mut key_context, cx);
        let mut registrar =
            DivRegistrar::new(|this: &Self, _, _| Some(this.search_bar.clone()), cx);
        BufferSearchBar::register(&mut registrar);

        registrar
            .into_div()
            .flex()
            .flex_col()
            .id(self.key_context)
            .key_context(key_context)
            .track_focus(&self.focus)
            .size_full()
            .child(
                h_flex()
                    .justify_between()
                    .px_2()
                    .py_1()
                    .child(Label::new(self.title))
                    .child(
                        h_flex()
                            .child(
                                IconButton::new("wrap-output", IconName::TextWrap)
                                    .toggle_state(!matches!(
                                        self.editor.read(cx).soft_wrap_mode(cx),
                                        editor::SoftWrap::None
                                    ))
                                    .tooltip(Tooltip::text("Toggle Soft Wrap"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.editor.update(cx, |editor, cx| {
                                            editor.toggle_soft_wrap(
                                                &editor::actions::ToggleSoftWrap,
                                                window,
                                                cx,
                                            );
                                        });
                                    })),
                            )
                            .child(
                                IconButton::new("search-output", IconName::MagnifyingGlass)
                                    .tooltip(Tooltip::text("Search Output"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.search_bar.update(cx, |search_bar, cx| {
                                            search_bar.deploy(&Deploy::find(), None, window, cx);
                                        });
                                    })),
                            )
                            .when_some(self.controls.as_ref(), |this, controls| {
                                this.child(controls(cx))
                            })
                            .child(
                                IconButton::new("clear-output", IconName::Trash)
                                    .tooltip(Tooltip::text("Clear Output"))
                                    .on_click(
                                        cx.listener(|_, _, _, cx| cx.emit(OutputEvent::Clear)),
                                    ),
                            )
                            .child(
                                IconButton::new("close-output", IconName::Close)
                                    .tooltip(Tooltip::text("Close Output"))
                                    .on_click(
                                        cx.listener(|_, _, _, cx| cx.emit(OutputEvent::Close)),
                                    ),
                            ),
                    ),
            )
            .when_some(self.status.clone(), |this, status| {
                this.child(
                    div()
                        .px_2()
                        .pb_1()
                        .child(Label::new(status).truncate_middle()),
                )
            })
            .when(!self.search_bar.read(cx).is_dismissed(), |this| {
                this.child(self.search_bar.clone())
            })
            .child(div().flex_1().min_h_0().child(self.editor.clone()))
    }
}
