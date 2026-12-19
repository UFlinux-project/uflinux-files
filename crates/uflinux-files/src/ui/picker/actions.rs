//! Request-local actions. No browser operations or application-wide accelerators.
use super::*;
use gtk::gdk::{Key, ModifierType};
impl Picker {
    pub(super) fn enable(&self, name: &str, on: bool) {
        if let Some(action) = self
            .window
            .lookup_action(name)
            .and_downcast::<gio::SimpleAction>()
        {
            action.set_enabled(on)
        }
    }

    pub(super) fn actions(self: &Rc<Self>) {
        for name in [
            "sidebar",
            "up",
            "back",
            "forward",
            "refresh",
            "search",
            "location",
            "grid",
            "list",
            "sort-name",
            "sort-size",
            "sort-kind",
            "sort-date",
            "preview",
            "expand",
            "properties",
            "copy-location",
            "choose",
            "confirm",
            "new-folder",
            "context-menu",
        ] {
            if name == "new-folder" && self.mode == Mode::Open {
                continue;
            }
            let action = gio::SimpleAction::new(name, None);
            let weak = Rc::downgrade(self);
            action.connect_activate(move |_, _| {
                if let Some(p) = weak.upgrade() {
                    p.activate(name)
                }
            });
            self.window.add_action(&action);
        }
        let weak = Rc::downgrade(self);
        self.sidebar.on_open(move |place| {
            if let Some(p) = weak.upgrade() {
                p.visit(place.location(), true)
            }
        });
        let weak = Rc::downgrade(self);
        self.computer.on_open(move |card| {
            if let Some(p) = weak.upgrade() {
                match card {
                    CardId::Device {
                        mountpoint: Some(path),
                        ..
                    }
                    | CardId::Local(path) => p.navigate(path),
                    _ => {}
                }
            }
        });
        let weak = Rc::downgrade(self);
        self.computer.on_shortcut(move |loc| {
            if let Some(p) = weak.upgrade() {
                p.visit(loc, true)
            }
        });
        let weak = Rc::downgrade(self);
        self.address.connect_activate(move |entry| {
            let Some(p) = weak.upgrade() else { return };
            let text = entry.text();
            let input = text
                .strip_prefix("~/")
                .map(|s| Location::file(paths::home().join(s)))
                .or_else(|| Location::parse(&text).ok());
            if let Some(loc) = input.filter(browser::allowed) {
                p.visit(loc, true)
            } else {
                entry.add_css_class("error");
                entry.set_tooltip_text(Some(&crate::tr(
                    "Enter an absolute path or a local file URI",
                )));
            }
        });
        let weak = Rc::downgrade(self);
        self.search.connect_search_changed(move |_| {
            if let Some(p) = weak.upgrade()
                && p.location_bar.visible_child_name().as_deref() == Some("search")
            {
                p.render()
            }
        });
        let weak = Rc::downgrade(self);
        self.preview.connect_show_sidebar_notify(move |_| {
            if let Some(p) = weak.upgrade() {
                p.refresh_preview()
            }
        });
        let weak = Rc::downgrade(self);
        self.view.install_headers(move |key| {
            if let Some(p) = weak.upgrade() {
                p.sort(key)
            }
        });
        let weak = Rc::downgrade(self);
        self.view.on_context(move |widget, target, x, y| {
            if let Some(p) = weak.upgrade() {
                if target.position().is_none() {
                    p.view.clear_selection();
                }
                p.context(Some((widget, x, y)));
            }
        });
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, state| {
            let Some(p) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if p.window.visible_dialog().is_some() || p.popup.is_visible() {
                return glib::Propagation::Proceed;
            }
            let ctrl = state.contains(ModifierType::CONTROL_MASK);
            let shift = state.contains(ModifierType::SHIFT_MASK);
            let alt = state.contains(ModifierType::ALT_MASK);
            let editing = gtk::prelude::GtkWindowExt::focus(&p.window)
                .is_some_and(|w| w.is::<gtk::Editable>());
            let action = match key {
                Key::Escape => {
                    if p.preview.is_collapsed() && p.preview.shows_sidebar() {
                        p.manual.set(None);
                        p.preview.set_show_sidebar(false)
                    } else if p.split.is_collapsed() && p.split.shows_sidebar() {
                        p.split.set_show_sidebar(false)
                    } else if p.location_bar.visible_child_name().as_deref() != Some("crumbs") {
                        p.close_entry()
                    } else {
                        p.finish(1, Options::new());
                    }
                    return glib::Propagation::Stop;
                }
                Key::Left if alt => "back",
                Key::Right if alt => "forward",
                Key::Up if alt => "up",
                Key::l if ctrl => "location",
                Key::f if ctrl => "search",
                Key::h if ctrl => "hidden",
                Key::N | Key::n if ctrl && shift => "new-folder",
                Key::_1 if ctrl => "grid",
                Key::_2 if ctrl => "list",
                Key::F9 => "sidebar",
                Key::F5 => "refresh",
                Key::space if ctrl && !editing => "expand",
                Key::space if !editing => "preview",
                Key::Return if alt && !editing => "properties",
                Key::Menu if !editing => "context-menu",
                Key::F10 if shift && !editing => "context-menu",
                _ => return glib::Propagation::Proceed,
            };
            if p.window.has_action(action) {
                ActionGroupExt::activate_action(&p.window, action, None);
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        self.window.add_controller(keys);
    }

    fn close_entry(self: &Rc<Self>) {
        self.location_bar.set_visible_child_name("crumbs");
        if !self.search.text().is_empty() {
            self.search.set_text("");
            self.render();
        }
        self.view.focus_listing();
    }

    fn activate(self: &Rc<Self>, name: &str) {
        match name {
            "sidebar" => self.split.set_show_sidebar(!self.split.shows_sidebar()),
            "up" => {
                let parent = self.location.borrow().parent();
                if let Some(parent) = parent {
                    self.visit(parent, true)
                }
            }
            "back" | "forward" => {
                let loc = if name == "back" {
                    self.history.borrow_mut().go_back()
                } else {
                    self.history.borrow_mut().go_forward()
                };
                if let Some(loc) = loc {
                    self.visit(loc, false)
                }
            }
            "refresh" => {
                super::super::devices::invalidate();
                if let Some(readers) = self.readers.borrow().as_ref() {
                    readers.clear_listings();
                }
                let loc = self.location.borrow().clone();
                if loc == Location::computer() {
                    self.discover()
                }
                self.visit(loc, false)
            }
            "search" => {
                if self.location_bar.visible_child_name().as_deref() == Some("search") {
                    self.close_entry()
                } else {
                    self.location_bar.set_visible_child_name("search");
                    self.search.grab_focus();
                }
            }
            "location" => {
                self.close_entry();
                self.address
                    .set_text(&window::address_text(&self.location.borrow()));
                self.location_bar.set_visible_child_name("address");
                self.address.grab_focus();
                self.address.select_region(0, -1);
            }
            "grid" => self.view.set_mode(ViewMode::Grid),
            "list" => self.view.set_mode(ViewMode::List),
            "preview" => {
                let show = !self.preview.shows_sidebar();
                self.manual.set(Some(show));
                if show && self.split.is_collapsed() {
                    self.split.set_show_sidebar(false);
                }
                self.preview.set_show_sidebar(show);
            }
            "expand" => self.expand(),
            "new-folder" => self.new_folder(),
            "confirm" => self.accept(),
            "properties" => {
                if let [entry] = self.view.selected().as_slice() {
                    let weak = Rc::downgrade(self);
                    super::super::props::show(
                        self.window.upcast_ref(),
                        &self.queue.handle(),
                        entry,
                        &self.thumbs,
                        move |loc| {
                            if let Some(p) = weak.upgrade() {
                                p.visit(loc, true);
                            }
                        },
                    )
                }
            }
            "copy-location" => {
                if let [entry] = self.view.selected().as_slice() {
                    self.window
                        .clipboard()
                        .set_text(&window::address_text(&entry.location))
                }
            }
            "choose" => {
                let selected = self.view.selected();
                if let [e] = selected.as_slice()
                    && e.kind.is_dir()
                {
                    self.visit(e.location.clone(), true)
                } else if self.mode == Mode::Save
                    && let [e] = selected.as_slice()
                {
                    self.name.set_text(&e.name)
                } else {
                    self.accept()
                }
            }
            "context-menu" => self.context(None),
            _ => {
                let mut key = self.view.sort_key();
                let field = match name {
                    "sort-size" => SortField::Size,
                    "sort-kind" => SortField::Kind,
                    "sort-date" => SortField::Modified,
                    _ => SortField::Name,
                };
                key.descending = if field == key.field {
                    !key.descending
                } else {
                    matches!(field, SortField::Size | SortField::Modified)
                };
                key.field = field;
                self.sort(key);
            }
        }
    }

    pub(super) fn sort(self: &Rc<Self>, key: ufm_core::sort::SortKey) {
        self.view.set_sort_key(key);
        // An in-flight read or sort will pick up the latest key on completion.
        if self.read.get().is_some() || !self.valid_dir.get() {
            return;
        }
        self.stop_filter();
        self.valid_dir.set(false);
        self.loading.set(true);
        self.update_accept();
        let read = ReadId::new();
        self.read.set(Some(read));
        self.read_sort.set(key);
        let location = self.location.borrow().clone();
        let mut entries = self.entries.take();
        let cancel = self.cancel_read.borrow().clone();
        let handle = self.queue.handle();
        gio::spawn_blocking(move || {
            ufm_core::sort::sort_entries(&mut entries, key);
            if !cancel.is_cancelled() {
                handle.send(Event::Finished {
                    read,
                    location,
                    entries,
                    hints: None,
                });
            }
        });
    }

    fn context(&self, spot: Option<(&gtk::Widget, f64, f64)>) {
        let menu = gio::Menu::new();
        let add = |name, action, icon| menu.append_item(&popup::menu_item(name, action, icon));
        let selected = self.view.selected();
        if selected.is_empty() {
            if self.mode != Mode::Open && self.location.borrow().is_real() {
                add("New Folder", "win.new-folder", "folder-new-symbolic")
            }
            add("Show Hidden Files", "win.hidden", "view-reveal-symbolic");
            add("Refresh", "win.refresh", "view-refresh-symbolic");
        } else {
            if selected.len() == 1 || self.accept.is_sensitive() {
                let folder = selected.len() == 1 && selected[0].kind.is_dir();
                add(
                    if folder {
                        super::super::window::mark("Open Folder")
                    } else {
                        "Select"
                    },
                    "win.choose",
                    "document-open-symbolic",
                );
            }
            if selected.len() == 1 && selected[0].kind.is_dir() && self.mode == Mode::Folder {
                add("Select Folder", "win.confirm", "object-select-symbolic");
            }
            if selected.len() == 1 {
                add("Preview", "win.expand", "view-fullscreen-symbolic");
                add("Copy Location", "win.copy-location", "edit-copy-symbolic");
                add(
                    "Properties",
                    "win.properties",
                    "document-properties-symbolic",
                );
            } else {
                add("Preview", "win.preview", "view-reveal-symbolic")
            }
        }
        self.popup.show_model(self.window.upcast_ref(), &menu, spot);
    }

    pub(super) fn inspector(&self) -> &Inspector {
        self.inspector.get_or_init(|| {
            let inspector = Inspector::with_action(self.automatic.clone());
            self.preview.set_sidebar(Some(inspector.widget()));
            inspector
        })
    }

    fn expanded(&self) -> bool {
        self.inspector.get().is_some_and(|p| p.expanded.get())
    }

    pub(super) fn sync_preview(&self) {
        let show = self.view.selected_count() > 0
            && self.manual.get().unwrap_or_else(|| {
                self.automatic
                    .state()
                    .and_then(|v| v.get::<bool>())
                    .unwrap_or(false)
                    && !self.preview.is_collapsed()
            });
        if self.expanded() || self.preview.shows_sidebar() == show {
            self.refresh_preview();
        } else {
            self.preview.set_show_sidebar(show);
        }
    }

    pub(super) fn refresh_preview(&self) {
        let w = self.window.upcast_ref();
        if self.preview.shows_sidebar() || self.expanded() {
            self.inspector().show_entries(
                w,
                &self.queue.handle(),
                &self.thumbs,
                &self.view.selected(),
            )
        } else {
            if let Some(inspector) = self.inspector.get() {
                inspector.clear(w)
            }
        }
    }

    fn expand(self: &Rc<Self>) {
        if self.view.selected_count() != 1 || self.inspector().expanded.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        let close = weak.clone();
        if !self.preview.shows_sidebar() {
            self.refresh_preview()
        }
        self.inspector().expand(
            self.window.upcast_ref(),
            false,
            move |next| {
                if let Some(p) = weak.upgrade() {
                    p.view.step(next)
                }
            },
            move || {
                if let Some(p) = close.upgrade() {
                    p.inspector().expanded.set(false);
                    if !p.preview.shows_sidebar() {
                        p.refresh_preview();
                    }
                }
            },
        );
    }
}
