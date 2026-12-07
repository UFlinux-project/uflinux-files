//! FileChooser UI for the UFLinux portal. The portal frontend exports selected
//! documents to its sandbox; this process only returns the user's selection.
use super::{
    panel::{Panel, Place},
    thumb::Pipeline,
    view::View,
};
use adw::prelude::{AdwApplicationWindowExt, AdwDialogExt, AlertDialogExt};
use gio::prelude::*;
use glib::variant::{ObjectPath, ToVariant};
use gtk::prelude::*;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use ufm_core::{
    Location,
    config::{Bookmarks, ViewMode},
    entry::Entry,
    paths,
    sort::SortKey,
};
use ufm_vfs::{Readers, read_all};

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
                            "Only the UFLinux portal can use the picker",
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
    show_hidden: gtk::ToggleButton,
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
            .placeholder_text("File name")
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
            Mode::Open => "Open Files",
            Mode::Folder => "Select Folder",
            Mode::Save | Mode::SaveMany => "Save Files",
        };
        let title = if title.is_empty() {
            default_title
        } else {
            title
        };
        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title(title)
            .default_width(740)
            .default_height(530)
            .modal(option(&options, "modal").unwrap_or(true))
            .build();
        if let Some(token) = option::<String>(&options, "activation_token") {
            window.set_startup_id(&token);
        }
        let toolbar = adw::ToolbarView::new();
        let header = adw::HeaderBar::builder()
            .show_end_title_buttons(false)
            .build();
        let subtitle = if app_id.is_empty() {
            "UFLinux Files"
        } else {
            app_id
        };
        header.set_title_widget(Some(&adw::WindowTitle::new(title, subtitle)));
        let cancel = gtk::Button::with_mnemonic("_Cancel");
        let label = option::<String>(&options, "accept_label").unwrap_or_else(|| {
            match mode {
                Mode::Open => "_Open",
                Mode::Folder => "_Select",
                _ => "_Save",
            }
            .into()
        });
        let accept = gtk::Button::with_mnemonic(&label);
        accept.add_css_class("suggested-action");
        header.pack_start(&cancel);
        header.pack_end(&accept);
        toolbar.add_top_bar(&header);

        let whole = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let navigation = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        navigation.set_margin_start(8);
        navigation.set_margin_end(8);
        navigation.set_margin_top(8);
        navigation.set_margin_bottom(8);
        let up = gtk::Button::from_icon_name("go-up-symbolic");
        up.set_tooltip_text(Some("Parent folder"));
        navigation.append(&up);
        let address = gtk::Entry::builder()
            .hexpand(true)
            .placeholder_text("Folder location")
            .build();
        navigation.append(&address);
        let show_hidden = gtk::ToggleButton::builder()
            .icon_name("view-reveal-symbolic")
            .tooltip_text("Show hidden files")
            .build();
        navigation.append(&show_hidden);
        if matches!(mode, Mode::Save | Mode::SaveMany | Mode::Folder) {
            let new_folder = gtk::Button::from_icon_name("folder-new-symbolic");
            new_folder.set_detailed_action_name("win.new-folder");
            new_folder.set_tooltip_text(Some("New folder"));
            navigation.append(&new_folder);
        }
        whole.append(&navigation);

        let body = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        let sidebar = Panel::new();
        let places = Place::with_bookmarks(
            &Bookmarks::load(&Bookmarks::path())
                .unwrap_or_default()
                .items,
        )
        .into_iter()
        .filter(|place| place.location().as_path().is_some())
        .collect();
        sidebar.set_places(places);
        sidebar.widget().set_width_request(165);
        body.append(sidebar.widget());
        body.append(&gtk::Separator::new(gtk::Orientation::Vertical));
        let thumbs = Pipeline::new();
        thumbs.set_enabled(false);
        let view = View::new(SortKey::default(), thumbs);
        view.set_mode(ViewMode::List);
        view.widget().set_hexpand(true);
        view.widget().set_vexpand(true);
        body.append(view.widget());
        whole.append(&body);

        let bottom = gtk::Box::new(gtk::Orientation::Vertical, 6);
        bottom.set_margin_start(8);
        bottom.set_margin_end(8);
        bottom.set_margin_top(8);
        bottom.set_margin_bottom(8);
        if mode == Mode::Save {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            let label = gtk::Label::with_mnemonic("File _name");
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
        let default = option::<Filter>(&options, "current_filter");
        filter.set_selected(
            patterns
                .iter()
                .position(|(filter, _)| Some(filter) == default.as_ref())
                .unwrap_or(0) as u32,
        );
        if !patterns.is_empty() {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            row.append(&gtk::Label::new(Some("File type")));
            row.append(&filter);
            bottom.append(&row);
        }
        let choices = option::<Vec<Choice>>(&options, "choices")
            .unwrap_or_default()
            .into_iter()
            .take(32)
            .map(|(key, label, values, active)| {
                if values.is_empty() {
                    let button = gtk::CheckButton::with_label(&label);
                    button.set_active(active == "true");
                    bottom.append(&button);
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
                    bottom.append(&row);
                    ChoiceField::Menu(key, values.into_iter().map(|(key, _)| key).collect(), menu)
                }
            })
            .collect();
        let error = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .visible(false)
            .build();
        error.add_css_class("error");
        bottom.append(&error);
        whole.append(&bottom);
        toolbar.set_content(Some(&whole));
        window.set_content(Some(&toolbar));
        window.set_default_widget(Some(&accept));
        let picker = Rc::new(Self {
            owner,
            window,
            view,
            readers: RefCell::new(Some(std::sync::Arc::new(Readers::local_only()))),
            mode,
            multiple: option(&options, "multiple").unwrap_or(false),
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
        picker.wire(cancel, up, sidebar);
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

    fn wire(self: &Rc<Self>, cancel: gtk::Button, up: gtk::Button, sidebar: Panel) {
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
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        keys.connect_key_pressed(move |_, key, _, _| {
            if let Some(p) = weak.upgrade() {
                if key == gtk::gdk::Key::Escape && p.window.visible_dialog().is_none() {
                    p.finish(1, Options::new());
                    return glib::Propagation::Stop;
                }
            }
            glib::Propagation::Proceed
        });
        self.window.add_controller(keys);
        if matches!(self.mode, Mode::Save | Mode::SaveMany | Mode::Folder) {
            let new_folder = gio::SimpleAction::new("new-folder", None);
            let weak = Rc::downgrade(self);
            new_folder.connect_activate(move |_, _| {
                if let Some(picker) = weak.upgrade() {
                    picker.new_folder();
                }
            });
            self.window.add_action(&new_folder);
        }
        let weak = Rc::downgrade(self);
        up.connect_clicked(move |_| {
            if let Some(p) = weak.upgrade() {
                let parent = p.path.borrow().parent().map(Path::to_path_buf);
                if let Some(parent) = parent {
                    p.navigate(parent);
                }
            }
        });
        let weak = Rc::downgrade(self);
        self.address.connect_activate(move |entry| {
            if let Some(p) = weak.upgrade() {
                if let Ok(location) = Location::parse(entry.text().as_str()) {
                    if let Some(path) = location.as_path() {
                        p.navigate(path.to_path_buf());
                    }
                }
            }
        });
        let weak = Rc::downgrade(self);
        sidebar.on_open(move |place| {
            if let (Some(p), Some(path)) = (weak.upgrade(), place.location().as_path()) {
                p.navigate(path.to_path_buf());
            }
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
        self.view.on_selection(move || {
            if let Some(p) = weak.upgrade() {
                p.update_accept();
            }
        });
        let weak = Rc::downgrade(self);
        self.name.connect_changed(move |_| {
            if let Some(p) = weak.upgrade() {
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
        self.show_hidden.connect_toggled(move |_| {
            if let Some(p) = weak.upgrade() {
                p.render();
            }
        });
    }

    fn navigate(self: &Rc<Self>, path: PathBuf) {
        self.generation.set(self.generation.get().wrapping_add(1));
        let generation = self.generation.get();
        self.loading.set(true);
        self.update_accept();
        self.error.set_visible(false);
        self.address.set_text(&path.to_string_lossy());
        let Some(readers) = self.readers.borrow().clone() else {
            return;
        };
        let location = Location::file(path.clone());
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || {
                read_all(readers.local(), &location, SortKey::default(), true, None)
            })
            .await;
            let Some(picker) = weak.upgrade().filter(|p| p.generation.get() == generation) else {
                return;
            };
            picker.loading.set(false);
            match result {
                Ok(Ok(entries)) => {
                    picker.valid_dir.set(true);
                    picker.path.replace(path);
                    picker.entries.replace(entries);
                    picker.render();
                }
                _ => {
                    picker
                        .address
                        .set_text(&picker.path.borrow().to_string_lossy());
                    picker.error.set_label("Could not read this folder");
                    picker.error.set_visible(true);
                    picker.update_accept();
                }
            }
        });
    }

    fn render(&self) {
        let filter = self
            .patterns
            .get(self.filter.selected() as usize)
            .map(|(_, f)| f);
        let entries = self
            .entries
            .borrow()
            .iter()
            .filter(|entry| {
                if entry.hidden() && !self.show_hidden.is_active() {
                    return false;
                }
                if entry.kind.is_dir() {
                    return true;
                }
                if matches!(self.mode, Mode::Folder | Mode::SaveMany) {
                    return false;
                }
                filter.is_none_or(|filter| {
                    let info = gio::FileInfo::new();
                    info.set_display_name(&entry.name);
                    if let Some(mime) = &entry.mime {
                        info.set_content_type(mime);
                    }
                    filter.match_(&info)
                })
            })
            .cloned()
            .collect();
        self.view.set_entries(entries);
        self.update_accept();
    }

    fn update_accept(&self) {
        let valid = match self.mode {
            Mode::Open => {
                let selected = self.view.selected();
                !selected.is_empty()
                    && (self.multiple || selected.len() == 1)
                    && selected.iter().all(|e| !e.kind.is_dir())
            }
            Mode::Save => basename(OsStr::new(self.name.text().as_str())),
            Mode::Folder | Mode::SaveMany => true,
        };
        self.accept.set_sensitive(
            valid && self.valid_dir.get() && !self.loading.get() && !self.checking.get(),
        );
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
                    match result {
                        Ok(Ok((paths, false))) => picker.success(paths, false),
                        Ok(Ok((paths, true))) => picker.confirm_overwrite(paths),
                        _ => {
                            picker
                                .error
                                .set_label("Choose a different file name or folder");
                            picker.error.set_visible(true);
                        }
                    }
                });
            }
        }
    }

    fn new_folder(self: &Rc<Self>) {
        if self.loading.get() || !self.valid_dir.get() {
            return;
        }
        let dialog = adw::AlertDialog::new(Some("New Folder"), None);
        let name = gtk::Entry::builder()
            .placeholder_text("Folder name")
            .build();
        dialog.set_extra_child(Some(&name));
        dialog.add_response("cancel", "Cancel");
        dialog.add_response("create", "Create");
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
            let folder = picker.path.borrow().join(name.as_str());
            let owner = Rc::downgrade(&picker);
            glib::spawn_future_local(async move {
                let target = folder.clone();
                let result = gio::spawn_blocking(move || std::fs::create_dir(target)).await;
                if let Some(picker) = owner.upgrade() {
                    if matches!(result, Ok(Ok(()))) {
                        picker.navigate(folder);
                    } else {
                        picker.error.set_label("Could not create the folder");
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
            Some("Replace existing file?"),
            Some("A file with this name already exists."),
        );
        alert.add_response("cancel", "Cancel");
        alert.add_response("replace", "Replace");
        alert.set_response_appearance("replace", adw::ResponseAppearance::Destructive);
        alert.set_default_response(Some("cancel"));
        alert.set_close_response("cancel");
        let weak = Rc::downgrade(self);
        alert.connect_response(None, move |_, response| {
            if response == "replace" {
                if let Some(picker) = weak.upgrade() {
                    picker.success(paths.clone(), false);
                }
            }
        });
        alert.present(Some(&self.window));
    }

    fn success(&self, paths: Vec<PathBuf>, writable: bool) {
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
