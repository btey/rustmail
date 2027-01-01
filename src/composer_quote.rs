//! The message a reply answers, drawn under the editor as it looks (with its
//! own formatting) instead of as `> ` lines in the text. The original is held
//! in the compose intent; it goes out with the reply, and the writer can fold
//! it, take it out, put it back, or move it into the editor as text.
use super::*;
use crate::compose_controller::OriginalQuote;
use crate::renderer::GpuEmailRenderer;

#[derive(Default)]
struct View {
    renderer: Option<GpuEmailRenderer>,
    /// The page the renderer lays out.
    html: String,
    /// The same quote as a plain-text message carries it.
    plain_html: String,
    /// Which of the two the renderer holds.
    shows_plain: bool,
    /// The original could not be drawn; the writer was told once.
    unavailable: bool,
    runtime: Option<tokio::runtime::Handle>,
}

thread_local! {
    static VIEW: RefCell<View> = RefCell::new(View::default());
}

/// Hook the quote's buttons up. Called once at startup.
pub(super) fn register(
    app: &AppWindow,
    runtime: &Rc<tokio::runtime::Runtime>,
    intent: &Rc<RefCell<ComposeIntent>>,
    document: &Rc<RefCell<RichComposeDocument>>,
    editor: &Rc<RefCell<LazyComposeEditor>>,
) {
    VIEW.with(|view| view.borrow_mut().runtime = Some(runtime.handle().clone()));
    let ui = app.global::<ComposeMode>();

    let weak = app.as_weak();
    let intent_for_remove = Rc::clone(intent);
    ui.on_remove_quote(move || {
        let Some(app) = weak.upgrade() else { return };
        let mut intent = intent_for_remove.borrow_mut();
        if let Some(quote) = intent.quote.take() {
            intent.removed_quote = Some(quote);
            let ui = app.global::<ComposeMode>();
            ui.set_quote_present(false);
            ui.set_quote_removed(true);
            release_renderer(&app);
            app.invoke_compose_editor_layout_changed();
        }
    });

    let weak = app.as_weak();
    let intent_for_restore = Rc::clone(intent);
    ui.on_restore_quote(move || {
        let Some(app) = weak.upgrade() else { return };
        let mut intent = intent_for_restore.borrow_mut();
        if let Some(quote) = intent.removed_quote.take() {
            show(&app, &quote);
            intent.quote = Some(quote);
        }
    });

    let weak = app.as_weak();
    let intent_for_edit = Rc::clone(intent);
    let document_for_edit = Rc::clone(document);
    let editor_for_edit = Rc::clone(editor);
    ui.on_edit_quote(move || {
        let Some(app) = weak.upgrade() else { return };
        let Some(quote) = intent_for_edit.borrow_mut().quote.take() else {
            return;
        };
        // The quote becomes text at the end of the message, as it always was.
        let mut document = document_for_edit.borrow_mut();
        let end = i32::try_from(document.text().len()).unwrap_or(i32::MAX);
        document.update_selection(end, end);
        let selection = document.insert_text(&quote.text);
        clear(&app);
        apply_rich_compose(&app, &document, selection, &mut editor_for_edit.borrow_mut());
    });
}

/// Show `quote` under the editor, open.
pub(super) fn show(app: &AppWindow, quote: &OriginalQuote) {
    VIEW.with(|view| {
        let mut view = view.borrow_mut();
        view.renderer = None;
        view.unavailable = false;
        // A forward shows its heading (who, when, subject) above the message.
        let heading = if quote.forward {
            format!(
                "<div style=\"color:#6b6b6b;margin:0 0 10px\">{}</div>",
                quote
                    .attribution
                    .replace('&', "&amp;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;")
                    .replace('\n', "<br>")
            )
        } else {
            String::new()
        };
        view.html = format!(
            "<body style=\"margin:8px 0;font-size:15px\">{heading}{}</body>",
            quote.html
        );
        view.plain_html = format!(
            "<body style=\"margin:8px 0;font-size:15px\"><div style=\"white-space:pre-wrap\">{}</div></body>",
            quote
                .text
                .trim_start()
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;")
        );
    });
    let ui = app.global::<ComposeMode>();
    ui.set_quote_tiles(ModelRc::default());
    ui.set_quote_height(0.0);
    ui.set_quote_removed(false);
    ui.set_quote_forward(quote.forward);
    ui.set_quote_expanded(true);
    ui.set_quote_present(true);
    render(app, app.get_compose_editor_content_height());
}

/// No quote: the composer closed, or the quote went into the editor.
pub(super) fn clear(app: &AppWindow) {
    VIEW.with(|view| {
        let mut view = view.borrow_mut();
        *view = View {
            runtime: view.runtime.take(),
            ..View::default()
        };
    });
    let ui = app.global::<ComposeMode>();
    ui.set_quote_present(false);
    ui.set_quote_removed(false);
    ui.set_quote_tiles(ModelRc::default());
    ui.set_quote_height(0.0);
    app.invoke_compose_editor_layout_changed();
}

/// Drop the layout and pixels (a folded or removed quote keeps none).
fn release_renderer(app: &AppWindow) {
    let had = VIEW.with(|view| view.borrow_mut().renderer.take().is_some());
    if had {
        app.global::<ComposeMode>().set_quote_tiles(ModelRc::default());
    }
}

/// Draw the part of the original that is in view. `content_height` is the
/// editor's, which says where the quote starts.
pub(super) fn render(app: &AppWindow, content_height: f32) {
    let ui = app.global::<ComposeMode>();
    if !ui.get_quote_present() || !ui.get_quote_expanded() || app.get_render_suspended() {
        release_renderer(app);
        return;
    }
    let width = app.get_compose_editor_width().ceil();
    let viewport = app.get_compose_editor_viewport_height().ceil();
    // A composer not laid out yet would have the quote laid out a pixel wide.
    if width <= 1.0 || viewport <= 1.0 {
        return;
    }
    let scale = app.window().scale_factor();
    let quote_top = 14.0 + content_height + 48.0;
    let plain = app.global::<ComposeMode>().get_plain();
    let outcome = VIEW.with(|view| {
        let mut view = view.borrow_mut();
        if view.unavailable {
            return None;
        }
        if view.shows_plain != plain {
            view.renderer = None;
            view.shows_plain = plain;
        }
        if view.renderer.is_none() {
            let mut renderer = GpuEmailRenderer::default();
            renderer.set_appearance(crate::message_appearance::EmailAppearance::from_app(app));
            // Pictures in the original were already limited to embedded ones.
            let runtime = view.runtime.clone()?;
            if let Err(error) = renderer.configure_resources(runtime, false) {
                view.unavailable = true;
                return Some(Err(error));
            }
            renderer.preparation_viewport = (
                (width * scale).ceil() as u32,
                (viewport * scale).ceil() as u32,
                scale,
            );
            let page = if plain { &view.plain_html } else { &view.html };
            match renderer.prepare_email_html(page, false) {
                Ok(prepared) => {
                    renderer.set_auto_fit(true);
                    renderer.set_email(prepared);
                }
                Err(error) => {
                    view.unavailable = true;
                    return Some(Err(error));
                }
            }
            view.renderer = Some(renderer);
        }
        let renderer = view.renderer.as_mut()?;
        // The quote is shown at the editor's width: content laid out wider is
        // scaled down to it whole rather than squeezed sideways.
        let fit = width / renderer.layout_width.max(width);
        renderer.set_visible_region(
            ((app.get_compose_editor_scroll_y() - quote_top) / fit).max(0.0),
            viewport / fit,
        );
        Some(renderer.render_cpu_if_needed(width as u32, viewport as u32, scale))
    });
    match outcome {
        Some(Ok(Some(rendered))) => {
            let tiles = rendered
                .tiles
                .into_iter()
                .map(|tile| ComposeEditorTile {
                    image: tile.image,
                    y: tile.y * width,
                    height: tile.height * width,
                })
                .collect::<Vec<_>>();
            let retained = ui.get_quote_tiles();
            if let Some(model) = retained
                .as_any()
                .downcast_ref::<VecModel<ComposeEditorTile>>()
            {
                reconcile_model_rows_by(model, tiles, |tile| tile.y.to_bits(), PartialEq::eq);
            } else {
                ui.set_quote_tiles(ModelRc::new(VecModel::from(tiles)));
            }
            ui.set_quote_height(width * rendered.height as f32 / rendered.width.max(1) as f32);
        }
        Some(Ok(None)) | None => {}
        Some(Err(error)) => {
            app.set_compose_notice(UiMessage::detail("Could not show the quoted message: {}", error));
            app.set_compose_notice_is_error(true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};

    struct Headless(Rc<MinimalSoftwareWindow>);
    impl slint::platform::Platform for Headless {
        fn create_window_adapter(
            &self,
        ) -> Result<Rc<dyn slint::platform::WindowAdapter>, slint::PlatformError> {
            Ok(self.0.clone())
        }
    }

    fn quote() -> OriginalQuote {
        OriginalQuote {
            text: "\n\nOn Monday, Maya wrote:\n> Hello".into(),
            attribution: "On Monday, Maya wrote:".into(),
            html: "<p>Hello <b>world</b></p><table><tr><td>cell</td></tr></table>".into(),
            forward: false,
        }
    }

    #[test]
    fn the_original_is_drawn_under_the_editor_and_can_be_folded_removed_and_restored() {
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        slint::platform::set_platform(Box::new(Headless(window.clone()))).unwrap();
        let app = AppWindow::new().unwrap();
        let runtime = Rc::new(tokio::runtime::Runtime::new().unwrap());
        let intent = Rc::new(RefCell::new(ComposeIntent::default()));
        let document = Rc::new(RefCell::new(RichComposeDocument::default()));
        let editor = Rc::new(RefCell::new(LazyComposeEditor::default()));
        register(&app, &runtime, &intent, &document, &editor);
        app.window().set_size(slint::PhysicalSize::new(1400, 1000));
        app.set_startup_ready(true);
        app.set_startup_hydrated(true);
        app.set_compose_open(true);
        app.show().unwrap();
        slint::platform::update_timers_and_animations();
        // What the composer's layout reports once it is on screen.
        app.set_compose_editor_width(700.0);
        app.set_compose_editor_viewport_height(400.0);

        intent.borrow_mut().quote = Some(quote());
        show(&app, &quote());
        let ui = app.global::<ComposeMode>();
        assert!(ui.get_quote_present() && ui.get_quote_expanded());
        assert!(ui.get_quote_tiles().row_count() > 0, "nothing was drawn");
        assert!(ui.get_quote_height() > 10.0, "{}", ui.get_quote_height());

        // Folding it keeps no layout or pixels.
        ui.set_quote_expanded(false);
        render(&app, app.get_compose_editor_content_height());
        assert_eq!(ui.get_quote_tiles().row_count(), 0);
        ui.set_quote_expanded(true);
        render(&app, app.get_compose_editor_content_height());
        assert!(ui.get_quote_tiles().row_count() > 0);

        // Removing keeps it for adding back; the intent no longer sends it.
        ui.invoke_remove_quote();
        assert!(!ui.get_quote_present() && ui.get_quote_removed());
        assert!(intent.borrow().quote.is_none() && intent.borrow().removed_quote.is_some());
        ui.invoke_restore_quote();
        assert!(ui.get_quote_present() && !ui.get_quote_removed());
        assert!(intent.borrow().quote.is_some() && intent.borrow().removed_quote.is_none());

        // Editing as text puts the quote at the end of the message and drops it
        // from under the editor.
        document.borrow_mut().synchronize("Thanks.", 7, 7);
        ui.invoke_edit_quote();
        assert!(!ui.get_quote_present());
        assert!(intent.borrow().quote.is_none());
        assert_eq!(document.borrow().text(), "Thanks.\n\nOn Monday, Maya wrote:\n> Hello");

        // Closing the composer clears everything.
        show(&app, &quote());
        clear(&app);
        assert!(!ui.get_quote_present() && ui.get_quote_tiles().row_count() == 0);
    }
}
