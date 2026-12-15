//! A tab owns its own authenticated pipe. Privileged locations never enter the
//! regular model, history, thumbnails, clipboard, terminal or app launcher.
use super::*;
use crate::tr;
use std::io::{self, BufReader};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::Mutex;
use ufm_core::admin::{Reply, Request, Response, receive, send};

struct Connection {
    child: Child,
    replies: BufReader<ChildStdout>,
}

impl Connection {
    fn open() -> io::Result<Self> {
        // Wait for the desktop's PAM listener even on an immediate launch.
        crate::runner::ensure_authorization_agent().map_err(io::Error::other)?;
        let mut child = Command::new("/usr/bin/pkexec")
            .args([
                "--disable-internal-agent",
                ufm_mount::plan::HELPER,
                "admin-session",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let replies = BufReader::new(child.stdout.take().unwrap());
        let mut connection = Self { child, replies };
        match receive::<Response>(&mut connection.replies)? {
            Ok(Reply::Ready) => Ok(connection),
            _ => Err(io::ErrorKind::PermissionDenied.into()),
        }
    }

    fn call(&mut self, request: Request) -> io::Result<Response> {
        send(self.child.stdin.as_mut().unwrap(), &request)?;
        receive(&mut self.replies)
    }
}
impl Drop for Connection {
    fn drop(&mut self) {
        self.child.stdin.take();
        let _ = self.child.wait();
    }
}

pub(super) fn header() -> adw::HeaderBar {
    let bar = adw::HeaderBar::new();
    let title = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    title.append(&gtk::Image::from_icon_name("security-high-symbolic"));
    title.append(&gtk::Label::new(Some(&tr("Administrator Mode"))));
    title.add_css_class("heading");
    bar.set_title_widget(Some(&title));
    let exit = gtk::Button::with_label(&tr("Exit"));
    exit.set_tooltip_text(Some(&tr("Exit Administrator Mode")));
    exit.set_action_name(Some("win.admin"));
    bar.pack_start(&exit);
    bar
}

pub(super) fn toggle(ctx: &Ctx) {
    if let Some(session) = take(ctx) {
        ctx.normal.set_visible(true);
        drop(session);
        if let Some(deck) = ctx.deck.upgrade() {
            deck.layout();
        }
        let location = ctx.shared.state.borrow().current.clone();
        if let Some(loc) = location {
            navigate(ctx, loc, false)
        }
        return;
    }
    if ctx.authenticating.replace(true) {
        return;
    }
    let slot = ctx.slot.downgrade();
    glib::spawn_future_local(async move {
        let result = gio::spawn_blocking(Connection::open).await;
        let Some(ctx) = by_slot(&slot) else { return };
        ctx.authenticating.set(false);
        let Ok(Ok(connection)) = result else {
            show_banner(
                &ctx,
                &tr("Administrator authentication was cancelled or failed."),
            );
            return;
        };
        let start = ctx
            .shared
            .state
            .borrow()
            .current
            .as_ref()
            .and_then(Location::as_path)
            .unwrap_or(Path::new("/"))
            .to_owned();
        let session = Session::new(connection);
        attach(&ctx, session.clone());
        session.run(Request::List(start));
    });
}

pub(super) fn take(ctx: &Ctx) -> Option<Rc<Session>> {
    let session = ctx.admin.borrow_mut().take()?;
    // A split pane remembers its focused descendant. Clear that reference
    // while the editor and its parent chain are still attached.
    if let Some(window) = ctx.window.upgrade()
        && GtkWindowExt::focus(&window).is_some_and(|widget| widget.is_ancestor(&session.widget))
    {
        GtkWindowExt::set_focus(&window, gtk::Widget::NONE);
    }
    ctx.body.remove(&session.widget);
    Some(session)
}

pub(super) fn attach(ctx: &Ctx, session: Rc<Session>) {
    ctx.normal.set_visible(false);
    ctx.body.append(&session.widget);
    *ctx.admin.borrow_mut() = Some(session);
    if let Some(deck) = ctx.deck.upgrade() {
        deck.layout();
    }
}

pub(super) struct Session {
    widget: gtk::Box,
    connection: Option<Arc<Mutex<Connection>>>,
    location: gtk::Entry,
    folder: RefCell<PathBuf>,
    names: gtk::StringList,
    selection: gtk::SingleSelection,
    status: gtk::Label,
    pages: gtk::Stack,
    editor: gtk::TextView,
    editing: RefCell<Option<(PathBuf, String)>>,
}

impl Drop for Session {
    fn drop(&mut self) {
        // Closing the last sender delivers EOF. Never wait for the child on GTK.
        if let Some(pipe) = self.connection.take() {
            gio::spawn_blocking(move || drop(pipe));
        }
    }
}

#[derive(Clone, Copy)]
enum Action {
    Folder,
    File,
    Copy,
    Move,
    Rename,
    Delete,
}

impl Session {
    fn new(connection: Connection) -> Rc<Self> {
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 6);
        widget.add_css_class("ufm-admin-pane");
        widget.set_vexpand(true);
        let location = gtk::Entry::new();
        location.set_placeholder_text(Some(&tr("Absolute path")));
        location.set_hexpand(true);
        let names = gtk::StringList::new(&[]);
        let selection = gtk::SingleSelection::new(Some(names.clone()));
        selection.set_autoselect(false);
        let factory = gtk::SignalListItemFactory::new();
        factory.connect_setup(|_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().unwrap();
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
            row.set_margin_top(6);
            row.set_margin_bottom(6);
            row.set_margin_start(10);
            row.append(&gtk::Image::new());
            let label = gtk::Label::new(None);
            label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            row.append(&label);
            item.set_child(Some(&row));
        });
        factory.connect_bind(|_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().unwrap();
            let name = item
                .item()
                .unwrap()
                .downcast::<gtk::StringObject>()
                .unwrap()
                .string();
            let row = item.child().unwrap();
            row.first_child()
                .unwrap()
                .downcast::<gtk::Image>()
                .unwrap()
                .set_icon_name(Some(if name.starts_with('/') {
                    "folder-symbolic"
                } else {
                    "text-x-generic-symbolic"
                }));
            row.last_child()
                .unwrap()
                .downcast::<gtk::Label>()
                .unwrap()
                .set_label(name.trim_start_matches('/'));
        });
        let list = gtk::ListView::new(Some(selection.clone()), Some(factory));
        let status = gtk::Label::new(None);
        status.set_ellipsize(gtk::pango::EllipsizeMode::End);
        status.add_css_class("dim-label");
        let pages = gtk::Stack::new();
        pages.set_vexpand(true);
        widget.append(&pages);
        widget.append(&status);
        let editor = gtk::TextView::builder()
            .monospace(true)
            .left_margin(12)
            .right_margin(12)
            .top_margin(8)
            .build();
        let s = Rc::new(Self {
            widget,
            connection: Some(Arc::new(Mutex::new(connection))),
            folder: RefCell::new("/".into()),
            location,
            names,
            selection,
            status,
            pages,
            editor,
            editing: RefCell::new(None),
        });
        let files = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let path = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        s.button(&path, "go-up-symbolic", mark("Parent Folder"), |s| {
            let parent = s.folder.borrow().parent().map(Path::to_owned);
            if let Some(p) = parent {
                s.run(Request::List(p))
            }
        });
        path.append(&s.location);
        s.button(&path, "view-refresh-symbolic", mark("Reload"), |s| {
            s.reload()
        });
        let weak = Rc::downgrade(&s);
        s.location.connect_activate(move |entry| {
            if let Some(s) = weak.upgrade() {
                s.run(Request::List(PathBuf::from(entry.text().as_str())))
            }
        });
        files.append(&path);
        let weak = Rc::downgrade(&s);
        list.connect_activate(move |_, i| {
            if let Some(s) = weak.upgrade()
                && let Some(name) = s.names.string(i)
            {
                let p = s.folder.borrow().join(name.trim_start_matches('/'));
                s.run(if name.starts_with('/') {
                    Request::List(p)
                } else {
                    Request::Read(p)
                });
            }
        });
        files.append(
            &gtk::ScrolledWindow::builder()
                .vexpand(true)
                .child(&list)
                .build(),
        );
        let tools = gtk::Box::new(gtk::Orientation::Horizontal, 2);
        tools.add_css_class("toolbar");
        for (icon, label, action) in [
            ("folder-new-symbolic", mark("New Folder"), Action::Folder),
            ("document-new-symbolic", mark("New File"), Action::File),
            ("edit-copy-symbolic", mark("Copy To…"), Action::Copy),
            ("go-jump-symbolic", mark("Move To…"), Action::Move),
            ("document-edit-symbolic", mark("Rename"), Action::Rename),
            (
                "user-trash-symbolic",
                mark("Delete Permanently"),
                Action::Delete,
            ),
        ] {
            s.button(&tools, icon, label, move |s| s.prompt(action, label));
        }
        files.append(&tools);
        s.pages.add_named(&files, Some("files"));
        let edit = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let controls = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        s.button(&controls, "go-previous-symbolic", mark("Cancel"), |s| {
            s.reload()
        });
        s.button(&controls, "document-save-symbolic", mark("Save"), |s| {
            let Some((path, original)) = s.editing.borrow().clone() else {
                return;
            };
            let buffer = s.editor.buffer();
            let (start, end) = buffer.bounds();
            s.run(Request::Save(
                path,
                original,
                buffer.text(&start, &end, true).into(),
            ));
        });
        edit.append(&controls);
        edit.append(
            &gtk::ScrolledWindow::builder()
                .vexpand(true)
                .child(&s.editor)
                .build(),
        );
        s.pages.add_named(&edit, Some("edit"));
        s
    }

    fn button(
        self: &Rc<Self>,
        row: &gtk::Box,
        icon: &str,
        label: &str,
        action: impl Fn(&Rc<Self>) + 'static,
    ) {
        let button = gtk::Button::from_icon_name(icon);
        button.set_tooltip_text(Some(&tr(label)));
        button.add_css_class("flat");
        let weak = Rc::downgrade(self);
        button.connect_clicked(move |_| {
            if let Some(s) = weak.upgrade() {
                action(&s)
            }
        });
        row.append(&button);
    }

    pub(super) fn focus(&self) {
        if self.editing.borrow().is_none() {
            self.location.grab_focus();
            self.location.select_region(0, -1);
        }
    }

    pub(super) fn visit(self: &Rc<Self>, loc: &Location) {
        if self.editing.borrow().is_some() {
            self.status
                .set_label(&tr("Save or cancel the current edit first."));
            return;
        }
        if let Some(path) = loc.as_path() {
            self.run(Request::List(path.to_owned()))
        } else {
            self.status
                .set_label(&tr("Administrator Mode only supports local folders."));
        }
    }

    fn reload(self: &Rc<Self>) {
        let folder = self.folder.borrow().clone();
        self.run(Request::List(folder));
    }

    fn run(self: &Rc<Self>, request: Request) {
        if !self.pages.is_sensitive() {
            return;
        }
        self.pages.set_sensitive(false);
        self.status.set_label(&tr("Working…"));
        let pipe = self.connection.as_ref().unwrap().clone();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || pipe.lock().unwrap().call(request)).await;
            let Some(s) = weak.upgrade() else { return };
            s.pages.set_sensitive(true);
            match result {
                Ok(Ok(Ok(Reply::Listing(path, rows)))) => {
                    s.editing.borrow_mut().take();
                    s.editor.buffer().set_text("");
                    s.location.set_text(&path.to_string_lossy());
                    *s.folder.borrow_mut() = path;
                    let names: Vec<_> = rows
                        .into_iter()
                        .map(|(name, dir)| if dir { format!("/{name}") } else { name })
                        .collect();
                    let refs: Vec<_> = names.iter().map(String::as_str).collect();
                    s.names.splice(0, s.names.n_items(), &refs);
                    s.pages.set_visible_child_name("files");
                    s.status.set_label(&tr("Administrator Mode"));
                }
                Ok(Ok(Ok(Reply::Text(path, value)))) => {
                    s.status.set_label(&path.to_string_lossy());
                    s.editor.buffer().set_text(&value);
                    *s.editing.borrow_mut() = Some((path, value));
                    s.pages.set_visible_child_name("edit");
                    s.editor.grab_focus();
                }
                Ok(Ok(Ok(Reply::Done))) => s.reload(),
                Ok(Ok(Err(e))) => {
                    s.location.set_text(&s.folder.borrow().to_string_lossy());
                    s.status
                        .set_label(&format!("{} · {e}", tr("Could not complete the operation")));
                }
                _ => s
                    .status
                    .set_label(&tr("Administrator connection closed. Exit and try again.")),
            }
        });
    }

    fn prompt(self: &Rc<Self>, action: Action, label: &str) {
        let folder = self.folder.borrow().clone();
        let name = (self.selection.selected() != gtk::INVALID_LIST_POSITION)
            .then(|| self.names.string(self.selection.selected()))
            .flatten()
            .map(|s| s.trim_start_matches('/').to_owned());
        let create = matches!(action, Action::Folder | Action::File);
        if !create && name.is_none() {
            self.status.set_label(&tr("Select a file or folder first."));
            return;
        }
        let source = folder.join(name.unwrap_or_default());
        let delete = matches!(action, Action::Delete);
        let full = matches!(action, Action::Copy | Action::Move);
        let dialog = adw::AlertDialog::new(Some(&tr(label)), None);
        let entry = gtk::Entry::new();
        if delete {
            dialog.set_body(
                &tr("Permanently delete {path} and all its contents?")
                    .replace("{path}", &source.to_string_lossy()),
            );
        } else {
            if full {
                dialog.set_body(&tr(
                    "Enter the full destination path, including the new name.",
                ));
            }
            if !create {
                entry.set_text(&if full {
                    source.to_string_lossy()
                } else {
                    source.file_name().unwrap().to_string_lossy()
                });
            }
            dialog.set_extra_child(Some(&entry));
        }
        dialog.add_response("cancel", &tr("Cancel"));
        dialog.add_response("ok", &tr(label));
        dialog.set_close_response("cancel");
        dialog.set_response_appearance(
            "ok",
            if delete {
                adw::ResponseAppearance::Destructive
            } else {
                adw::ResponseAppearance::Suggested
            },
        );
        let weak = Rc::downgrade(self);
        dialog.connect_response(Some("ok"), move |_, _| {
            let Some(s) = weak.upgrade() else { return };
            if delete {
                s.run(Request::Delete(source.clone()));
                return;
            }
            let name = entry.text();
            let invalid = if full {
                !Path::new(name.as_str()).is_absolute()
            } else {
                matches!(name.as_str(), "" | "." | "..") || name.contains('/')
            };
            if invalid {
                s.status.set_label(&tr("Invalid name or path"));
                return;
            }
            let target = folder.join(name.as_str());
            s.run(match action {
                Action::File | Action::Folder => {
                    Request::Create(target, matches!(action, Action::Folder))
                }
                Action::Copy => Request::Copy(source.clone(), target),
                _ => Request::Move(source.clone(), target),
            });
        });
        dialog.present(Some(&self.widget));
    }
}

#[cfg(test)]
pub(super) fn fixture() -> Rc<Session> {
    let mut child = Command::new("cat")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let replies = BufReader::new(child.stdout.take().unwrap());
    Session::new(Connection { child, replies })
}
