//! What this row actually is, without leaving the folder.
//!
//! The window uses an embedded inspector. The older popover implementation below
//! remains as a compatibility reference for its focused widget tests; no window
//! installs it. Both presentations use the same bounded content builders.
//!
//! The original spacebar preview: a popover over the selected row that says what the row
//! holds — its type, its size, when it changed, and when possible the thing
//! itself: the picture for an image, the opening lines for a text file. The
//! point is the answer without a detour. Opening a document means waiting for an
//! application to start, and Properties means a dialog and a walk; a user
//! deciding which of six files to open wants neither.
//!
//! The popover is built fresh on every opening rather than updated in place,
//! because what a preview holds depends so completely on the row: a folder has
//! no text, a text file no picture, and a file on a share no local bytes to
//! read. Rebuilding is a handful of widgets, and the alternative is a widget
//! tree with holes in it that every rule has to remember to refill.
//!
//! Two of the three parts travel through machinery that already exists. The
//! picture is one request to the window's thumbnail [`Pipeline`], which already
//! owns the worker, the queue and the token table, and already drops an answer
//! whose widget has gone away — the ordinary fate of a preview dismissed before
//! its decode finished. The text is read on a worker of its own and reported
//! through the listing queue as [`Event::Preview`], because file I/O on the main
//! thread is what this whole program exists to avoid.
//!
//! The picture is asked for at [`EDGE`], which [`ufm_thumb`] files under the
//! spec's `large` band rather than the `normal` one the icons live in. That
//! separation is what makes the big request safe: both this popover and the icon
//! pipeline paint cached bytes at the size they were decoded for, so a preview
//! reading an icon-sized cache entry would paint a 16 px picture at thirty
//! times its size, and would look like a rendering bug rather than a cache one.

use adw::prelude::AdwDialogExt;
use std::cell::{Cell, RefCell};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gtk::prelude::*;

use ufm_core::entry::Entry;

use super::job::{Event, Handle};
use super::row::Row;
use super::thumb::Pipeline;

/// Large enough for the inspector while keeping a decoded image bounded on a
/// small window. This remains in the thumbnail cache's large band.
const EDGE: u32 = 512;

/// How much of a text file is read. A preview is not a pager; the opening
/// kilobytes say whether this is the file the user was looking for, and reading
/// more would cost memory the popover has no use for.
const HEAD_BYTES: usize = 64 * 1024;

/// The tallest the text pane grows before it scrolls. Chosen so the popover
/// stays comfortably smaller than a window on a 768 px screen — the smallest
/// this program is designed for.
const TEXT_HEIGHT: i32 = 240;

/// A text read in flight, and the label its answer belongs to.
///
/// The label is held strongly and the window only as a key: an answer that
/// arrives after its popover was dismissed writes into a label that is no longer
/// in any widget tree, which costs one string copy and nothing else. What the
/// window pointer is for is [`forget`], so dismissing a preview drops its read
/// from the table instead of letting the table grow by one per opening.
struct Pending {
    token: u64,
    label: gtk::Label,
    window: usize,
}

thread_local! {
    static PENDING: RefCell<Vec<Pending>> = const { RefCell::new(Vec::new()) };
    static NEXT_TOKEN: Cell<u64> = const { Cell::new(1) };
}

/// The window's preview popover, built once and refilled on every opening.
///
/// One per window for the same reason the context menu is one per window: it is
/// parented to the window so that `win.` actions and the window's own coordinate
/// space apply to it, and a popover with no other owner is freed the moment the
/// call that built it returns.
#[derive(Debug, Clone)]
pub struct Preview {
    pop: gtk::Popover,
}

impl Drop for Preview {
    fn drop(&mut self) {
        if self.pop.parent().is_some() {
            self.pop.unparent();
        }
    }
}

impl Preview {
    /// Build the popover, closed. Parenting goes through [`gtk::Widget::set_parent`]
    /// for the reason [`super::popup::Popup::install`] gives: the binding has no
    /// setter for a popover's `parent` property.
    #[must_use]
    pub fn install(window: &gtk::ApplicationWindow) -> Rc<Self> {
        let pop = gtk::Popover::new();
        pop.set_parent(window);
        pop.set_has_arrow(false);
        // Close on a click anywhere else, and on `Escape`. Without this the
        // popover is dismissed only by the same key that opened it, which is
        // wrong for a pointer user and surprising for one who has just used
        // `Escape` on every other popover in the program.
        pop.set_autohide(true);
        Rc::new(Self { pop })
    }

    #[must_use]
    pub fn is_visible(&self) -> bool {
        self.pop.is_visible()
    }

    /// Close it and drop any text read waiting on it.
    pub fn hide(&self, window: &gtk::ApplicationWindow) {
        forget(window);
        self.pop.popdown();
    }

    /// Open the preview for `entry`, or close this one if it is already open.
    ///
    /// The same key opens and closes: a popover that only ever appears makes a
    /// user hunt for its dismiss, and there is nothing here to dismiss beyond
    /// the popover itself.
    pub fn toggle(
        &self,
        window: &gtk::ApplicationWindow,
        handle: &Handle,
        thumbs: &Pipeline,
        entry: &Entry,
    ) {
        if self.pop.is_visible() {
            self.hide(window);
            return;
        }
        forget(window);
        let content = body(window, handle, thumbs, entry);
        self.pop.set_child(Some(&content));
        if let Some(rect) = pointing_to(window) {
            self.pop.set_pointing_to(Some(&rect));
        }
        self.pop.popup();
    }
}

/// A text file's opening bytes have arrived; put them where they were asked for.
///
/// Called from the window's event handling. An answer with nothing waiting for
/// it is the ordinary outcome of a preview dismissed mid-read and is dropped.
pub fn arrived(token: u64, text: Option<&str>) {
    PENDING.with(|pending| {
        let list = pending.borrow();
        if let Some(item) = list.iter().find(|item| item.token == token) {
            match text {
                Some("") => item.label.set_label(&crate::tr("(empty file)")),
                Some(text) => item.label.set_label(text),
                None => item.label.set_label(&crate::tr("(cannot be shown)")),
            }
        }
    });
}

/// Drop this window's outstanding reads, so an answer to a dismissed preview is
/// not even looked up. Answers arriving after a dismissal are harmless either
/// way — see [`Pending`] — this only keeps the table from growing.
fn forget(window: &gtk::ApplicationWindow) {
    let key = window.as_ptr() as usize;
    PENDING.with(|pending| pending.borrow_mut().retain(|item| item.window != key));
}

/// The popover's whole content, rebuilt for one entry.
fn body(
    window: &gtk::ApplicationWindow,
    handle: &Handle,
    thumbs: &Pipeline,
    entry: &Entry,
) -> gtk::Box {
    let box_ = gtk::Box::new(gtk::Orientation::Vertical, 8);
    box_.set_widget_name("ufm-preview");
    box_.add_css_class("ufm-preview");
    box_.set_margin_top(10);
    box_.set_margin_start(12);
    box_.set_margin_end(12);
    box_.set_margin_bottom(10);
    box_.append(&header(entry));
    box_.append(&facts(entry));
    if let Some(picture) = picture(thumbs, entry) {
        box_.append(&picture);
    }
    if let Some(text) = text(window, handle, entry) {
        box_.append(&text);
    }
    box_
}

/// The row's own icon, its name, and what it is — the same shape the properties
/// dialog and the chooser lead with, so the three agree about what a row is
/// before any of them say anything else.
fn header(entry: &Entry) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    let icon = super::symbolic_image(entry.kind.icon_name(), "text-x-generic-symbolic", 32);
    icon.set_widget_name("ufm-preview-icon");
    icon.set_pixel_size(32);
    icon.set_valign(gtk::Align::Start);
    row.append(&icon);

    let names = gtk::Box::new(gtk::Orientation::Vertical, 2);
    names.set_valign(gtk::Align::Center);
    names.set_hexpand(true);
    let title = gtk::Label::new(Some(&entry.name));
    title.set_widget_name("ufm-preview-title");
    title.set_wrap(true);
    title.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    title.add_css_class("heading");
    title.set_xalign(0.0);
    title.set_selectable(true);
    names.append(&title);
    let kind = gtk::Label::new(Some(&entry.kind_label()));
    kind.set_widget_name("ufm-preview-kind");
    kind.set_xalign(0.0);
    kind.add_css_class("dim-label");
    names.append(&kind);
    row.append(&names);
    row
}

/// The facts the listing already carries, as `key  value` lines. No walk and no
/// stat: everything here came up with the directory read, which is what makes
/// the popover instant on a folder of ten thousand rows.
fn facts(entry: &Entry) -> gtk::Grid {
    let grid = gtk::Grid::new();
    grid.set_row_spacing(8);
    grid.set_column_spacing(12);
    // Zipped with a counter of the right type rather than `enumerate`: the grid
    // wants `i32` coordinates and a preview has a handful of rows, so the range
    // cannot run out before the facts do.
    for (row, (key, value)) in (0_i32..).zip(facts_of(entry)) {
        grid.attach(&key_label(&key), 0, row, 1, 1);
        grid.attach(&value_label(&value), 1, row, 1, 1);
    }
    grid
}

/// The facts themselves, in reading order, with the rows the entry cannot fill
/// left out — the same rule the properties form follows, so a filesystem with
/// no mode bits reads as a short preview rather than as a broken one.
fn facts_of(entry: &Entry) -> Vec<(String, String)> {
    let mut rows = vec![
        (crate::tr("Size"), entry.size_label()),
        (crate::tr("Date modified"), entry.modified_label()),
    ];
    if let Some(mode) = entry.permissions() {
        rows.push((crate::tr("Permissions"), mode));
    }
    rows
}

fn key_label(text: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.set_xalign(1.0);
    label.add_css_class("dim-label");
    label
}

fn value_label(text: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.set_widget_name("ufm-preview-fact");
    label.set_wrap(true);
    label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    label.set_xalign(0.0);
    label.set_selectable(true);
    label
}

/// The picture pane, when this row is a picture the pipeline will take.
///
/// The request goes to the window's shared [`Pipeline`] rather than to a decode
/// of this module's own: the pipeline already queues, decodes on one worker,
/// matches answers to widgets by token, and drops answers whose widget is gone —
/// which is exactly the lifecycle a dismissed preview needs. The gate inside
/// [`Pipeline::request`] is also the preference: with picture previews switched
/// off the request is refused and the popover shows the facts alone, which is
/// what the switch promises.
fn picture(thumbs: &Pipeline, entry: &Entry) -> Option<gtk::Image> {
    let image = gtk::Image::new();
    image.set_widget_name("ufm-preview-image");
    let row = Row::new(entry.clone());
    // The pixel size only matters until a texture arrives; the texture then
    // draws at its own size, which is at most `EDGE`.
    image.set_pixel_size(EDGE.cast_signed());
    thumbs
        .request(&image, &row, EDGE.cast_signed())
        .then_some(image)
}

/// The text pane: a placeholder label now, the file's opening bytes when the
/// worker brings them. `None` when the row is not something worth reading as
/// text, which is most rows — and the check that decides it is [`textual`], not
/// an attempt that might read a megabyte of a database file.
fn text(window: &gtk::ApplicationWindow, handle: &Handle, entry: &Entry) -> Option<gtk::Widget> {
    let path = text_source(entry)?;
    let label = gtk::Label::new(Some(&crate::tr("(Reading…)")));
    label.set_widget_name("ufm-preview-text");
    label.set_xalign(0.0);
    label.set_yalign(0.0);
    label.set_wrap(true);
    label.set_selectable(true);
    label.set_max_width_chars(72);
    label.set_width_chars(0);
    label.add_css_class("ufm-mono");

    let scroll = gtk::ScrolledWindow::new();
    scroll.set_widget_name("ufm-preview-scroll");
    scroll.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
    scroll.set_min_content_height(TEXT_HEIGHT);
    scroll.set_max_content_height(TEXT_HEIGHT);
    scroll.set_propagate_natural_width(false);
    scroll.set_child(Some(&label));

    let token = NEXT_TOKEN.with(|next| {
        let token = next.get();
        next.set(token + 1);
        token
    });
    PENDING.with(|pending| {
        pending.borrow_mut().push(Pending {
            token,
            label,
            window: window.as_ptr() as usize,
        });
    });
    start(handle, token, &path, false);
    Some(scroll.upcast())
}

/// Where a text preview reads from, when this row has bytes that could be text.
///
/// A member of an archive is deliberately absent: reading it would mean opening
/// the container on a worker while the view is browsing through it, which is the
/// borrow [`super::openwith`] solves by writing the member out — far too much
/// work for a glance. The facts above still say what the member is.
fn text_source(entry: &Entry) -> Option<PathBuf> {
    if entry.kind != ufm_core::entry::EntryKind::File
        || entry.flags.contains(ufm_core::entry::EntryFlags::BROKEN)
        || !entry.location.is_real()
    {
        return None;
    }
    let mime = entry.mime.as_deref()?;
    textual(mime)
        .then(|| entry.location.as_path())?
        .map(PathBuf::from)
}

/// Whether a MIME type names something worth showing as text.
///
/// `text/` is the honest majority. The rest are types whose data is text but
/// whose registration is not: JSON, XML and shell scripts are the ones a file
/// manager actually meets, and each is registered under `application/` by the
/// shared mime database. Anything else — a PDF, a database, a photo — gets the
/// facts and no pane, which is the right answer rather than a failure.
fn textual(mime: &str) -> bool {
    mime.starts_with("text/")
        || matches!(
            mime,
            "application/json"
                | "application/xml"
                | "application/javascript"
                | "application/x-shellscript"
                | "application/x-empty"
        )
}

/// Read the head of `path` on a worker and report it as [`Event::Preview`].
fn start(handle: &Handle, token: u64, path: &Path, folder: bool) {
    // A window can have one read in flight and one replacement. An obsolete
    // request never enters the blocking pool after a burst of arrow presses.
    type Read = (u64, PathBuf, Handle, bool);
    thread_local! {
        static READS: RefCell<std::collections::HashMap<usize,Option<Read>>> = RefCell::default();
    }
    let Some(key) = PENDING.with(|p| {
        p.borrow()
            .iter()
            .find(|r| r.token == token)
            .map(|r| r.window)
    }) else {
        return;
    };
    let read = (token, path.to_owned(), handle.clone(), folder);
    if READS.with(|q| q.borrow_mut().insert(key, Some(read)).is_some()) {
        return;
    }
    glib::spawn_future_local(async move {
        loop {
            let next = READS.with(|q| q.borrow_mut().get_mut(&key).and_then(Option::take));
            let Some((token, path, handle, folder)) = next else {
                READS.with(|q| q.borrow_mut().remove(&key));
                break;
            };
            if !PENDING.with(|p| p.borrow().iter().any(|r| r.token == token)) {
                continue;
            }
            let text = gio::spawn_blocking(move || {
                if folder {
                    folder_summary(&path)
                } else {
                    head(&path)
                }
            })
            .await
            .ok()
            .flatten();
            handle.send(Event::Preview { token, text });
        }
    });
}

/// Sample a directory without descending into it or querying child metadata.
fn folder_summary(path: &Path) -> Option<String> {
    let mut names = Vec::new();
    let mut more = false;
    for (i, item) in std::fs::read_dir(path).ok()?.enumerate() {
        if i >= 64 || names.len() >= 6 {
            more = true;
            break;
        }
        let name = item.ok()?.file_name().to_string_lossy().into_owned();
        if !name.starts_with('.') {
            names.push(name.replace(['\n', '\r'], " "));
        }
    }
    names.sort_unstable();
    if more {
        names.push("…".to_string());
    }
    Some(if names.is_empty() {
        crate::tr("No visible items")
    } else {
        names.join("\n")
    })
}

/// The opening bytes of `path`, decoded, or `None` when there is no text to
/// show: unreadable, or binary.
///
/// The read stops at [`HEAD_BYTES`] plus one, so a 2 MiB document costs the
/// same as a 2 KiB one. A NUL byte in what was read settles the question of
/// whether this is text: UTF-8 tolerates it, and every real text file this
/// program meets is either UTF-8 or something the user did not want a preview
/// of.
fn head(path: &Path) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut buffer = Vec::with_capacity(HEAD_BYTES + 1);
    file.by_ref()
        .take((HEAD_BYTES + 1) as u64)
        .read_to_end(&mut buffer)
        .ok()?;
    let truncated = buffer.len() > HEAD_BYTES;
    if truncated {
        buffer.truncate(HEAD_BYTES);
    }
    if buffer.contains(&0) {
        return None;
    }
    let mut text = String::from_utf8_lossy(&buffer).into_owned();
    if truncated {
        text.push_str("\n\u{2026}");
    }
    Some(text)
}

/// Where to point the popover: the focused widget's own bounds, which
/// [`gtk::Widget::compute_bounds`] already reports in window coordinates. The
/// preview is a keyboard affordance — the pointer has the row itself to look
/// at — so there is no press to point at, and the focused row is both the
/// honest target and the one that needs no cursor.
///
/// The fallback is for the case where there is no focused widget to point at:
/// a window that has just had a dialog or chooser close over it. Pointing at
/// the middle of the window is not where the row is, but it is where the window
/// is, and a popover that appears inside the window it belongs to is a preview
/// the user can read rather than one anchored to nothing.
fn pointing_to(window: &gtk::ApplicationWindow) -> Option<gtk::gdk::Rectangle> {
    // Qualified for the reason `popup.rs` gives: an `ApplicationWindow` answers
    // `focus` to two traits and the window's own answer is the right one.
    let target = gtk::prelude::GtkWindowExt::focus(window)
        .and_then(|focus| focus.compute_bounds(window))
        .or_else(|| window.compute_bounds(window))?;
    let corners = target.vertices();
    let from = corners[0].to_float();
    let to = corners[2].to_float();
    Some(gtk::gdk::Rectangle::new(
        f64::from(from[0] + (to[0] - from[0]) / 2.0).round() as i32,
        f64::from(from[1] + (to[1] - from[1]) / 2.0).round() as i32,
        1,
        1,
    ))
}

// Keep the menu checkmark synchronized across existing browser and picker
// windows without retaining a closed window or polling the preferences file.
thread_local! {
    static AUTO_ACTIONS: RefCell<Vec<glib::WeakRef<gio::SimpleAction>>> = const { RefCell::new(Vec::new()) };
}

pub(super) fn automatic_action() -> gio::SimpleAction {
    use ufm_core::config::Preferences;
    let read = || Preferences::load(&Preferences::path()).unwrap_or_default();
    let action = gio::SimpleAction::new_stateful(
        "automatic-preview",
        None,
        &read().automatic_preview.to_variant(),
    );
    action.connect_change_state(move |_, value| {
        let Some(on) = value.and_then(|v| v.get::<bool>()) else {
            return;
        };
        let mut prefs = read();
        prefs.automatic_preview = on;
        let _ = prefs.save(&Preferences::path());
        AUTO_ACTIONS.with_borrow_mut(|actions| {
            actions.retain(|weak| {
                if let Some(action) = weak.upgrade() {
                    action.set_state(&on.to_variant());
                    true
                } else {
                    false
                }
            })
        });
    });
    AUTO_ACTIONS.with_borrow_mut(|actions| {
        actions.retain(|a| a.upgrade().is_some());
        actions.push(action.downgrade());
    });
    action
}

/// Selection inspector embedded beside the listing. The older popover above is
/// retained for its existing widget tests, but windows use this pane.
pub struct Inspector {
    root: gtk::Box,
    content: gtk::Box,
    video: RefCell<Option<gtk::Video>>,
    pending: Rc<RefCell<Option<glib::SourceId>>>,
    pub scroll: gtk::ScrolledWindow,
    pub expanded: Cell<bool>,
    pub automatic: gio::SimpleAction,
    pub manual: Cell<Option<bool>>,
}

impl Inspector {
    pub fn auto_enabled(&self) -> bool {
        self.automatic
            .state()
            .and_then(|v| v.get::<bool>())
            .unwrap_or(false)
    }

    pub(super) fn expand(
        &self,
        window: &gtk::ApplicationWindow,
        browser: bool,
        step: impl Fn(bool) + 'static,
        closed: impl Fn() + 'static,
    ) {
        let preview = self;
        let step = Rc::new(step);
        let dialog = adw::Dialog::builder()
            .title(crate::tr("Preview"))
            .content_width(780)
            .content_height(640)
            .build();
        let toolbar = adw::ToolbarView::new();
        let bar = adw::HeaderBar::new();
        for (icon, next) in [("go-previous-symbolic", false), ("go-next-symbolic", true)] {
            let button = gtk::Button::from_icon_name(icon);
            let label = if next {
                crate::tr("Next File")
            } else {
                crate::tr("Previous File")
            };
            button.set_tooltip_text(Some(&label));
            button.update_property(&[gtk::accessible::Property::Label(&label)]);
            let step = step.clone();
            button.connect_clicked(move |_| step(next));
            bar.pack_start(&button);
        }
        if browser {
            let menu = gio::Menu::new();
            for (label, action) in [
                (crate::tr("Open"), "win.open"),
                (crate::tr("Open With…"), "win.open-with"),
                (crate::tr("Properties"), "win.properties"),
            ] {
                menu.append(Some(&label), Some(action));
            }
            bar.pack_end(
                &gtk::MenuButton::builder()
                    .icon_name("view-more-symbolic")
                    .menu_model(&menu)
                    .build(),
            );
        }
        toolbar.add_top_bar(&bar);
        preview.widget().remove(&preview.scroll);
        toolbar.set_content(Some(&preview.scroll));
        dialog.set_child(Some(&toolbar));
        let keys = gtk::EventControllerKey::new();

        keys.connect_key_pressed(move |_, key, _, _| {
            if matches!(key, gtk::gdk::Key::Left | gtk::gdk::Key::Right) {
                step(key == gtk::gdk::Key::Right);
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        dialog.add_controller(keys);
        let root = self.root.clone();
        let scroll = self.scroll.clone();
        dialog.connect_closed(move |_| {
            toolbar.set_content(gtk::Widget::NONE);
            root.append(&scroll);
            closed();
        });
        dialog.present(Some(window));
    }

    pub fn new() -> Self {
        Self::with_action(automatic_action())
    }

    pub(super) fn with_action(automatic: gio::SimpleAction) -> Self {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.add_css_class("ufm-inspector");
        root.set_widget_name("ufm-inspector");
        root.set_size_request(260, -1);
        let title = gtk::Label::new(Some(&crate::tr("Preview")));
        title.add_css_class("heading");
        title.set_xalign(0.0);
        title.set_margin_top(14);
        title.set_margin_start(14);
        title.set_margin_bottom(8);
        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        bar.add_css_class("toolbar");
        title.set_hexpand(true);
        title.set_margin_top(0);
        title.set_margin_bottom(0);
        bar.append(&title);
        for (icon, label, action) in [
            (
                "view-fullscreen-symbolic",
                crate::tr("Expand Preview"),
                "win.expand",
            ),
            (
                "window-close-symbolic",
                crate::tr("Close Preview"),
                "win.preview",
            ),
        ] {
            let button = gtk::Button::from_icon_name(icon);
            button.set_tooltip_text(Some(&label));
            button.update_property(&[gtk::accessible::Property::Label(&label)]);
            button.set_action_name(Some(action));
            bar.append(&button);
        }
        root.append(&bar);
        let scroll = gtk::ScrolledWindow::new();
        scroll.set_vexpand(true);
        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.set_margin_start(14);
        content.set_margin_end(14);
        content.set_margin_top(10);
        content.set_margin_bottom(16);
        let clamp = adw::Clamp::new();
        clamp.set_maximum_size(820);
        clamp.set_child(Some(&content));
        scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        scroll.set_child(Some(&clamp));
        root.append(&scroll);
        let inspector = Self {
            root,
            content,
            video: RefCell::new(None),
            pending: Default::default(),
            scroll,
            expanded: Cell::new(false),
            automatic,
            manual: Cell::new(None),
        };
        inspector.placeholder(&crate::tr("Select a file to preview"));
        inspector
    }

    pub fn widget(&self) -> &gtk::Box {
        &self.root
    }

    pub fn clear(&self, window: &gtk::ApplicationWindow) {
        if let Some(id) = self.pending.borrow_mut().take() {
            id.remove();
        }
        forget(window);
        if let Some(video) = self.video.borrow_mut().take() {
            if let Some(stream) = video.media_stream() {
                stream.pause();
            }
            video.set_filename(None::<&Path>);
        }
        while let Some(child) = self.content.first_child() {
            self.content.remove(&child);
        }
    }

    fn placeholder(&self, message: &str) {
        let icon = gtk::Image::from_icon_name("view-reveal-symbolic");
        icon.set_pixel_size(48);
        icon.set_margin_top(48);
        icon.add_css_class("dim-label");
        self.content.append(&icon);
        let label = gtk::Label::new(Some(message));
        label.set_justify(gtk::Justification::Center);
        label.add_css_class("dim-label");
        label.set_wrap(true);
        label.set_margin_top(24);
        self.content.append(&label);
    }

    pub fn show_entries(
        &self,
        window: &gtk::ApplicationWindow,
        handle: &Handle,
        thumbs: &Pipeline,
        entries: &[Entry],
    ) {
        self.clear(window);
        let [entry] = entries else {
            if entries.is_empty() {
                self.placeholder(&crate::tr("Select a file to preview"));
            } else {
                let bytes = entries
                    .iter()
                    .filter(|e| !e.kind.is_dir())
                    .fold(0u64, |sum, e| sum.saturating_add(e.size));
                let message = crate::trn(
                    "{count} item selected · {size} in files",
                    "{count} items selected · {size} in files",
                    entries.len(),
                );
                self.placeholder(&message.replace("{size}", &ufm_core::entry::human_size(bytes)));
            }
            return;
        };
        self.scroll.vadjustment().set_value(0.);
        self.content.set_spacing(12);
        self.content.append(&header(entry));
        let details = gtk::Box::new(gtk::Orientation::Vertical, 8);
        details.add_css_class("card");
        let facts = facts(entry);
        facts.set_margin_start(12);
        facts.set_margin_end(12);
        facts.set_margin_top(12);
        facts.set_margin_bottom(12);
        details.append(&facts);
        self.content.append(&details);
        let content = self.content.downgrade();
        let entry_copy = entry.clone();
        let weak = window.downgrade();
        let handle = handle.clone();
        let thumbs = thumbs.clone();
        let pending = self.pending.clone();
        let id = glib::timeout_add_local_once(std::time::Duration::from_millis(75), move || {
            pending.borrow_mut().take();
            let (Some(content), Some(window)) = (content.upgrade(), weak.upgrade()) else {
                return;
            };
            let entry = &entry_copy;
            if entry.kind == ufm_core::EntryKind::Directory
                && let Some(path) = entry.location.as_path()
            {
                let heading = gtk::Label::new(Some(&crate::tr("Contents")));
                heading.set_xalign(0.);
                heading.add_css_class("heading");
                content.append(&heading);
                let label = value_label(&crate::tr("Reading…"));
                content.append(&label);
                let token = NEXT_TOKEN.with(|next| {
                    let token = next.get();
                    next.set(token + 1);
                    token
                });
                PENDING.with(|p| {
                    p.borrow_mut().push(Pending {
                        token,
                        label,
                        window: window.as_ptr() as usize,
                    })
                });
                start(&handle, token, path, true);
            } else if let Some(image) = picture(&thumbs, entry) {
                let frame = gtk::Overlay::new();
                let pic = gtk::Picture::new();
                pic.set_can_shrink(true);
                pic.set_alternative_text(Some(&entry.name));
                pic.set_height_request(180);
                image
                    .bind_property("paintable", &pic, "paintable")
                    .sync_create()
                    .build();
                image.set_visible(false);
                // Keep the facts in place while decoding. A failed image
                // leaves a useful file inspector without an empty frame.
                frame.set_visible(false);
                let weak_frame = frame.downgrade();
                pic.connect_paintable_notify(move |pic| {
                    if let Some(frame) = weak_frame.upgrade() {
                        frame.set_visible(pic.paintable().is_some());
                    }
                });
                frame.set_vexpand(true);
                frame.set_child(Some(&pic));
                frame.add_overlay(&image);
                content.prepend(&frame);
            } else if let Some(text) = text(&window, &handle, entry) {
                text.set_vexpand(true);
                content.prepend(&text);
            }
        });
        *self.pending.borrow_mut() = Some(id);
        if super::trash::is_stored(&entry.location) {
            let details = gtk::Label::new(None);
            details.set_wrap(true);
            details.set_selectable(true);
            details.set_xalign(0.0);
            self.content.append(&details);
            let location = entry.location.clone();
            let details = details.downgrade();
            glib::spawn_future_local(async move {
                let item = gio::spawn_blocking(move || super::trash::find(&location)).await;
                if let (Some(details), Ok(Some(item))) = (details.upgrade(), item) {
                    let message = crate::tr("Original location: {path}\nDeleted: {date}");
                    details.set_text(
                        &message
                            .replace("{date}", &item.deleted)
                            .replace("{path}", &item.original.to_string_lossy()),
                    );
                }
            });
        }

        let is_media = entry
            .mime
            .as_deref()
            .is_some_and(|m| m.starts_with("video/") || m.starts_with("audio/"));
        if is_media && let Some(path) = entry.location.as_path() {
            let play = gtk::Button::with_label(&crate::tr("Play preview"));
            play.set_margin_top(12);
            let video = gtk::Video::new();
            video.set_autoplay(false);
            video.set_size_request(180, 160);
            video.set_vexpand(true);
            let error = value_label(&crate::tr("This media cannot be played here."));
            error.set_visible(false);
            self.content.append(&error);
            video.connect_media_stream_notify(move |video| {
                if let Some(stream) = video.media_stream() {
                    let error = error.clone();
                    error.set_visible(stream.error().is_some());
                    stream.connect_error_notify(move |stream| {
                        error.set_visible(stream.error().is_some())
                    });
                }
            });
            video.set_visible(false);
            let source = path.to_path_buf();
            let player = video.clone();
            play.connect_clicked(move |button| {
                player.set_filename(Some(&source));
                player.set_visible(true);
                if let Some(stream) = player.media_stream() {
                    stream.play();
                }
                button.set_visible(false);
            });
            self.content.prepend(&play);
            self.content.prepend(&video);
            *self.video.borrow_mut() = Some(video);
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::job::Queue;
    use crate::ui::tk;
    use ufm_core::Location;
    use ufm_core::entry::{EntryFlags, EntryKind};

    fn on_disk(name: &str, mime: Option<&str>) -> Entry {
        Entry {
            location: Location::file(Path::new("/tmp/t/tree").join(name)),
            name: name.to_string(),
            kind: EntryKind::File,
            flags: EntryFlags::WRITABLE,
            size: 4,
            allocated: None,
            modified: None,
            accessed: None,
            created: None,
            mode: Some(0o644),
            uid: None,
            gid: None,
            mime: mime.map(str::to_string),
            child_count: None,
            icon_key: "text/plain".to_string(),
        }
    }

    fn folder(name: &str) -> Entry {
        let mut entry = on_disk(name, None);
        entry.kind = EntryKind::Directory;
        entry.flags = EntryFlags::empty();
        entry.icon_key = "folder".to_string();
        entry
    }

    /// The first line of a fact list, whatever the rows turn out to be: every
    /// row is a pair, and the test below cares about the keys, not the values
    /// the fixture's timestamps would print.
    fn keys(entry: &Entry) -> Vec<String> {
        facts_of(entry).into_iter().map(|(key, _)| key).collect()
    }

    #[test]
    fn every_row_gets_size_and_modified_even_when_later_rows_are_missing() {
        // The two rows an entry always has room to say something about, even a
        // virtual one with no mode and no timestamp — they print an em dash,
        // which is the preview saying "unknown" rather than saying nothing.
        let bare = Entry {
            location: Location::computer(),
            name: "Computer".to_string(),
            kind: EntryKind::MountPoint,
            flags: EntryFlags::empty(),
            size: 0,
            allocated: None,
            modified: None,
            accessed: None,
            created: None,
            mode: None,
            uid: None,
            gid: None,
            mime: None,
            child_count: None,
            icon_key: "computer".to_string(),
        };
        assert_eq!(keys(&bare), ["Size", "Date modified"]);
    }

    #[test]
    fn a_file_with_mode_bits_says_so_and_a_folder_still_gets_a_preview() {
        assert!(keys(&on_disk("note.txt", Some("text/plain"))).contains(&crate::tr("Permissions")));
        // A folder is the common case for the key, and the popover answers it
        // with its child count — the same number the list view's column says.
        let mut dir = folder("one");
        dir.child_count = Some(3);
        assert_eq!(keys(&dir), ["Size", "Date modified", "Permissions"]);
    }

    #[test]
    fn text_is_decided_by_the_type_and_not_by_a_guess_at_the_bytes() {
        assert!(textual("text/plain"));
        assert!(textual("text/x-shellscript"));
        // The `application/` types the shared mime database registers for data
        // that is text, and which a user would expect a preview of.
        assert!(textual("application/json"));
        assert!(textual("application/x-shellscript"));
        // And the types a preview would get wrong: a PDF's first kilobyte is
        // binary noise, a photo's is a header, a directory has no bytes.
        assert!(!textual("application/pdf"));
        assert!(!textual("image/png"));
        assert!(!textual("application/octet-stream"));
    }

    #[test]
    fn only_a_real_plain_file_is_offered_as_text() {
        assert!(text_source(&on_disk("note.txt", Some("text/plain"))).is_some());
        // A folder has no bytes; a broken link's target is not this row's
        // promise; a member of an archive would cost opening the container.
        assert!(text_source(&folder("one")).is_none());
        let mut broken = on_disk("gone.txt", Some("text/plain"));
        broken.flags |= EntryFlags::BROKEN;
        assert!(text_source(&broken).is_none());
        let mut inner = on_disk("member.txt", Some("text/plain"));
        inner.location = Location::archive(Path::new("/tmp/t/a.zip"), &["member.txt"])
            .expect("a member of a container");
        assert!(
            text_source(&inner).is_none(),
            "an archive member stays behind the container"
        );
        // A row the reader could not type gets no pane: guessing from the
        // suffix would read a file named `data.txt` that holds a database.
        assert!(text_source(&on_disk("mystery", None)).is_none());
    }

    #[test]
    fn folder_summary_is_bounded_and_skips_hidden_children() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join(".private"), []).unwrap();
        assert_eq!(
            folder_summary(root.path()).as_deref(),
            Some("No visible items")
        );
        for i in 0..15 {
            std::fs::write(root.path().join(i.to_string()), []).unwrap();
        }
        let summary = folder_summary(root.path()).unwrap();
        assert!(!summary.contains(".private"));
        assert_eq!(summary.lines().count(), 7);
        assert!(summary.ends_with('…'));
    }

    #[test]
    fn a_text_head_is_cut_at_the_cap_and_marked() {
        let dir = tempfile::tempdir().expect("a directory to read from");
        let path = dir.path().join("big.txt");
        std::fs::write(&path, vec![b'a'; HEAD_BYTES + 500]).expect("a file to read");
        let got = head(&path).expect("the head should read");
        assert!(got.len() <= HEAD_BYTES + "\n\u{2026}".len());
        assert!(
            got.ends_with('\u{2026}'),
            "a cut head should say it was cut"
        );
    }

    #[test]
    fn a_small_file_is_shown_whole_and_unmarked() {
        let dir = tempfile::tempdir().expect("a directory to read from");
        let path = dir.path().join("small.txt");
        std::fs::write(&path, b"hello").expect("a file to read");
        assert_eq!(head(&path).as_deref(), Some("hello"));
    }

    #[test]
    fn bytes_with_a_nul_are_not_shown_as_text() {
        // UTF-8 accepts a NUL, so the encoding cannot be the test. Every binary
        // this program meets has one in its first kilobyte, and every text file
        // it meets has none.
        let dir = tempfile::tempdir().expect("a directory to read from");
        let path = dir.path().join("blob.txt");
        std::fs::write(&path, [b'x', 0, b'y']).expect("a file to read");
        assert_eq!(head(&path), None);
    }

    #[test]
    fn a_file_that_cannot_be_opened_previews_as_nothing_rather_than_as_an_error() {
        // The same answer a missing thumbnail gives: the popover has the facts
        // either way, and a pane that says "cannot be shown" is enough.
        assert_eq!(head(Path::new("/tmp/t/definitely-not-here.txt")), None);
    }

    #[test]
    fn an_empty_file_previews_as_empty_rather_than_as_nothing() {
        let dir = tempfile::tempdir().expect("a directory to read from");
        let path = dir.path().join("empty.txt");
        std::fs::write(&path, b"").expect("a file to write");
        assert_eq!(head(&path).as_deref(), Some(""));
    }

    #[test]
    fn the_popover_holds_the_row_s_facts_and_nothing_else_until_a_reply_arrives() {
        tk::ui(|| {
            let app = gtk::Application::new(None::<&str>, gio::ApplicationFlags::NON_UNIQUE);
            app.register(None::<&gio::Cancellable>)
                .expect("test application");
            let window = gtk::ApplicationWindow::new(&app);
            let listing = gtk::Button::with_label("listing");
            window.set_child(Some(&listing));
            window.present();
            listing.grab_focus();
            let preview = Preview::install(&window);
            assert!(!preview.is_visible(), "a fresh preview is closed");
            // A pipeline with no handle refuses requests, which is the state a
            // test is in: the picture pane is then absent, and what is left is
            // exactly the part that must never depend on a decode.
            let thumbs = Pipeline::new();
            let queue = Queue::without_source().expect("a pipe can be made");
            let entry = on_disk("note.txt", Some("application/pdf"));
            preview.toggle(&window, &queue.handle(), &thumbs, &entry);
            assert!(preview.is_visible(), "toggle opens it");
            let content = preview.pop.child().expect("the popover should have a body");
            let names = find(&content, "ufm-preview-title").expect("the title should be there");
            let title = names.downcast_ref::<gtk::Label>().expect("a label");
            assert_eq!(title.text(), "note.txt");
            // A PDF gets no text pane and, with no pipeline handle, no picture
            // pane — only the facts, which is the honest minimum.
            assert!(find(&content, "ufm-preview-text").is_none());
            assert!(find(&content, "ufm-preview-image").is_none());
            preview.hide(&window);
            assert!(!preview.is_visible(), "hide closes it");
            window.close();
        });
    }

    #[test]
    fn a_text_row_gets_a_placeholder_and_its_reply_lands_in_it() {
        tk::ui(|| {
            let app = gtk::Application::builder()
                .application_id("org.uflinux.FileManager.preview.text.test")
                .flags(gio::ApplicationFlags::NON_UNIQUE)
                .build();
            app.register(None::<&gio::Cancellable>)
                .expect("test application");
            let window = gtk::ApplicationWindow::new(&app);
            let preview = Preview::install(&window);
            let thumbs = Pipeline::new();
            let queue = Queue::without_source().expect("a pipe can be made");
            let entry = on_disk("note.txt", Some("text/plain"));
            preview.toggle(&window, &queue.handle(), &thumbs, &entry);
            let content = preview.pop.child().expect("a body");
            let node = find(&content, "ufm-preview-text").expect("a text pane for a text file");
            let label = node.downcast_ref::<gtk::Label>().expect("a label");
            assert_eq!(
                label.text(),
                crate::tr("(Reading…)"),
                "the pane starts honest"
            );
            // The reply, delivered the way the window's event handling does.
            let token = PENDING
                .with(|pending| pending.borrow().first().map(|item| item.token))
                .expect("the read should be registered");
            arrived(token, Some("hello"));
            assert_eq!(label.text(), "hello");
            // An answer for a preview that has gone is dropped, not painted
            // somewhere else.
            preview.hide(&window);
            arrived(token, Some("late"));
            assert_eq!(
                label.text(),
                "hello",
                "a dismissed preview keeps what it said"
            );
        });
    }

    #[test]
    fn opening_twice_closes_and_reopening_forgets_the_previous_read() {
        tk::ui(|| {
            let app = gtk::Application::builder()
                .application_id("org.uflinux.FileManager.preview.toggle.test")
                .flags(gio::ApplicationFlags::NON_UNIQUE)
                .build();
            app.register(None::<&gio::Cancellable>)
                .expect("test application");
            let window = gtk::ApplicationWindow::new(&app);
            let preview = Preview::install(&window);
            let thumbs = Pipeline::new();
            let queue = Queue::without_source().expect("a pipe can be made");
            let entry = on_disk("note.txt", Some("text/plain"));
            preview.toggle(&window, &queue.handle(), &thumbs, &entry);
            preview.toggle(&window, &queue.handle(), &thumbs, &entry);
            assert!(!preview.is_visible(), "the same key that opens also closes");
            preview.toggle(&window, &queue.handle(), &thumbs, &entry);
            let stale = PENDING.with(|pending| pending.borrow().len());
            assert_eq!(stale, 1, "one open preview is one outstanding read");
            preview.hide(&window);
        });
    }

    /// Depth-first search by widget name, the way the other UI modules read
    /// their own trees.
    fn find<W: IsA<gtk::Widget>>(root: &W, name: &str) -> Option<gtk::Widget> {
        let root: &gtk::Widget = root.as_ref();
        for child in root.observe_children().snapshot() {
            let Ok(widget) = child.downcast::<gtk::Widget>() else {
                continue;
            };
            if widget.widget_name() == name {
                return Some(widget);
            }
            if let Some(deeper) = find(&widget, name) {
                return Some(deeper);
            }
        }
        None
    }
}
