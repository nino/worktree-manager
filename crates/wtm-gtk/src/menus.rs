//! The menus. GNOME has no menu bar, so every menu's items go in the header
//! bar's primary menu, one section per group, the application menu's last
//! (Settings, About, Quit), and the shortcuts become application
//! accelerators with Ctrl for the primary modifier.
//!
//! A shortcut is bound to an action of its own that is always enabled: it
//! drains the queue first (`wtm_toolkit::flush`) and then checks the item,
//! so Ctrl+N straight after an arrow key sees the new selection rather than
//! the state the menu was last rendered with.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use gtk::prelude::*;
use gtk::{gio, glib};

use wtm_toolkit::{KeyName, Menu, MenuItem, MenuRole, Shortcut, Standard};

use crate::util::{fire, put, slot, Slot};

struct ItemState {
    on_select: Slot<()>,
    enabled: Cell<bool>,
    action: gio::SimpleAction,
}

/// What a rebuild depends on: everything but enabled state and handlers.
#[derive(Debug, Clone, PartialEq)]
enum Shape {
    Action(String, Option<Shortcut>),
    Separator,
    Standard(Standard),
}

pub struct MenuHost {
    app: gtk::Application,
    pub button: gtk::MenuButton,
    inline: Option<InlineMenu>,
    model: gio::Menu,
    items: Rc<RefCell<HashMap<String, ItemState>>>,
    installed: RefCell<Vec<String>>,
    shape: RefCell<Vec<(MenuRole, Vec<Shape>)>>,
    quit: Rc<dyn Fn()>,
    /// What the Edit items act on (see `watch`).
    edit_target: EditTarget,
}

type EditTarget = Rc<RefCell<glib::WeakRef<gtk::Widget>>>;

/// The accelerator for a shortcut: Ctrl, plus Shift and Alt as asked.
pub fn accel(s: &Shortcut) -> String {
    let mut out = String::from("<Control>");
    if s.shift {
        out.push_str("<Shift>");
    }
    if s.alt {
        out.push_str("<Alt>");
    }
    match s.key {
        KeyName::Char(c) => out.push_str(&key_name(c)),
        KeyName::Up => out.push_str("Up"),
        KeyName::Down => out.push_str("Down"),
    }
    out
}

/// GDK's name for the key that types `c`.
fn key_name(c: char) -> String {
    let name = match c {
        ',' => "comma",
        '.' => "period",
        '/' => "slash",
        ';' => "semicolon",
        '\'' => "apostrophe",
        '[' => "bracketleft",
        ']' => "bracketright",
        '-' => "minus",
        '=' => "equal",
        '`' => "grave",
        '\\' => "backslash",
        ' ' => "space",
        c => return c.to_ascii_lowercase().to_string(),
    };
    name.into()
}

/// An action name for a label: `New Worktree…` → `new-worktree`.
pub fn slug(label: &str) -> String {
    let mut out = String::new();
    for c in label.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    out.trim_end_matches('-').to_string()
}

/// The roles in the order their sections appear in the primary menu.
const ORDER: [MenuRole; 4] = [
    MenuRole::File,
    MenuRole::Edit,
    MenuRole::Window,
    MenuRole::App,
];

/// How a standard item is labelled here, its accelerator for display, and
/// whether GTK has it at all.
fn standard(s: Standard) -> Option<(&'static str, Option<&'static str>)> {
    Some(match s {
        Standard::About => ("About Worktree Manager", None),
        Standard::Quit => ("Quit", Some("<Control>q")),
        Standard::CloseWindow => ("Close Window", Some("<Control>w")),
        Standard::Undo => ("Undo", Some("<Control>z")),
        Standard::Redo => ("Redo", Some("<Control><Shift>z")),
        Standard::Cut => ("Cut", Some("<Control>x")),
        Standard::Copy => ("Copy", Some("<Control>c")),
        Standard::Paste => ("Paste", Some("<Control>v")),
        Standard::SelectAll => ("Select All", Some("<Control>a")),
        Standard::Minimize => ("Minimize", None),
        Standard::Zoom => ("Maximize", None),
        Standard::Services
        | Standard::Hide
        | Standard::HideOthers
        | Standard::ShowAll
        | Standard::BringAllToFront => return None,
    })
}

impl MenuHost {
    pub fn new(app: &gtk::Application, quit: Rc<dyn Fn()>) -> MenuHost {
        let model = gio::Menu::new();
        let button = gtk::MenuButton::new();
        button.set_icon_name("open-menu-symbolic");
        button.set_menu_model(Some(&model));
        button.set_primary(true);
        crate::util::set_hint(&button, "Main menu", true);
        MenuHost {
            app: app.clone(),
            button,
            inline: InlineMenu::for_wslg(),
            model,
            items: Rc::default(),
            installed: RefCell::new(Vec::new()),
            shape: RefCell::new(Vec::new()),
            quit,
            edit_target: Rc::default(),
        }
    }

    pub fn header_button(&self) -> &gtk::Widget {
        match &self.inline {
            Some(menu) => menu.toggle.upcast_ref(),
            None => self.button.upcast_ref(),
        }
    }

    pub fn mount(&self, overlay: &gtk::Overlay, window: &gtk::Window) {
        if let Some(menu) = &self.inline {
            menu.mount(overlay, window, self.edit_target.clone());
        }
    }

    /// Follow the keyboard in `window`, for the Edit items. Chosen from the
    /// menu, they would otherwise act on the menu's own item, which holds
    /// the keyboard while the menu is open: they act on what had it before.
    pub fn watch(&self, window: &gtk::Window) {
        let (target, button) = (self.edit_target.clone(), self.header_button().downgrade());
        let panel = self.inline.as_ref().map(|m| m.panel.downgrade());
        window.connect_focus_widget_notify(move |w| {
            let Some(f) = gtk::prelude::RootExt::focus(w) else {
                return;
            };
            let in_menu = f.ancestor(gtk::Popover::static_type()).is_some()
                || panel
                    .as_ref()
                    .and_then(|p| p.upgrade())
                    .is_some_and(|p| f.is_ancestor(&p))
                || button
                    .upgrade()
                    .is_some_and(|b| &f == b.upcast_ref::<gtk::Widget>() || f.is_ancestor(&b));
            if !in_menu {
                target.borrow().set(Some(&f));
            }
        });
    }

    pub fn render(&self, menus: &[Menu]) {
        let shape: Vec<(MenuRole, Vec<Shape>)> = menus
            .iter()
            .map(|m| {
                (
                    m.role,
                    m.items
                        .iter()
                        .map(|i| match i {
                            MenuItem::Action {
                                label, shortcut, ..
                            } => Shape::Action(label.clone(), *shortcut),
                            MenuItem::Separator => Shape::Separator,
                            MenuItem::Standard(s) => Shape::Standard(*s),
                        })
                        .collect(),
                )
            })
            .collect();
        if *self.shape.borrow() != shape {
            self.rebuild(menus);
            if let Some(menu) = &self.inline {
                menu.populate(&self.model);
            }
            *self.shape.borrow_mut() = shape;
        }
        let items = self.items.borrow();
        for m in menus {
            for i in &m.items {
                if let MenuItem::Action {
                    label,
                    enabled,
                    on_select,
                    ..
                } = i
                {
                    if let Some(st) = items.get(&slug(label)) {
                        put(&st.on_select, on_select);
                        st.enabled.set(*enabled);
                        if st.action.is_enabled() != *enabled {
                            st.action.set_enabled(*enabled);
                        }
                    }
                }
            }
        }
    }

    fn rebuild(&self, menus: &[Menu]) {
        for name in self.installed.borrow_mut().drain(..) {
            self.app.remove_action(&name);
            self.app.set_accels_for_action(&format!("app.{name}"), &[]);
        }
        self.items.borrow_mut().clear();
        self.model.remove_all();
        for role in ORDER {
            for m in menus.iter().filter(|m| m.role == role) {
                let mut section = gio::Menu::new();
                for item in &m.items {
                    match item {
                        MenuItem::Separator => {
                            if section.n_items() > 0 {
                                self.model.append_section(None, &section);
                                section = gio::Menu::new();
                            }
                        }
                        MenuItem::Action {
                            label, shortcut, ..
                        } => self.add_action(&section, label, shortcut.as_ref()),
                        MenuItem::Standard(s) => self.add_standard(&section, *s),
                    }
                }
                if section.n_items() > 0 {
                    self.model.append_section(None, &section);
                }
            }
        }
    }

    fn install(&self, action: &gio::SimpleAction) {
        self.app.add_action(action);
        self.installed.borrow_mut().push(action.name().to_string());
    }

    fn add_action(&self, section: &gio::Menu, label: &str, shortcut: Option<&Shortcut>) {
        let name = format!("wtm-{}", slug(label));
        let action = gio::SimpleAction::new(&name, None);
        let on_select = slot(&wtm_toolkit::Handler::none());
        let s = on_select.clone();
        action.connect_activate(move |_, _| fire(&s, ()));
        self.install(&action);
        let item = gio::MenuItem::new(Some(label), Some(&format!("app.{name}")));
        if let Some(sc) = shortcut {
            let accel = accel(sc);
            item.set_attribute_value("accel", Some(&accel.to_variant()));
            // The key goes to an action of its own (see the module docs).
            let key_name = format!("wtm-key-{}", slug(label));
            let key_action = gio::SimpleAction::new(&key_name, None);
            let (items, item_name) = (self.items.clone(), slug(label));
            key_action.connect_activate(move |_, _| {
                wtm_toolkit::flush();
                let handler = {
                    let items = items.borrow();
                    items
                        .get(&item_name)
                        .filter(|st| st.enabled.get())
                        .map(|st| st.on_select.clone())
                };
                if let Some(h) = handler {
                    fire(&h, ());
                }
            });
            self.install(&key_action);
            self.app
                .set_accels_for_action(&format!("app.{key_name}"), &[accel.as_str()]);
        }
        section.append_item(&item);
        self.items.borrow_mut().insert(
            slug(label),
            ItemState {
                on_select,
                enabled: Cell::new(true),
                action,
            },
        );
    }

    fn add_standard(&self, section: &gio::Menu, s: Standard) {
        let Some((label, shown_accel)) = standard(s) else {
            return;
        };
        let name = format!("wtm-std-{}", slug(label));
        let action = gio::SimpleAction::new(&name, None);
        let app = self.app.clone();
        let quit = self.quit.clone();
        let target = self.edit_target.clone();
        action.connect_activate(move |_, _| run_standard(&app, s, &quit, &target));
        self.install(&action);
        let item = gio::MenuItem::new(Some(label), Some(&format!("app.{name}")));
        if let Some(a) = shown_accel {
            item.set_attribute_value("accel", Some(&a.to_variant()));
        }
        // Quit and Close Window are the app's; the editing keys belong to
        // whatever field has the keyboard, and an application accelerator
        // would take them from it.
        if matches!(s, Standard::Quit | Standard::CloseWindow) {
            if let Some(a) = shown_accel {
                self.app.set_accels_for_action(&format!("app.{name}"), &[a]);
            }
        }
        section.append_item(&item);
    }
}

/// WSLg can leave a native popup on the Windows desktop after its parent
/// moves or minimizes. Keep this menu on the same surface as its button.
struct InlineMenu {
    toggle: gtk::ToggleButton,
    panel: gtk::ScrolledWindow,
    rows: gtk::Box,
}

impl InlineMenu {
    fn for_wslg() -> Option<Self> {
        let display = gtk::gdk::Display::default()?.name();
        if !std::path::Path::new("/mnt/wslg/versions.txt").exists()
            || !matches!(display.as_str(), "wayland-0" | ":0" | ":0.0")
        {
            return None;
        }
        let toggle = gtk::ToggleButton::builder()
            .icon_name("open-menu-symbolic")
            .build();
        crate::util::set_hint(&toggle, "Main menu", true);
        let rows = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let panel = gtk::ScrolledWindow::builder()
            .child(&rows)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .has_frame(true)
            .visible(false)
            .build();
        panel.add_css_class("background");
        Some(Self {
            toggle,
            panel,
            rows,
        })
    }

    fn mount(&self, overlay: &gtk::Overlay, window: &gtk::Window, target: EditTarget) {
        overlay.add_overlay(&self.panel);
        let toggle = self.toggle.clone();
        let rows = self.rows.clone();
        overlay.connect_get_child_position(move |overlay, _| {
            let anchor = toggle.compute_bounds(overlay)?;
            let width = rows
                .measure(gtk::Orientation::Horizontal, -1)
                .1
                .min(overlay.width());
            let height = rows
                .measure(gtk::Orientation::Vertical, width)
                .1
                .min(overlay.height());
            let x = (anchor.x() + anchor.width()) as i32 - width;
            Some(gtk::gdk::Rectangle::new(
                x.clamp(0, overlay.width() - width),
                0,
                width,
                height,
            ))
        });
        let panel = self.panel.clone();
        self.toggle.connect_toggled(move |toggle| {
            if toggle.is_active() {
                panel.set_visible(true);
                panel.vadjustment().set_value(0.0);
                panel.child_focus(gtk::DirectionType::TabForward);
            } else {
                let previous = target.borrow().upgrade();
                if crate::util::has_keyboard(&panel) {
                    if let Some(w) = previous {
                        w.grab_focus();
                    }
                }
                panel.set_visible(false);
            }
        });
        let focus = gtk::EventControllerFocus::new();
        let toggle = self.toggle.downgrade();
        focus.connect_leave(move |_| {
            if let Some(toggle) = toggle.upgrade() {
                toggle.set_active(false);
            }
        });
        self.panel.add_controller(focus);
        let (toggle, panel) = (self.toggle.clone(), self.panel.clone());
        let outside = gtk::GestureClick::new();
        outside.set_button(0);
        outside.set_propagation_phase(gtk::PropagationPhase::Capture);
        outside.connect_pressed(move |g, _, x, y| {
            if toggle.is_active() {
                let hit = g
                    .widget()
                    .and_then(|w| w.pick(x, y, gtk::PickFlags::DEFAULT));
                if !hit.is_some_and(|w| {
                    w == toggle || w.is_ancestor(&toggle) || w == panel || w.is_ancestor(&panel)
                }) {
                    toggle.set_active(false);
                }
            }
        });
        window.add_controller(outside);
        let toggle = self.toggle.clone();
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        keys.connect_key_pressed(move |_, key, _, mods| {
            if (key == gtk::gdk::Key::F10 && mods.is_empty())
                || (toggle.is_active() && key == gtk::gdk::Key::Escape)
            {
                toggle.set_active(!toggle.is_active());
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        window.add_controller(keys);
        let toggle = self.toggle.clone();
        window.connect_is_active_notify(move |w| {
            if !w.is_active() {
                toggle.set_active(false);
            }
        });
    }

    fn populate(&self, model: &gio::Menu) {
        while let Some(child) = self.rows.first_child() {
            self.rows.remove(&child);
        }
        for i in 0..model.n_items() {
            let Some(section) = model.item_link(i, "section") else {
                continue;
            };
            if i > 0 {
                self.rows
                    .append(&gtk::Separator::new(gtk::Orientation::Horizontal));
            }
            for j in 0..section.n_items() {
                let attr = |key| section.item_attribute_value(j, key, None)?.get::<String>();
                let (Some(label), Some(action)) = (attr("label"), attr("action")) else {
                    continue;
                };
                let row = gtk::Box::new(gtk::Orientation::Horizontal, 16);
                let text = gtk::Label::new(Some(&label));
                text.set_xalign(0.0);
                text.set_hexpand(true);
                row.append(&text);
                if let Some(accel) = attr("accel") {
                    row.append(&gtk::ShortcutLabel::new(&accel));
                }
                let button = gtk::Button::builder()
                    .child(&row)
                    .action_name(&action)
                    .build();
                button.add_css_class("flat");
                let toggle = self.toggle.downgrade();
                button.connect_clicked(move |_| {
                    if let Some(t) = toggle.upgrade() {
                        t.set_active(false);
                    }
                });
                self.rows.append(&button);
            }
        }
    }
}

fn run_standard(app: &gtk::Application, s: Standard, quit: &Rc<dyn Fn()>, target: &EditTarget) {
    let edit = |action: &str| {
        if let Some(w) = target.borrow().upgrade() {
            let _ = w.activate_action(action, None);
        }
    };
    match s {
        Standard::Quit => quit(),
        Standard::CloseWindow => {
            if let Some(w) = app.active_window() {
                w.close();
            }
        }
        Standard::About => {
            let about = gtk::AboutDialog::builder()
                .program_name("Worktree Manager")
                .version(env!("CARGO_PKG_VERSION"))
                .comments("Git worktrees across your repositories.")
                .logo_icon_name("folder-symbolic")
                .license_type(gtk::License::MitX11)
                .modal(true)
                .build();
            if let Some(w) = app.active_window() {
                about.set_transient_for(Some(&w));
            }
            crate::style::adopt(&about);
            about.present();
        }
        Standard::Undo => edit("text.undo"),
        Standard::Redo => edit("text.redo"),
        Standard::Cut => edit("clipboard.cut"),
        Standard::Copy => edit("clipboard.copy"),
        Standard::Paste => edit("clipboard.paste"),
        Standard::SelectAll => edit("selection.select-all"),
        Standard::Minimize => {
            if let Some(w) = app.active_window() {
                w.minimize();
            }
        }
        Standard::Zoom => {
            if let Some(w) = app.active_window() {
                if w.is_maximized() {
                    w.unmaximize();
                } else {
                    w.maximize();
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accelerators_use_ctrl_and_gdk_key_names() {
        assert_eq!(accel(&Shortcut::primary(KeyName::Char('n'))), "<Control>n");
        assert_eq!(
            accel(&Shortcut::primary(KeyName::Char(','))),
            "<Control>comma"
        );
        assert_eq!(
            accel(&Shortcut::primary(KeyName::Up).alt()),
            "<Control><Alt>Up"
        );
        let mut s = Shortcut::primary(KeyName::Char('Z'));
        s.shift = true;
        assert_eq!(accel(&s), "<Control><Shift>z");
    }

    #[test]
    fn labels_become_action_names() {
        assert_eq!(slug("New Worktree…"), "new-worktree");
        assert_eq!(slug("Add Repository…"), "add-repository");
        assert_eq!(slug("Settings…"), "settings");
        assert_eq!(slug("Move Repository Up"), "move-repository-up");
    }

    #[test]
    fn mac_only_items_are_skipped() {
        assert!(standard(Standard::Services).is_none());
        assert!(standard(Standard::Hide).is_none());
        assert!(standard(Standard::Quit).is_some());
        assert!(standard(Standard::Copy).is_some());
    }
}
