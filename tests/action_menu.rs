use slint::platform::{
    Platform, PointerEventButton, WindowAdapter, WindowEvent,
    software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
};
use std::{cell::RefCell, rc::Rc};

slint::slint! {
    import { ActionMenu } from "../ui/components/action-menu.slint";

    export component MenuHarness inherits Window {
        width: 500px;
        height: 400px;
        in property <bool> bare: false;
        in property <bool> skip-empty-section: false;
        callback selected(string);
        public function focus-external() { external.focus(); }
        external := FocusScope {
            x: 10px;
            y: 120px;
            width: 100px;
            height: 30px;
            key-pressed(event) => {
                if event.text == Key.Return {
                    menu.open-menu();
                    return accept;
                }
                reject
            }
        }
        menu := ActionMenu {
            x: 40px;
            y: 40px;
            bare: root.bare;
            entries: [
                { id: "disabled", title: "Disabled", disabled: true },
                { id: "enabled", title: "Enabled" },
            ];
            entries-2: root.skip-empty-section ? [] : [{ id: "other", title: "Other" }];
            entries-3: root.skip-empty-section ? [{ id: "other", title: "Other" }] : [];
            activated(id) => { root.selected(id); }
        }
    }
}

struct Headless(Rc<MinimalSoftwareWindow>);

impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.0.clone())
    }
}

fn key(ui: &MenuHarness, text: slint::SharedString) {
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text });
}

#[test]
fn bare_keyboard_menu_skips_separator_and_rejects_disabled_action() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
    slint::platform::set_platform(Box::new(Headless(window))).unwrap();
    let ui = MenuHarness::new().unwrap();
    let selected = Rc::new(RefCell::new(Vec::new()));
    let calls = selected.clone();
    ui.on_selected(move |id| calls.borrow_mut().push(id.to_string()));
    ui.set_skip_empty_section(true);
    ui.show().unwrap();
    ui.window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    let position = slint::LogicalPosition::new(45.0, 45.0);
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position,
        button: PointerEventButton::Left,
    });
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position,
        button: PointerEventButton::Left,
    });
    key(&ui, slint::platform::Key::DownArrow.into());
    key(&ui, slint::platform::Key::DownArrow.into());
    key(&ui, slint::platform::Key::DownArrow.into());
    key(&ui, slint::platform::Key::Return.into());
    assert_eq!(&*selected.borrow(), &["enabled"]);
    selected.borrow_mut().clear();
    ui.set_bare(true);
    ui.invoke_focus_external();
    key(&ui, slint::platform::Key::Return.into());
    key(&ui, slint::platform::Key::DownArrow.into());
    key(&ui, slint::platform::Key::Return.into());
    assert!(selected.borrow().is_empty());
    key(&ui, slint::platform::Key::DownArrow.into());
    key(&ui, slint::platform::Key::DownArrow.into());
    key(&ui, slint::platform::Key::Return.into());
    assert_eq!(&*selected.borrow(), &["other"]);

    // The popup returns focus to the external keyboard trigger when it closes.
    key(&ui, slint::platform::Key::Return.into());
    key(&ui, slint::platform::Key::DownArrow.into());
    key(&ui, slint::platform::Key::DownArrow.into());
    key(&ui, slint::platform::Key::Return.into());
    assert_eq!(&*selected.borrow(), &["other", "enabled"]);
}
