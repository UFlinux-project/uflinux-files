//! FileChooser UI for the UFLinux portal. The portal frontend exports selected
//! documents to its sandbox; this process only returns the user's selection.
mod actions;
mod browser;
use super::{
    computer::{self, CardId, ComputerView},
    job::{Event, Queue, ReadId},
    panel::{Panel, Place},
    popup::{self, Popup},
    preview::Inspector,
    thumb::Pipeline,
    view::View,
    window::{self, History},
};
use adw::prelude::*;

use glib::variant::{ObjectPath, ToVariant};

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use ufm_core::{
    Location, Starred,
    config::{Bookmarks, Preferences, ViewMode},
    entry::Entry,
    location::VirtualDir,
    paths,
    sort::SortField,
};
use ufm_vfs::{Cancel, Readers};

const BACKEND: &str = "org.freedesktop.impl.portal.desktop.uflinux";
const PATH: &str = "/org/uflinux/Files/Picker";
const XML: &str = r#"<node><interface name="org.uflinux.Files.Picker1">
<method name="OpenFile"><arg type="o" direction="in"/><arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="a{sv}" direction="in"/><arg type="u" direction="out"/><arg type="a{sv}" direction="out"/></method>
<method name="SaveFile"><arg type="o" direction="in"/><arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="a{sv}" direction="in"/><arg type="u" direction="out"/><arg type="a{sv}" direction="out"/></method>
<method name="SaveFiles"><arg type="o" direction="in"/><arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="a{sv}" direction="in"/><arg type="u" direction="out"/><arg type="a{sv}" direction="out"/></method>
<method name="Cancel"><arg type="o" direction="in"/></method>
</interface></node>"#;

type Options = HashMap<String, glib::Variant>;
type Filter = (String, Vec<(u32, String)>);
type Choice = (String, String, Vec<(String, String)>, String);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Open,
    Folder,
    Save,
    SaveMany,
}

mod application {
    use super::*;
    use adw::subclass::prelude::*;

    #[derive(Default)]
    pub struct Application {
        service: RefCell<Option<Service>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Application {
        const NAME: &'static str = "UfmApplication";
        type Type = super::Application;
        type ParentType = adw::Application;
    }

    impl ObjectImpl for Application {}
    impl GtkApplicationImpl for Application {}
    impl AdwApplicationImpl for Application {}

    impl ApplicationImpl for Application {
        fn dbus_register(
            &self,
            connection: &gio::DBusConnection,
            path: &str,
        ) -> Result<(), glib::Error> {
            self.parent_dbus_register(connection, path)?;
            let app = self.obj();
            // The object must already exist when GApplication acquires its name
            // and D-Bus forwards the pending activation request.
            let service = Service::register(app.upcast_ref(), connection.clone())?;
            self.service.replace(Some(service));
            Ok(())
        }

        fn dbus_unregister(&self, connection: &gio::DBusConnection, path: &str) {
            self.service.take();
            self.parent_dbus_unregister(connection, path);
        }
    }
}

glib::wrapper! {
    pub struct Application(ObjectSubclass<application::Application>)
        @extends adw::Application, gtk::Application, gio::Application,
        @implements gio::ActionGroup, gio::ActionMap;
}

struct Service {
    connection: gio::DBusConnection,
    registration: Option<gio::RegistrationId>,
    desktop_menu: Option<gio::RegistrationId>,
    _subscription: gio::SignalSubscription,
    requests: Rc<RefCell<HashMap<String, Rc<Picker>>>>,
}

impl Service {
    fn register(
        app: &adw::Application,
        connection: gio::DBusConnection,
    ) -> Result<Self, glib::Error> {
        let requests = Rc::new(RefCell::new(HashMap::<String, Rc<Picker>>::new()));
        let subscription = connection.subscribe_to_signal(
            Some("org.freedesktop.DBus"),
            Some("org.freedesktop.DBus"),
            Some("NameOwnerChanged"),
            Some("/org/freedesktop/DBus"),
            Some(BACKEND),
            gio::DBusSignalFlags::NONE,
            {
                let requests = Rc::downgrade(&requests);
                move |signal| {
                    let Some((_, previous, _)) =
                        signal.parameters.get::<(String, String, String)>()
                    else {
                        return;
                    };
                    if let Some(requests) = requests.upgrade() {
                        let pickers: Vec<_> = requests
                            .borrow()
                            .values()
                            .filter(|picker| picker.owner == previous)
                            .cloned()
                            .collect();
                        for picker in pickers {
                            picker.finish(2, Options::new());
                        }
                    }
                }
            },
        );
        let desktop_menu = super::window::desktop_menu::register(app, &connection)?;
        let info = gio::DBusNodeInfo::for_xml(XML)?;
        let app = app.downgrade();
        let weak = Rc::downgrade(&requests);
        let registration = connection
            .register_object(PATH, &info.interfaces()[0])
            .method_call(
                move |connection, sender, _, _, method, parameters, invocation| {
                    let owner = connection
                        .call_sync(
                            Some("org.freedesktop.DBus"),
                            "/org/freedesktop/DBus",
                            "org.freedesktop.DBus",
                            "GetNameOwner",
                            Some(&(BACKEND,).to_variant()),
                            None,
                            gio::DBusCallFlags::NO_AUTO_START,
                            1000,
                            gio::Cancellable::NONE,
                        )
                        .ok()
                        .and_then(|value| value.get::<(String,)>())
                        .map(|(owner,)| owner);
                    let Some(owner) = owner.filter(|owner| Some(owner.as_str()) == sender) else {
                        invocation.return_dbus_error(
                            "org.freedesktop.DBus.Error.AccessDenied",
                            "Only the UFlinux portal can use the picker",
                        );
                        return;
                    };
                    let (Some(app), Some(requests)) = (app.upgrade(), weak.upgrade()) else {
                        reply(invocation, 2, Options::new());
                        return;
                    };
                    let handle = parameters.child_get::<ObjectPath>(0);
                    if method == "Cancel" {
                        let picker = requests.borrow().get(handle.as_str()).cloned();
                        if let Some(picker) = picker.filter(|p| p.owner == owner) {
                            picker.finish(2, Options::new());
                        }
                        invocation.return_value(Some(&().to_variant()));
                        return;
                    }
                    if requests.borrow().len() >= 16
                        || requests.borrow().contains_key(handle.as_str())
                    {
                        reply(invocation, 2, Options::new());
                        return;
                    }
                    let Some((_, app_id, parent, title, options)) =
                        parameters.get::<(ObjectPath, String, String, String, Options)>()
                    else {
                        reply(invocation, 2, Options::new());
                        return;
                    };
                    let mode = match method {
                        "OpenFile" if option::<bool>(&options, "directory").unwrap_or(false) => {
                            Mode::Folder
                        }
                        "OpenFile" => Mode::Open,
                        "SaveFile" => Mode::Save,
                        "SaveFiles" => Mode::SaveMany,
                        _ => {
                            reply(invocation, 2, Options::new());
                            return;
                        }
                    };
                    let files = option::<Vec<Vec<u8>>>(&options, "files").unwrap_or_default();
                    let files = files
                        .into_iter()
                        .map(|name| file_bytes(name).filter(|name| basename(name)))
                        .collect::<Option<Vec<_>>>();
                    let Some(files) = files.filter(|files| {
                        mode != Mode::SaveMany || (1..=1024).contains(&files.len())
                    }) else {
                        reply(invocation, 2, Options::new());
                        return;
                    };
                    let release = Rc::downgrade(&requests);
                    let id = handle.as_str().to_string();
                    let key = id.clone();
                    let picker = Picker::new(
                        &app,
                        owner,
                        mode,
                        &app_id,
                        &parent,
                        &title,
                        options,
                        files,
                        move |code, values| {
                            if let Some(requests) = release.upgrade() {
                                requests.borrow_mut().remove(&key);
                            }
                            reply(invocation, code, values);
                        },
                    );
                    requests.borrow_mut().insert(id, picker);
                },
            )
            .build()?;
        Ok(Self {
            connection,
            registration: Some(registration),
            desktop_menu: Some(desktop_menu),
            _subscription: subscription,
            requests,
        })
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        let pickers: Vec<_> = self.requests.borrow().values().cloned().collect();
        for picker in pickers {
            picker.finish(2, Options::new());
        }
        if let Some(menu) = self.desktop_menu.take() {
            let _ = self.connection.unregister_object(menu);
        }
        if let Some(registration) = self.registration.take() {
            let _ = self.connection.unregister_object(registration);
        }
    }
}

fn reply(invocation: gio::DBusMethodInvocation, code: u32, results: Options) {
    invocation.return_value(Some(&(code, results).to_variant()));
}

type Finish = Box<dyn FnOnce(u32, Options)>;

struct Picker {
    owner: String,
    window: adw::ApplicationWindow,
    view: View,
    readers: RefCell<Option<std::sync::Arc<Readers>>>,
    mode: Mode,
    multiple: bool,
    path: RefCell<PathBuf>,
    address: gtk::Entry,
    name: gtk::Entry,
    accept: gtk::Button,
    error: gtk::Label,
    patterns: Vec<(Filter, gtk::FileFilter)>,
    filter: gtk::DropDown,
    choices: Vec<ChoiceField>,
    show_hidden: gio::SimpleAction,
    hidden: Cell<bool>,
    history: RefCell<History>,
    location: RefCell<Location>,
    queue: Queue,
    read: Cell<Option<ReadId>>,
    read_sort: Cell<ufm_core::sort::SortKey>,
    cancel_read: RefCell<Cancel>,
    filter_task: RefCell<Option<glib::SourceId>>,
    thumbs: Pipeline,
    split: adw::OverlaySplitView,
    sidebar: Panel,
    places: RefCell<Vec<Place>>,
    preview: adw::OverlaySplitView,
    devices: RefCell<Option<super::devices::Subscription>>,
    inspector: std::cell::OnceCell<Inspector>,
    automatic: gio::SimpleAction,
    manual: Cell<Option<bool>>,
    stage: gtk::Stack,
    computer: ComputerView,
    popup: Rc<Popup>,
    location_bar: gtk::Stack,
    crumbs: gtk::Box,
    search: gtk::SearchEntry,
    initial_file: RefCell<Option<PathBuf>>,
    revision: Cell<u64>,
    files: Vec<OsString>,
    entries: RefCell<Vec<Entry>>,
    generation: Cell<u64>,
    loading: Cell<bool>,
    valid_dir: Cell<bool>,
    checking: Cell<bool>,
    finish: RefCell<Option<Finish>>,
}

enum ChoiceField {
    Toggle(String, gtk::CheckButton),
    Menu(String, Vec<String>, gtk::DropDown),
}

impl Picker {
    #[allow(clippy::too_many_arguments)]
    fn new(
        app: &adw::Application,
        owner: String,
        mode: Mode,
        app_id: &str,
        parent: &str,
        title: &str,
        options: Options,
        files: Vec<OsString>,
        finish: impl FnOnce(u32, Options) + 'static,
    ) -> Rc<Self> {
        let current_file = option::<Vec<u8>>(&options, "current_file")
            .and_then(file_bytes)
            .map(PathBuf::from);
        let folder = option::<Vec<u8>>(&options, "current_folder")
            .and_then(file_bytes)
            .map(PathBuf::from)
            .or_else(|| {
                current_file
                    .as_deref()
                    .and_then(Path::parent)
                    .map(Path::to_path_buf)
            })
            .filter(|p| p.is_absolute())
            .unwrap_or_else(paths::home);
        let name = gtk::Entry::builder()
            .placeholder_text(crate::tr("File name"))
            .activates_default(true)
            .hexpand(true)
            .build();
        if let Some(filename) = option::<String>(&options, "current_name").or_else(|| {
            current_file
                .as_deref()
                .and_then(Path::file_name)
                .map(|name| name.to_string_lossy().into_owned())
        }) {
            name.set_text(&filename);
        }
        let default_title = match mode {
            Mode::Open => super::window::mark("Open Files"),
            Mode::Folder => super::window::mark("Select Folder"),
            Mode::Save | Mode::SaveMany => super::window::mark("Save Files"),
        };
        let title = if title.is_empty() {
            crate::tr(default_title)
        } else {
            title.to_string()
        };
        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title(&title)
            .default_width(1040)
            .default_height(680)
            .modal(option(&options, "modal").unwrap_or(true))
            .build();
        if let Some(token) = option::<String>(&options, "activation_token") {
            window.set_startup_id(&token);
        }
        let sidebar_bar = adw::ToolbarView::new();
        let header = adw::HeaderBar::builder()
            .show_start_title_buttons(false)
            .show_end_title_buttons(false)
            .build();
        let subtitle = if app_id.is_empty() {
            crate::tr("UFlinux Files")
        } else {
            app_id.to_string()
        };
        let identity = adw::WindowTitle::new(&title, &subtitle);
        identity.set_tooltip_text(Some(&format!("{title}\n{subtitle}")));
        header.set_title_widget(Some(&identity));
        window.update_property(&[gtk::accessible::Property::Description(&subtitle)]);
        let cancel = gtk::Button::with_mnemonic(&crate::tr("_Cancel"));
        let label = option::<String>(&options, "accept_label").unwrap_or_else(|| match mode {
            Mode::Open => crate::tr("_Open"),
            Mode::Folder => crate::tr("_Select"),
            _ => crate::tr("_Save"),
        });
        let accept = gtk::Button::with_mnemonic(&label);
        accept.add_css_class("suggested-action");
        sidebar_bar.add_top_bar(&header);

        let prefs = Preferences::load(&Preferences::path()).unwrap_or_default();
        let multiple = matches!(mode, Mode::Open | Mode::Folder)
            && option(&options, "multiple").unwrap_or(false);
        let thumbs = Pipeline::new();
        let recipient = Rc::new(RefCell::new(std::rc::Weak::<Picker>::new()));
        let target = recipient.clone();
        let queue = Queue::new(move |event| {
            if let Some(p) = target.borrow().upgrade() {
                p.event(event)
            }
        })
        .expect("picker event queue");
        thumbs.set_handle(queue.handle());
        thumbs.set_enabled(prefs.thumbnails);
        let view = View::with_selection(
            prefs.sort_for(&Location::file(folder.clone())),
            thumbs.clone(),
            multiple,
        );
        view.set_mode(if prefs.view_mode == ViewMode::Grid {
            ViewMode::Grid
        } else {
            ViewMode::List
        });
        let popup = Popup::install(window.upcast_ref());
        let sidebar = Panel::picker();
        let computer = ComputerView::picker();
        let places = Place::with_bookmarks(
            &Bookmarks::load(&Bookmarks::path())
                .unwrap_or_default()
                .items,
        )
        .into_iter()
        .filter(|place| {
            matches!(place, Place::Computer | Place::Recent | Place::Starred)
                || place.location().is_real() && browser::allowed(&place.location())
        })
        .collect::<Vec<_>>();
        sidebar.set_places(places.clone());
        sidebar_bar.set_content(Some(sidebar.widget()));
        let split = adw::OverlaySplitView::builder()
            .sidebar(&sidebar_bar)
            .min_sidebar_width(180.)
            .max_sidebar_width(280.)
            .sidebar_width_fraction(0.23)
            .build();
        let automatic = super::preview::automatic_action();
        let stage = gtk::Stack::builder()
            .hexpand(true)
            .vexpand(true)
            .hhomogeneous(false)
            .vhomogeneous(false)
            .build();
        stage.add_named(view.widget(), Some("files"));
        stage.add_named(computer.widget(), Some("computer"));
        let preview = adw::OverlaySplitView::builder()
            .content(&stage)
            .sidebar_position(gtk::PackType::End)
            .min_sidebar_width(260.)
            .max_sidebar_width(460.)
            .sidebar_width_fraction(0.34)
            .show_sidebar(false)
            .pin_sidebar(true)
            .build();
        let browser = adw::ToolbarView::new();
        browser.set_content(Some(&preview));
        split.set_content(Some(&browser));
        let bar = adw::HeaderBar::builder()
            .show_start_title_buttons(false)
            .show_end_title_buttons(false)
            .build();
        let navigation = gtk::Box::new(gtk::Orientation::Horizontal, 3);
        let controls = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        controls.set_hexpand(true);
        controls.append(&navigation);
        controls.append(&cancel);
        controls.append(&accept);
        bar.set_title_widget(Some(&controls));
        let nav = |icon: &str, label: &str, action: &str| {
            let button = gtk::Button::from_icon_name(icon);
            let label = crate::tr(label);
            button.set_tooltip_text(Some(&label));
            button.update_property(&[gtk::accessible::Property::Label(&label)]);
            button.set_action_name(Some(action));
            navigation.append(&button);
            button
        };
        let back = nav(
            "go-previous-symbolic",
            super::window::mark("Back (Alt+Left)"),
            "win.back",
        );
        let forward = nav(
            "go-next-symbolic",
            super::window::mark("Forward (Alt+Right)"),
            "win.forward",
        );
        nav(
            "sidebar-show-symbolic",
            super::window::mark("Toggle Sidebar (F9)"),
            "win.sidebar",
        );
        let address = gtk::Entry::builder()
            .hexpand(true)
            .placeholder_text(crate::tr("Folder location"))
            .build();
        address.set_width_chars(8);
        let search = gtk::SearchEntry::builder()
            .hexpand(true)
            .placeholder_text(crate::tr("Search this folder"))
            .build();
        search.set_width_chars(8);
        let crumbs = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        crumbs.add_css_class("ufm-path");
        let location_bar = gtk::Stack::builder()
            .hexpand(true)
            .hhomogeneous(false)
            .build();
        location_bar.add_named(&crumbs, Some("crumbs"));
        location_bar.add_named(&address, Some("address"));
        location_bar.add_named(&search, Some("search"));
        navigation.append(&location_bar);
        let up = nav(
            "go-up-symbolic",
            super::window::mark("Parent Folder (Alt+Up)"),
            "win.up",
        );
        let find = nav(
            "system-search-symbolic",
            super::window::mark("Search (Ctrl+F)"),
            "win.search",
        );
        window.add_action(&automatic);
        let menu = gio::Menu::new();
        for (text, action, icon) in [
            (
                super::window::mark("Grid View"),
                "win.grid",
                "view-grid-symbolic",
            ),
            (
                super::window::mark("List View"),
                "win.list",
                "view-list-symbolic",
            ),
            (
                super::window::mark("Sort by Name"),
                "win.sort-name",
                "view-sort-ascending-symbolic",
            ),
            (
                super::window::mark("Sort by Size"),
                "win.sort-size",
                "view-sort-descending-symbolic",
            ),
            (
                super::window::mark("Sort by Type"),
                "win.sort-kind",
                "view-sort-ascending-symbolic",
            ),
            (
                super::window::mark("Sort by Date"),
                "win.sort-date",
                "view-sort-descending-symbolic",
            ),
            (
                super::window::mark("Automatic Preview"),
                "win.automatic-preview",
                "view-reveal-symbolic",
            ),
            (
                super::window::mark("Show Hidden Files"),
                "win.hidden",
                "view-reveal-symbolic",
            ),
            (
                super::window::mark("Refresh"),
                "win.refresh",
                "view-refresh-symbolic",
            ),
        ] {
            menu.append_item(&popup::menu_item(text, action, icon));
        }
        let menu_button = gtk::MenuButton::builder()
            .menu_model(&menu)
            .icon_name("view-more-symbolic")
            .tooltip_text(crate::tr("View and Sort"))
            .build();
        navigation.append(&menu_button);
        let new_folder = (mode != Mode::Open).then(|| {
            nav(
                "folder-new-symbolic",
                super::window::mark("New Folder (Ctrl+Shift+N)"),
                "win.new-folder",
            )
        });
        let overflow = gio::Menu::new();
        menu.prepend_section(None, &overflow);
        browser.add_top_bar(&bar);
        window.connect_realize({
            let split = split.downgrade();
            let preview = preview.downgrade();
            move |w| {
                let (Some(surface), Some(split), Some(preview)) =
                    (w.surface(), split.upgrade(), preview.upgrade())
                else {
                    return;
                };
                let (split, preview, up) = (split.downgrade(), preview.downgrade(), up.downgrade());
                let (back, forward, find, new_folder, overflow) = (
                    back.clone(),
                    forward.clone(),
                    find.clone(),
                    new_folder.clone(),
                    overflow.clone(),
                );
                surface.connect_layout(move |_, width, _| {
                    if let (Some(s), Some(p), Some(u)) =
                        (split.upgrade(), preview.upgrade(), up.upgrade())
                    {
                        s.set_collapsed(width < 810);
                        p.set_collapsed(width < 990);
                        // Move secondary controls into the menu only on
                        // breakpoint changes, without reparenting the address.
                        let compact = width < 900;
                        let narrow = width < 640;
                        if gtk::prelude::WidgetExt::get_visible(&u) == compact
                            || gtk::prelude::WidgetExt::get_visible(&back) == narrow
                        {
                            u.set_visible(!compact);
                            if let Some(b) = new_folder.as_ref() {
                                b.set_visible(!compact)
                            }
                            back.set_visible(!narrow);
                            forward.set_visible(!narrow);
                            find.set_visible(!narrow);
                            overflow.remove_all();
                            if narrow {
                                for (label, action, icon) in [
                                    ("Back", "win.back", "go-previous-symbolic"),
                                    ("Forward", "win.forward", "go-next-symbolic"),
                                    ("Search", "win.search", "system-search-symbolic"),
                                ] {
                                    overflow.append_item(&popup::menu_item(label, action, icon));
                                }
                            }
                            if compact {
                                overflow.append_item(&popup::menu_item(
                                    "Parent Folder",
                                    "win.up",
                                    "go-up-symbolic",
                                ));
                                if new_folder.is_some() {
                                    overflow.append_item(&popup::menu_item(
                                        "New Folder",
                                        "win.new-folder",
                                        "folder-new-symbolic",
                                    ));
                                }
                            }
                        }
                    }
                });
            }
        });
        let show_hidden =
            gio::SimpleAction::new_stateful("hidden", None, &prefs.show_hidden.to_variant());
        window.add_action(&show_hidden);
        let bottom = gtk::Box::new(gtk::Orientation::Vertical, 6);
        bottom.set_margin_start(8);
        bottom.set_margin_end(8);
        bottom.set_margin_top(8);
        bottom.set_margin_bottom(8);
        if mode == Mode::SaveMany {
            let count = files.len();
            let text = crate::trn(
                "Save {count} file in the current folder",
                "Save {count} files in the current folder",
                count,
            );
            let info = gtk::Label::builder()
                .label(text)
                .xalign(0.)
                .wrap(true)
                .build();
            info.add_css_class("dim-label");
            bottom.append(&info);
        }
        if mode == Mode::Save {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            let label = gtk::Label::with_mnemonic(&crate::tr("File _name"));
            label.set_mnemonic_widget(Some(&name));
            row.append(&label);
            row.append(&name);
            bottom.append(&row);
        }
        let patterns = option::<Vec<Filter>>(&options, "filters")
            .unwrap_or_default()
            .into_iter()
            .take(64)
            .map(|filter| {
                let widget = gtk::FileFilter::new();
                for (kind, rule) in &filter.1 {
                    match kind {
                        0 => widget.add_pattern(rule),
                        1 => widget.add_mime_type(rule),
                        _ => {}
                    }
                }
                (filter, widget)
            })
            .collect::<Vec<_>>();
        let names: Vec<_> = patterns
            .iter()
            .map(|(filter, _)| filter.0.as_str())
            .collect();
        let filter = gtk::DropDown::from_strings(&names);
        filter.set_hexpand(true);
        let default = option::<Filter>(&options, "current_filter");
        filter.set_selected(
            patterns
                .iter()
                .position(|(filter, _)| Some(filter) == default.as_ref())
                .unwrap_or(0) as u32,
        );
        if !patterns.is_empty() {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            row.append(&gtk::Label::new(Some(&crate::tr("File type"))));
            row.append(&filter);
            bottom.append(&row);
        }
        let extras = gtk::Box::new(gtk::Orientation::Vertical, 8);
        let choices: Vec<_> = option::<Vec<Choice>>(&options, "choices")
            .unwrap_or_default()
            .into_iter()
            .take(32)
            .map(|(key, label, values, active)| {
                if values.is_empty() {
                    let button = gtk::CheckButton::with_label(&label);
                    button.set_active(active == "true");
                    extras.append(&button);
                    ChoiceField::Toggle(key, button)
                } else {
                    let labels: Vec<_> = values.iter().map(|(_, label)| label.as_str()).collect();
                    let menu = gtk::DropDown::from_strings(&labels);
                    menu.set_selected(
                        values
                            .iter()
                            .position(|(key, _)| key == &active)
                            .unwrap_or(0) as u32,
                    );
                    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
                    row.append(&gtk::Label::new(Some(&label)));
                    row.append(&menu);
                    extras.append(&row);
                    ChoiceField::Menu(key, values.into_iter().map(|(key, _)| key).collect(), menu)
                }
            })
            .collect();
        if !choices.is_empty() {
            let scroll = gtk::ScrolledWindow::builder()
                .child(&extras)
                .propagate_natural_height(true)
                .max_content_height(320)
                .min_content_width(260)
                .build();
            let popover = gtk::Popover::builder().child(&scroll).build();
            bottom.append(
                &gtk::MenuButton::builder()
                    .label(crate::tr("Options"))
                    .popover(&popover)
                    .halign(gtk::Align::Start)
                    .build(),
            );
        }
        let error = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .visible(false)
            .build();
        error.add_css_class("error");
        bottom.set_visible(
            matches!(mode, Mode::Save | Mode::SaveMany)
                || !patterns.is_empty()
                || !choices.is_empty(),
        );
        browser.add_bottom_bar(&bottom);
        browser.add_top_bar(&error);
        window.set_content(Some(&split));
        window.set_default_widget(Some(&accept));
        let picker = Rc::new(Self {
            owner,
            window,
            view,
            readers: RefCell::new(Some(std::sync::Arc::new(Readers::local_only()))),
            mode,
            multiple,
            hidden: Cell::new(prefs.show_hidden),
            history: RefCell::default(),
            location: RefCell::new(Location::file(folder.clone())),
            queue,
            read: Cell::new(None),
            read_sort: Cell::default(),
            cancel_read: RefCell::default(),
            filter_task: RefCell::default(),
            split,
            sidebar,
            places: RefCell::new(places),
            thumbs,
            preview,
            devices: Default::default(),
            inspector: Default::default(),
            automatic,
            manual: Cell::new(None),
            stage,
            computer,
            popup,
            location_bar,
            crumbs,
            search,
            initial_file: RefCell::new(current_file),
            revision: Cell::new(0),
            path: RefCell::new(folder.clone()),
            address,
            name,
            accept,
            error,
            patterns,
            filter,
            choices,
            show_hidden,
            files,
            entries: RefCell::new(Vec::new()),
            generation: Cell::new(0),
            loading: Cell::new(false),
            valid_dir: Cell::new(false),
            checking: Cell::new(false),
            finish: RefCell::new(Some(Box::new(finish))),
        });
        recipient.replace(Rc::downgrade(&picker));
        picker.wire(cancel);
        picker.actions();
        picker.discover();
        super::css::install();
        if let Some(parent) = parent
            .strip_prefix("wayland:")
            .filter(|handle| !handle.is_empty())
        {
            WidgetExt::realize(&picker.window);
            if let Some(surface) = picker
                .window
                .surface()
                .and_downcast::<gdk4_wayland::WaylandToplevel>()
            {
                surface.set_transient_for_exported(parent);
            }
        }
        picker.navigate(folder);
        picker.window.present();
        if mode == Mode::Save {
            picker.name.grab_focus();
        }
        picker
    }

    fn wire(self: &Rc<Self>, cancel: gtk::Button) {
        let weak = Rc::downgrade(self);
        cancel.connect_clicked(move |_| {
            if let Some(p) = weak.upgrade() {
                p.finish(1, Options::new());
            }
        });
        let weak = Rc::downgrade(self);
        self.window.connect_close_request(move |_| {
            if let Some(p) = weak.upgrade() {
                p.finish(1, Options::new());
            }
            glib::Propagation::Stop
        });
        let weak = Rc::downgrade(self);
        self.view.on_activate(move |row| {
            if let Some(p) = weak.upgrade() {
                let entry = row.entry();
                if let Some(path) = entry.location.as_path() {
                    if entry.kind.is_dir() {
                        p.navigate(path.to_path_buf());
                    } else if p.mode == Mode::Save {
                        p.name.set_text(&entry.name);
                    } else if p.mode == Mode::Open {
                        p.accept();
                    }
                }
            }
        });
        let weak = Rc::downgrade(self);
        self.automatic.connect_state_notify(move |_| {
            if let Some(p) = weak.upgrade() {
                p.manual.set(None);
                p.sync_preview();
            }
        });
        let weak = Rc::downgrade(self);
        self.preview.connect_collapsed_notify(move |_| {
            if let Some(p) = weak.upgrade() {
                p.manual.set(None);
                p.sync_preview();
            }
        });
        let weak = Rc::downgrade(self);
        self.view.on_selection(move || {
            if let Some(p) = weak.upgrade() {
                p.update_accept();
                if p.manual.get() == Some(false) || p.view.selected_count() == 0 {
                    p.manual.set(None);
                }
                p.sync_preview();
            }
        });
        let weak = Rc::downgrade(self);
        self.name.connect_changed(move |_| {
            if let Some(p) = weak.upgrade() {
                p.revision.set(p.revision.get().wrapping_add(1));
                p.update_accept();
            }
        });
        let weak = Rc::downgrade(self);
        self.accept.connect_clicked(move |_| {
            if let Some(p) = weak.upgrade() {
                p.accept();
            }
        });
        let weak = Rc::downgrade(self);
        self.filter.connect_selected_notify(move |_| {
            if let Some(p) = weak.upgrade() {
                p.render();
            }
        });
        let weak = Rc::downgrade(self);
        self.show_hidden.connect_activate(move |action, _| {
            if let Some(p) = weak.upgrade() {
                let show = !p.hidden.get();
                action.set_state(&show.to_variant());
                p.hidden.set(show);
                p.render();
            }
        });
    }

    fn update_accept(&self) {
        let selected = self.view.selected();
        let real = self.location.borrow().is_real();
        let valid = match self.mode {
            Mode::Open | Mode::Folder => {
                let folder = self.mode == Mode::Folder;
                if selected.is_empty() {
                    folder && real
                } else {
                    (self.multiple || selected.len() == 1)
                        && selected.iter().all(|e| {
                            e.kind.is_dir() == folder
                                && e.location.is_real()
                                && e.location.as_path().is_some_and(Path::is_absolute)
                        })
                }
            }
            Mode::Save => real && basename(OsStr::new(self.name.text().as_str())),
            Mode::SaveMany => real,
        };
        let ready = self.valid_dir.get() && !self.loading.get() && !self.checking.get();
        self.accept.set_sensitive(valid && ready);
        self.enable("new-folder", real && ready);
        self.enable("expand", selected.len() == 1);
        self.enable("properties", selected.len() == 1);
    }

    fn accept(self: &Rc<Self>) {
        if !self.accept.is_sensitive() {
            return;
        }
        let folder = self.path.borrow().clone();
        match self.mode {
            Mode::Open => {
                let entries = self.view.selected();
                let paths = entries
                    .iter()
                    .filter_map(|entry| entry.location.as_path().map(Path::to_path_buf))
                    .collect();
                self.success(paths, entries.iter().all(Entry::writable));
            }
            Mode::Folder => {
                let selected = self.view.selected();
                let paths = selected
                    .iter()
                    .filter_map(|entry| entry.location.as_path().map(Path::to_path_buf))
                    .collect::<Vec<_>>();
                let paths = if paths.is_empty() {
                    vec![folder]
                } else if self.multiple {
                    paths
                } else {
                    vec![paths[0].clone()]
                };
                self.success(paths, false);
            }
            Mode::Save | Mode::SaveMany => {
                let revision = self.revision.get();
                let mode = self.mode;
                let path = folder.join(self.name.text().as_str());
                let files = self.files.clone();
                self.checking.set(true);
                self.update_accept();
                let weak = Rc::downgrade(self);
                glib::spawn_future_local(async move {
                    let result = gio::spawn_blocking(move || {
                        if mode == Mode::SaveMany {
                            return allocate_paths(&folder, &files).map(|paths| (paths, false));
                        }
                        match path.symlink_metadata() {
                            Ok(meta) if meta.is_dir() => {
                                Err(std::io::ErrorKind::IsADirectory.into())
                            }
                            Ok(_) => Ok((vec![path], true)),
                            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                                Ok((vec![path], false))
                            }
                            Err(error) => Err(error),
                        }
                    })
                    .await;
                    let Some(picker) = weak.upgrade() else { return };
                    picker.checking.set(false);
                    picker.update_accept();
                    if revision != picker.revision.get() {
                        return;
                    }
                    match result {
                        Ok(Ok((paths, false))) => picker.success(paths, false),
                        Ok(Ok((paths, true))) => picker.confirm_overwrite(paths),
                        _ => {
                            picker
                                .error
                                .set_label(&crate::tr("Choose a different file name or folder"));
                            picker.error.set_visible(true);
                        }
                    }
                });
            }
        }
    }

    fn new_folder(self: &Rc<Self>) {
        if self.loading.get() || !self.valid_dir.get() || self.location.borrow().as_path().is_none()
        {
            return;
        }
        let dialog = adw::AlertDialog::new(Some("New Folder"), None);
        let name = gtk::Entry::builder()
            .placeholder_text(crate::tr("Folder name"))
            .build();
        dialog.set_extra_child(Some(&name));
        dialog.add_response("cancel", &crate::tr("Cancel"));
        dialog.add_response("create", &crate::tr("Create"));
        dialog.set_default_response(Some("create"));
        dialog.set_close_response("cancel");
        dialog.set_response_appearance("create", adw::ResponseAppearance::Suggested);
        dialog.set_response_enabled("create", false);
        let weak = dialog.downgrade();
        name.connect_changed(move |entry| {
            if let Some(dialog) = weak.upgrade() {
                dialog.set_response_enabled("create", basename(OsStr::new(entry.text().as_str())));
            }
        });
        let owner = Rc::downgrade(self);
        let entry = name.downgrade();
        dialog.connect_response(Some("create"), move |_, _| {
            let (Some(picker), Some(name)) = (owner.upgrade(), entry.upgrade()) else {
                return;
            };
            let name = name.text();
            if !basename(OsStr::new(name.as_str())) {
                return;
            }
            let generation = picker.generation.get();
            let folder = picker.path.borrow().join(name.as_str());
            let owner = Rc::downgrade(&picker);
            glib::spawn_future_local(async move {
                let target = folder.clone();
                let result = gio::spawn_blocking(move || std::fs::create_dir(target)).await;
                if let Some(picker) = owner.upgrade().filter(|p| p.generation.get() == generation) {
                    if matches!(result, Ok(Ok(()))) {
                        picker.navigate(folder);
                    } else {
                        picker
                            .error
                            .set_label(&crate::tr("Could not create the folder"));
                        picker.error.set_visible(true);
                    }
                }
            });
        });
        dialog.present(Some(&self.window));
        name.grab_focus();
    }

    fn confirm_overwrite(self: &Rc<Self>, paths: Vec<PathBuf>) {
        let alert = adw::AlertDialog::new(
            Some(crate::tr("Replace existing file?").as_str()),
            Some(crate::tr("A file with this name already exists.").as_str()),
        );
        alert.add_response("cancel", &crate::tr("Cancel"));
        alert.add_response("replace", &crate::tr("Replace"));
        alert.set_response_appearance("replace", adw::ResponseAppearance::Destructive);
        alert.set_default_response(Some("cancel"));
        alert.set_close_response("cancel");
        let weak = Rc::downgrade(self);
        let revision = self.revision.get();
        alert.connect_response(None, move |_, response| {
            if response == "replace"
                && let Some(picker) = weak.upgrade().filter(|p| p.revision.get() == revision)
            {
                picker.success(paths.clone(), false);
            }
        });
        alert.present(Some(&self.window));
    }

    fn success(&self, paths: Vec<PathBuf>, writable: bool) {
        if paths.iter().any(|p| !p.is_absolute()) {
            return;
        }
        let mut results = Options::new();
        let uris: Vec<_> = paths
            .iter()
            .map(|path| gio::File::for_path(path).uri().to_string())
            .collect();
        if uris.is_empty() {
            return;
        }
        results.insert("uris".into(), uris.to_variant());
        if matches!(self.mode, Mode::Open | Mode::Folder) {
            results.insert("writable".into(), writable.to_variant());
        }
        if let Some((filter, _)) = self.patterns.get(self.filter.selected() as usize) {
            results.insert("current_filter".into(), filter.to_variant());
        }
        if !self.choices.is_empty() {
            let choices: Vec<_> = self
                .choices
                .iter()
                .filter_map(|field| match field {
                    ChoiceField::Toggle(key, button) => Some((
                        key.as_str(),
                        if button.is_active() { "true" } else { "false" },
                    )),
                    ChoiceField::Menu(key, values, menu) => values
                        .get(menu.selected() as usize)
                        .map(|value| (key.as_str(), value.as_str())),
                })
                .collect();
            results.insert("choices".into(), choices.to_variant());
        }
        self.finish(0, results);
    }

    fn finish(&self, code: u32, results: Options) {
        if let Some(finish) = self.finish.take() {
            self.cancel_read.borrow().cancel();
            self.stop_filter();
            if let Some(inspector) = self.inspector.get() {
                inspector.clear(self.window.upcast_ref());
            }
            self.popup.detach();
            self.readers.take();
            self.window.destroy();
            finish(code, results);
        }
    }
}

fn option<T: glib::variant::FromVariant>(options: &Options, key: &str) -> Option<T> {
    options.get(key)?.get()
}

fn file_bytes(mut bytes: Vec<u8>) -> Option<OsString> {
    (bytes.pop() == Some(0) && !bytes.contains(&0)).then(|| OsString::from_vec(bytes))
}

fn basename(name: &OsStr) -> bool {
    if name.as_bytes().contains(&0) || name.as_bytes().contains(&b'/') {
        return false;
    }
    let mut parts = Path::new(name).components();
    matches!(parts.next(), Some(Component::Normal(_))) && parts.next().is_none()
}

fn allocate_paths(folder: &Path, names: &[OsString]) -> std::io::Result<Vec<PathBuf>> {
    let mut reserved = HashSet::new();
    let mut paths = Vec::new();
    for name in names {
        let name = Path::new(name);
        let stem = name.file_stem().unwrap_or(name.as_os_str());
        for attempt in 0..=10_000 {
            let mut candidate = folder.join(name);
            if attempt != 0 {
                let mut filename = stem.to_os_string();
                filename.push(format!(" ({attempt})"));
                if let Some(ext) = name.extension() {
                    filename.push(".");
                    filename.push(ext);
                }
                candidate.set_file_name(filename);
            }
            if reserved.contains(&candidate) {
                continue;
            }
            match candidate.symlink_metadata() {
                Ok(_) => continue,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    reserved.insert(candidate.clone());
                    paths.push(candidate);
                    break;
                }
                Err(error) => return Err(error),
            }
        }
    }
    if paths.len() != names.len() {
        return Err(std::io::ErrorKind::AlreadyExists.into());
    }
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn settle(p: &Picker) {
        let t = std::time::Instant::now();
        while p.loading.get() || p.checking.get() {
            assert!(t.elapsed().as_secs() < 5, "Picker did not finish loading");
            glib::MainContext::default().iteration(false);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    #[test]
    fn only_files_and_supported_collections_can_be_visited() {
        assert!(!browser::allowed(&Location::Virtual(VirtualDir::Trash)));
        assert!(!browser::allowed(
            &Location::parse("archive:///tmp/x.zip!/").unwrap()
        ));
        assert!(browser::allowed(&Location::computer()));
        assert!(browser::allowed(&Location::file("/tmp")));
    }

    #[test]
    fn picker_isolates_selection_preview_search_and_navigation() {
        crate::ui::tk::ui(|| {
            let app = adw::Application::builder()
                .application_id("org.uflinux.TestPicker")
                .flags(gio::ApplicationFlags::NON_UNIQUE)
                .build();
            app.register(gio::Cancellable::NONE).unwrap();
            let root = tempfile::tempdir().unwrap();
            for name in ["apple.txt", "banana.txt", "image.png"] {
                std::fs::write(root.path().join(name), b"test").unwrap();
            }
            let mut folder = root.path().as_os_str().as_bytes().to_vec();
            folder.push(0);
            let mut opts = Options::new();
            opts.insert("current_folder".into(), folder.to_variant());
            let filters: Vec<Filter> = vec![("Text".into(), vec![(0, "*.txt".into())])];
            opts.insert("filters".into(), filters.to_variant());
            let response = Rc::new(RefCell::new(None));
            let out = response.clone();
            let p = Picker::new(
                &app,
                String::new(),
                Mode::Open,
                "",
                "",
                "",
                opts,
                vec![],
                move |code, opts| {
                    out.replace(Some((code, opts)));
                },
            );
            let activate = |name| ActionGroupExt::activate_action(&p.window, name, None);
            for name in ["new-tab", "split", "trash", "cut", "new-folder"] {
                assert!(!p.window.has_action(name));
            }
            settle(&p);
            assert_eq!(p.view.len(), 2);
            assert!(!p.accept.is_sensitive());
            assert!(
                p.inspector.get().is_none(),
                "a fresh picker needs no preview widgets"
            );
            assert!(p.accept.ancestor(adw::HeaderBar::static_type()).is_some());
            let cancel = p
                .accept
                .prev_sibling()
                .and_downcast::<gtk::Button>()
                .unwrap();
            assert_eq!(
                cancel.label().as_deref(),
                Some(crate::tr("_Cancel").as_str())
            );
            assert!(p.sidebar.widget().is_ancestor(&p.split));
            p.view.select_position(0);
            activate("list");
            assert_eq!(p.view.selected_count(), 1);
            if !p.preview.shows_sidebar() {
                activate("preview");
            }
            assert!(p.preview.shows_sidebar());
            assert!(p.inspector.get().is_some());
            activate("expand");
            assert!(p.inspector().expanded.get());
            p.window.visible_dialog().unwrap().force_close();
            activate("search");
            p.search.set_text("banana");
            p.search.emit_by_name::<()>("search-changed", &[]);
            settle(&p);
            assert_eq!(p.view.len(), 1);
            let stale = ReadId::new();
            p.visit(Location::computer(), true);
            p.event(Event::Failed {
                read: stale,
                location: Location::file(root.path()),
                message: "stale".into(),
            });
            assert!(!p.error.get_visible());
            assert!(!p.accept.is_sensitive());
            activate("back");
            settle(&p);
            assert_eq!(p.view.len(), 2);
            p.view.select_position(1);
            p.accept();
            let (code, result) = response.take().unwrap();
            assert_eq!(code, 0);
            assert_eq!(
                option::<Vec<String>>(&result, "uris").unwrap(),
                vec![
                    gio::File::for_path(root.path().join("banana.txt"))
                        .uri()
                        .to_string()
                ]
            );
        });
    }

    #[test]
    fn save_many_rejects_traversal_and_preserves_non_utf8_names() {
        for name in ["", ".", "..", "a/b", "/absolute", "a/"] {
            assert!(!basename(OsStr::new(name)));
        }
        assert!(basename(&file_bytes(vec![b'a', 255, 0]).unwrap()));
        assert!(file_bytes(vec![b'a', 0, b'b', 0]).is_none());
    }

    #[test]
    fn save_many_resolves_existing_and_repeated_names() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("photo.jpg"), "original").unwrap();
        let paths = allocate_paths(dir.path(), &["photo.jpg".into(), "photo.jpg".into()]).unwrap();
        assert_eq!(paths[0].file_name().unwrap(), "photo (1).jpg");
        assert_eq!(paths[1].file_name().unwrap(), "photo (2).jpg");
    }
}
