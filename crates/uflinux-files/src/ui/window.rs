//! The window: header bar, sidebar, one view, and the navigation between them.
//!
//! Everything that can take longer than a frame runs on a worker thread and
//! reports back through [`crate::ui::job`]. The window itself is bookkeeping: a
//! history of locations, the listing currently on screen, and the cancellation
//! flag of the read in flight.
//!
//! Two ownership rules run through this file.
//!
//! The controllers are kept alive by a thread-local list rather than by the GTK
//! window they drive. Storing one on the other would make the pair own each
//! other and survive being closed, with the listing still attached.
//!
//! Signal handlers hold weak references back to the components they watch. A
//! handler is owned by the widget it watches, so a strong reference back would be
//! a cycle: `Panel` would own the closure that owns the `Panel`, and closing the
//! window would free nothing.

use std::cell::Cell;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime};

// Adwaita's prelude re-exports gtk's, so importing both would be a duplicate.
use adw::prelude::*;
use glib::Propagation;
use glib::variant::ToVariant;

use ufm_core::Location;
use ufm_core::Starred;
use ufm_core::config::{Bookmark, Bookmarks, Preferences, ViewMode};
use ufm_core::entry::{Entry, EntryFlags};
use ufm_core::location::VirtualDir;
use ufm_core::paths;
use ufm_core::sort::{SortField, SortKey};
use ufm_mount::table::MountRecord;
use ufm_vfs::{Cancel, FsHints, Readers};

use super::clipboard;
use super::columns::Columns;
use super::computer::{self, Card, CardId, ComputerView};
use super::conflict;
use super::connect;
use super::create;
use super::devices;
use super::extract;
use super::job::{Event, Handle, Queue, ReadId};
use super::jobs::Jobs;
use super::openwith;
use super::ops;
use super::panel::{Panel, Place};
use super::popup::{self, Popup};
use super::preview::{self, Inspector};
use super::props;
use super::recent;
use super::row::{Row, format_items};
use super::search::{Found, Outcome, Search};
use super::thumb::Pipeline;
use super::transfer;
use super::view::View;
use super::watch::Live;
use super::{trash, undo};
use crate::runner::{Layout, Report, Runner};
mod admin;
pub(super) mod desktop_menu;
pub(super) mod drops;
mod links;
pub(super) mod packages;
mod tabs;
mod zoom;
use tabs::Deck;

// The windows this process has open. A window leaves the list when it is
// closed, which is what frees its widgets and the listing they hold. The list is
// also how a change to a file two windows share reaches both of them: see
// [`living`].
thread_local! {
    static STALE_MOUNTS: RefCell<std::collections::HashSet<PathBuf>> = RefCell::new(std::collections::HashSet::new());
    static MOUNT_WATCH: Cell<bool> = const { Cell::new(false) };
    static SWEEPING: Cell<bool> = const { Cell::new(false) };
    static CHECKING_MOUNTS: Cell<bool> = const { Cell::new(false) };
    static DEVICES: RefCell<Vec<Card>> = const { RefCell::new(Vec::new()) };
    static ATTEMPTED: RefCell<std::collections::HashSet<String>> = RefCell::new(std::collections::HashSet::new());
    static DRIVE_BUSY: RefCell<std::collections::HashSet<PathBuf>> = RefCell::default();
    static OPEN: RefCell<Vec<Window>> = const { RefCell::new(Vec::new()) };
}

/// The state of every window this process has open.
///
/// Cloned out rather than visited in place: the callers repaint widgets, and a
/// repaint can end with a window closing, which would want to take that window
/// out of the list while it is still being held.
fn by_slot(slot: &glib::WeakRef<gtk::Box>) -> Option<Ctx> {
    let slot = slot.upgrade()?;
    OPEN.with(|o| {
        o.borrow()
            .iter()
            .find(|t| t.ctx.slot == slot)
            .map(|t| t.ctx.clone())
    })
}
fn living() -> Vec<Ctx> {
    OPEN.with(|open| {
        open.borrow()
            .iter()
            .map(|window| window.ctx.clone())
            .collect()
    })
}

/// A small JSON file that every open window reads and any of them may write.
///
/// The trait exists to make one rule impossible to forget: a change to one of
/// these files is applied to what the file says *now*, never to the copy a window
/// loaded when it opened. Writing the copy back whole is what falls out of holding
/// a list in memory and saving it on every change, and it is what loses a row —
/// the window that saves last overwrites whatever the other one saved first,
/// including the row the user was looking at in the first window.
///
/// Implemented here rather than in `ufm_core` because the reason is two windows on
/// one screen and not the file format. The crate's own `load`/`save` stay what
/// they always were: the plain read and write of one copy.
trait Store: Sized {
    /// The file's contents right now. A file that cannot be read — absent, or
    /// truncated by a crash mid-write — reads as empty, which is what a window
    /// opening on one has always done.
    fn read() -> Self;
    fn write(&self);
}

impl Store for Starred {
    fn read() -> Self {
        Self::load(&Self::path()).unwrap_or_default()
    }

    fn write(&self) {
        let _ = self.save(&Self::path());
    }
}

impl Store for Bookmarks {
    fn read() -> Self {
        Self::load(&Self::path()).unwrap_or_default()
    }

    fn write(&self) {
        let _ = self.save(&Self::path());
    }
}

impl Store for Preferences {
    fn read() -> Self {
        Self::load(&Self::path()).unwrap_or_default()
    }

    fn write(&self) {
        let _ = self.save(&Self::path());
    }
}

/// Change the star list, write it, and bring every open window to the file.
///
/// `edit` runs against the file's own contents and answers `None` when there was
/// nothing to change, which leaves the file alone — the answer a command needs
/// when the row it was asked about has already gone away.
///
/// The read happens inside this call, so an edit lands on top of whatever another
/// window, another program, or an earlier run wrote, rather than on top of this
/// window's copy. What that cannot fix is two windows editing the file inside the
/// moment between this read and the rename that closes the write; at these sizes
/// the moment is microseconds, and the loser of that race loses the one row it was
/// writing rather than every row the winner did not touch.
///
/// Every window in [`OPEN`] is then told, including the one whose command got
/// here. A badge is not something the filesystem stores, so a window that is not
/// told goes on drawing the star the user just took off somewhere else — and
/// re-reading the folder would not settle it either, for the same reason.
///
/// The window that asked is passed in as `shared` rather than looked for in that
/// list, so that its own copy is brought current whatever point in its life the
/// call is made at. The list is for the *other* windows, and every caller here is
/// an action handler or a worker's answer, which has a window on screen to reach.
fn edit_stars<R>(shared: &Rc<Shared>, edit: impl FnOnce(&mut Starred) -> Option<R>) -> Option<R> {
    let mut current = Starred::read();
    let answer = edit(&mut current)?;
    current.write();
    *shared.starred.borrow_mut() = current.clone();
    for other in living() {
        *other.shared.starred.borrow_mut() = current.clone();
        refresh_badges(&other);
    }
    Some(answer)
}

/// Change the bookmark list, write it, and bring every open window to the file.
///
/// [`edit_stars`] in every respect but the repaint: the sidebar is a rendering of
/// this list, so what a window that was not asked has to notice is a row
/// appearing, going, or moving. `shared` is the asking window's, for the reason
/// given there.
fn edit_bookmarks<R>(
    shared: &Rc<Shared>,
    edit: impl FnOnce(&mut Bookmarks) -> Option<R>,
) -> Option<R> {
    let mut current = Bookmarks::read();
    let answer = edit(&mut current)?;
    current.write();
    *shared.bookmarks.borrow_mut() = current.clone();
    for other in living() {
        *other.shared.bookmarks.borrow_mut() = current.clone();
        repaint_places(&other);
    }
    Some(answer)
}

/// Change one preference, writing it onto the file's own contents.
///
/// The same read-modify-write [`edit_stars`] does, minus the broadcast, because the
/// two are not the same problem. The star list and the bookmark list are
/// collections the user built a row at a time, and losing one of those rows is
/// losing something the user made. What is in here is a window's answer about how
/// to draw — a mode for one folder, a switch — and re-applying a switch to a window
/// that did not ask for it means re-reading its folder and re-binding its rows on
/// account of a change made somewhere else. So a second window can keep a checkmark
/// the file no longer agrees with until it is reopened. The file is right, which is
/// what the next window reads.
///
/// Takes the window's own state rather than a [`Ctx`] because the only thing to
/// update here is that window's copy — which is also what makes this testable with
/// no display and no window registered.
fn edit_prefs(shared: &Shared, edit: impl FnOnce(&mut Preferences)) {
    let mut current = Preferences::read();
    edit(&mut current);
    current.write();
    *shared.prefs.borrow_mut() = current;
}

/// What one window has to be shown once the mount table has changed anywhere.
///
/// Built from a window's own state rather than from a [`Ctx`], because the part
/// worth testing is the part that needs no widgets: which rows there are, which
/// bars, which cards, and which folder the window is standing in. Painting
/// those is the caller's business, and needs a display.
struct Followed {
    places: Vec<Place>,
    cards: Vec<Card>,
    current: Option<Location>,
    /// The mount points this window believed were shares and no longer are.
    lost: Vec<PathBuf>,
}

/// The mount points a window's own copy of the table lists.
fn mount_points(shared: &Shared) -> Vec<PathBuf> {
    let state = shared.state.borrow();
    state
        .runner
        .table()
        .iter()
        .map(|record| record.mountpoint.clone())
        .collect()
}

/// Bring one window's copy of the mount table to what the file says now, and
/// work out what that window would have to repaint.
///
/// Re-reading the file rather than handing over the asker's table: every
/// mutation writes it, so following it also picks up a change made by something
/// with no window at all — `--sweep-mounts`, or a second copy of this
/// application. The kernel is re-read with it, since a share can stop being a
/// mount with nobody asking, which is the one change no command reports.
///
/// The filesystem cache goes unconditionally. It is the cheapest thing in this
/// process to re-probe, every event reaching here is one a user waited for, and
/// a rule with four exceptions arguing about which rare event may skip a
/// `statvfs` is worth less than being uniformly right.
fn follow_mounts(shared: &Rc<Shared>) -> Followed {
    let was = mount_points(shared);
    let connected: Vec<_> = {
        let state = shared.state.borrow();
        state
            .runner
            .table()
            .iter()
            .filter(|r| state.runner.listed_mount(&r.mountpoint))
            .map(|r| r.mountpoint.clone())
            .collect()
    };
    {
        shared.state.borrow_mut().runner.reload();
    }
    shared.readers.clear_fs_cache();
    let now: Vec<_> = {
        let state = shared.state.borrow();
        STALE_MOUNTS.with_borrow_mut(|stale| stale.retain(|p| state.runner.listed_mount(p)));
        state
            .runner
            .table()
            .iter()
            .filter(|r| {
                !connected.contains(&r.mountpoint) || display_state(&state.runner, &r.id).alive()
            })
            .map(|r| r.mountpoint.clone())
            .collect()
    };
    Followed {
        places: places(shared),
        cards: card_data(shared),
        current: shared.state.borrow().current.clone(),
        lost: was.into_iter().filter(|path| !now.contains(path)).collect(),
    }
}

/// Tell every open window to follow the mount table.
///
/// No parameters, because there is nothing useful to pass. Each window compares
/// what its own table said with what the file says now, and that one comparison
/// covers a share appearing, a share being let go, a record being forgotten and
/// a sweep detaching something while nobody was looking — without a new call in
/// `ufm-mount` and without the asker describing what it did.
///
/// Tabs inside a detached share return to Network and drop their cached listings.
/// Other tabs keep their current location.
fn tell_windows_about_mounts() {
    for other in living() {
        let followed = follow_mounts(&other.shared);
        if let Some(panel) = other.panel.upgrade() {
            panel.set_places(followed.places.clone());
        }
        paint_cards(&other, &followed.cards);
        if let Some(location) = followed.current.as_ref() {
            select_place(&other, location);
            tint_header(&other, location, None);
        }
        for path in &followed.lost {
            other.shared.readers.invalidate_around(path);
        }
        if followed
            .current
            .as_ref()
            .and_then(Location::as_path)
            .is_some_and(|p| followed.lost.iter().any(|lost| p.starts_with(lost)))
        {
            navigate(&other, Location::Virtual(VirtualDir::Network), true);
        }
    }
}

/// How often to look for a mount that has gone idle. The threshold itself belongs
/// to [`crate::runner`], so a window and `--sweep-mounts` cannot disagree about
/// how long a share is allowed to sit unused.
const SWEEP_INTERVAL: Duration = Duration::from_secs(60);

/// The window's state, with the two lists it shares with every other window read
/// once and kept in memory.
///
/// Both are read here rather than per listing: each is small, and every listing is
/// stamped against them, which is what keeps a badge off a disk read. Neither is
/// the file: [`edit_stars`] and [`edit_bookmarks`] apply a change to the file's own
/// contents rather than to this copy, and both then put the file's contents back
/// into this copy, for every window open. A window opened later picks up what an
/// earlier one saved because this runs per window; two windows that are both open
/// agree because of those two functions, not because of this one.
fn shared_state(prefs: Preferences, readers: Arc<Readers>, start: &Location) -> Rc<Shared> {
    Rc::new(Shared {
        prefs: RefCell::new(prefs),
        starred: RefCell::new(Starred::read()),
        bookmarks: RefCell::new(Bookmarks::read()),
        state: RefCell::new(State::new(start)),
        readers,
        missed: Cell::new(false),
        reading: Cell::new(false),
        restore_drop: RefCell::default(),
        spoken: RefCell::new(None),
    })
}

// Measure the contents before presentation so the compositor can place the
// complete window. The sidebar itself is scrollable and reports a smaller size.
fn sidebar_scroll(widget: &gtk::Widget) -> Option<gtk::ScrolledWindow> {
    if let Some(scroll) = widget.downcast_ref::<gtk::ScrolledWindow>() {
        return Some(scroll.clone());
    }
    let mut child = widget.first_child();
    while let Some(w) = child {
        if let Some(scroll) = sidebar_scroll(&w) {
            return Some(scroll);
        }
        child = w.next_sibling();
    }
    None
}

fn initial_height(content: i32, header: i32, bound: i32) -> i32 {
    (content + header).max(680).min(bound.max(1))
}

fn fit_initial_sidebar(window: &gtk::ApplicationWindow, sidebar: &adw::Sidebar) {
    let Some(scroll) = sidebar_scroll(sidebar.upcast_ref()) else {
        return;
    };
    let Some(child) = scroll.child() else { return };
    let display = gtk::prelude::WidgetExt::display(window);
    let Some(monitor) = window
        .surface()
        .and_then(|s| display.monitor_at_surface(&s))
        .or_else(|| {
            display
                .monitors()
                .item(0)
                .and_downcast::<gtk::gdk::Monitor>()
        })
    else {
        return;
    };
    let height = child.measure(gtk::Orientation::Vertical, 220).1;
    let header = sidebar
        .ancestor(adw::ToolbarView::static_type())
        .and_downcast::<adw::ToolbarView>()
        .map_or(0, |nav| {
            nav.measure(gtk::Orientation::Vertical, 220).1
                - sidebar.measure(gtk::Orientation::Vertical, 220).1
        });
    let bound = monitor.geometry().height() - 40;
    window.set_default_size(1080, initial_height(height, header, bound));
}

/// Open a window showing the requested location or the configured start page.
///
/// Each window starts with the configured default view mode.
pub fn open(app: &gtk::Application, urls: &[String]) {
    let prefs = Preferences::read();
    let start = initial(urls, &prefs);
    let _ = open_at(app, start, prefs.view_mode);
}

fn open_at(app: &gtk::Application, start: Location, mode: ViewMode) -> Option<Ctx> {
    let adw_window = adw::ApplicationWindow::new(app);
    adw_window.add_css_class("uflinux-sidebar-window");
    let window: gtk::ApplicationWindow = adw_window.clone().upcast();
    window.set_default_size(1080, 680);
    let deck = Deck::new(&window);
    let ctx = add_tab(&deck, start, mode)?;
    show_cards(&ctx);
    build_content(&ctx, &deck.panel, &deck);
    adw_window.set_content(Some(&deck.overview));
    wire_jobs(&ctx);
    wire_close(&window);
    deck.install();
    deck.layout();
    app.add_window(&window);
    // Give the initial drive scan a chance to populate the sidebar. A slow
    // device must not hold up the window or resize it after it has opened.
    let weak = Rc::downgrade(&deck);
    deck.initial.set(Some(glib::timeout_add_local_once(
        Duration::from_millis(80),
        move || {
            if let Some(deck) = weak.upgrade() {
                deck.initial.take();
                present_initial(&deck);
            }
        },
    )));
    watch_mounts();
    Some(ctx)
}

fn add_tab(deck: &Rc<Deck>, start: Location, mode: ViewMode) -> Option<Ctx> {
    build_tab(
        deck,
        start,
        mode,
        gtk::Box::new(gtk::Orientation::Vertical, 0),
    )
}
fn build_tab(deck: &Rc<Deck>, start: Location, mode: ViewMode, slot: gtk::Box) -> Option<Ctx> {
    let window = deck.window.upgrade()?;
    let prefs = Preferences::read();
    let key = prefs.sort_for(&start);
    let readers = deck.readers.clone();
    let panel = deck.panel.clone();
    let thumbs = deck.thumbs.clone();
    let popup = deck.popup.clone();
    let preview = deck.preview.clone();
    let view = Rc::new(View::new(key, thumbs.clone()));
    super::filetypes::SHOW_EXTENSIONS.set(prefs.show_extensions);
    view.set_mode_at(mode, zoom::pixels(&prefs, mode));
    let columns = Rc::new(Columns::new(
        Arc::clone(&readers),
        key,
        prefs.show_hidden,
        thumbs.clone(),
    ));
    columns.set_icon_size(zoom::pixels(&prefs, ViewMode::Columns));
    let banner = banner_bar();
    let address = gtk::Entry::new();
    address.set_text(&address_text(&start));
    // The bar starts out knowing the same folder the window will open on and
    // with the same rule about dotfiles, so that its first query cannot return a
    // dotfile the view would have hidden.
    let find = Search::new(&prefs.search_scope, prefs.search_content, prefs.show_hidden);
    // The cards for `computer://`, built empty. The window is what fills them in,
    // because the mount table and the capacities live in the window's state.
    let computer = Rc::new(ComputerView::new());
    let network = Rc::new(ComputerView::network());
    DEVICES.with(|devices| network.set_devices(devices.borrow().clone()));

    let shared = shared_state(prefs, readers, &start);

    // The presentations that are not the grid/list stack.
    let modes = mode_stack(&view, &columns, &computer, &network, mode);

    let ctx = Ctx {
        deck: Rc::downgrade(deck),
        slot,
        caption: gtk::Label::new(None),
        window: window.downgrade(),
        panel: Rc::downgrade(&panel),
        view: Rc::downgrade(&view),
        columns: Rc::clone(&columns),
        computer: Rc::clone(&computer),
        network: Rc::clone(&network),
        applications: Default::default(),
        modes,
        address,
        mode: Rc::new(Cell::new(mode)),
        admin: Rc::default(),
        authenticating: Rc::default(),
        admin_header: admin::header(),
        normal: gtk::Box::new(gtk::Orientation::Vertical, 0),
        body: gtk::Box::new(gtk::Orientation::Vertical, 0),
        zoom: gtk::Adjustment::new(0., 0., 8., 1., 1., 0.),
        header: adw::HeaderBar::new(),
        header_tint: Rc::default(),
        title: gtk::Stack::new(),
        banner,
        trash_actions: gtk::Box::new(gtk::Orientation::Horizontal, 8),
        search: Rc::new(RefCell::new(None)),
        find,
        shared: Rc::clone(&shared),
        handle: Rc::new(RefCell::new(None)),
        popup: Rc::clone(&popup),
        writable: Rc::new(Cell::new(false)),
        writable_query: Rc::default(),
        preview: Rc::clone(&preview),
        // Configured by `build_content`, which is where their neighbours exist.
        sidebar_split: deck.sidebar.clone(),
        inspector_split: deck.inspector.clone(),
        jobs: deck.jobs.clone(),
        thumbs: thumbs.clone(),
        // Filled in right after the queue, because the answer to a change is a
        // re-read and a re-read needs somewhere to report to.
        live: Rc::new(RefCell::new(None)),
    };

    let queue = match Queue::new({
        let ctx = ctx.clone();
        move |event| apply(&ctx, event)
    }) {
        Ok(queue) => queue,
        Err(error) => {
            // Without the wake-up pipe no listing can ever be delivered, so say
            // so in the terminal rather than showing an empty window forever.
            eprintln!("uflinux-files: cannot set up the listing pipe: {error}");
            return None;
        }
    };
    *ctx.handle.borrow_mut() = Some(queue.handle());
    ctx.columns.set_handle(queue.handle());
    ctx.columns
        .set_widths(shared.prefs.borrow().column_widths_px.clone());
    ctx.columns.on_resize({
        let shared = shared.clone();
        move |widths| edit_prefs(&shared, |prefs| prefs.column_widths_px = widths)
    });
    // Previews travel on the same pipe as listings. A second one would be a
    // second fd source waking the main loop to do the same work.
    let live = watch_for(&ctx);
    wire_find(&ctx);
    let filter = folder_filter(&ctx);
    *ctx.search.borrow_mut() = Some(filter);
    deck.headers.add_child(&header(&ctx));
    deck.headers.add_child(&ctx.admin_header);
    build_page(&ctx, &view);
    ctx.slot.append(&ctx.body);
    panel.set_places(places(&shared));
    wire_handlers(&panel, &view, &columns, &ctx);
    drops::install_page(&ctx, &view);

    OPEN.with(|open| {
        open.borrow_mut().push(Window {
            top: window,
            _deck: deck.clone(),
            ctx: ctx.clone(),
            _panel: panel,
            _view: view,
            _columns: columns,
            _computer: computer,
            _shared: shared,
            _thumbs: thumbs,
            _queue: queue,
            _live: live,
            _popup: popup,
            _preview: preview,
        });
    });
    deck.attach(&ctx);
    navigate(&ctx, start, false);
    Some(ctx)
}

/// The presentations, in a stack that shows whichever one the preferences say
/// this folder should use.
///
/// Columns is a sibling of the view rather than a child of it, because it keeps
/// one model per folder instead of one model for the window. The cards are a
/// sibling for the same reason: they are not a listing, and a folder's rows have
/// nothing to do with a set of filesystems.
///
/// The pages are titled rather than left bare because an `AdwViewSwitcher` builds
/// its buttons out of the page titles and icons: with a `GtkStack` this function
/// only had to name its children, and the header had to grow three toggle buttons
/// that repeated in code what the stack already knew.
///
/// The two card pages are hidden from the switcher. They are places rather than
/// ways of looking at a place — the window navigates into them and out of them on
/// its own — and a page that is only ever visible for `computer://` would spend
/// half its life greyed out.
fn mode_stack(
    view: &View,
    columns: &Columns,
    computer: &ComputerView,
    network: &ComputerView,
    mode: ViewMode,
) -> adw::ViewStack {
    let modes = adw::ViewStack::new();
    let view_page = modes.add_named(view.widget(), Some("view"));
    // Grid and list are the same page: the view swaps its own presentation inside
    // `view.widget()`, so the title says which of the two is showing. Columns
    // opens on its own page, so the view page is not what is on screen and starts
    // out saying "Grid"; `retitle_view_page` corrects it the first time it is.
    let shown = if mode == ViewMode::List {
        mode
    } else {
        ViewMode::Grid
    };
    view_page.set_title(Some(shown.label()));
    view_page.set_icon_name(Some(shown.icon_name()));
    let columns_page = modes.add_named(columns.widget(), Some("columns"));
    columns_page.set_title(Some(&crate::tr("Columns")));
    columns_page.set_icon_name(Some("view-dual-symbolic"));
    let computer_page = modes.add_named(computer.widget(), Some("computer"));
    computer_page.set_visible(false);
    let network_page = modes.add_named(network.widget(), Some("network"));
    network_page.set_visible(false);
    modes.set_hhomogeneous(false);
    modes.set_vhomogeneous(false);
    modes.set_hexpand(true);
    modes.set_vexpand(true);
    if mode == ViewMode::Columns {
        modes.set_visible_child_name("columns");
    }
    modes
}

/// Keep the switcher's button honest about the page it is showing.
///
/// Grid and list share one page, so the page's title cannot be set once at build
/// time: the view changes presentation without changing the stack's visible child,
/// and a button that went on saying "List" over a grid is worse than no title at
/// all.
///
/// Columns is the exception. It is a page of its own, so when it is up this page is
/// off screen and the label it already carries is the one it will need when the
/// user comes back to it. Naming it "Columns" too would hand the switcher two
/// buttons with the same name, one of them describing a page that is not showing.
fn retitle_view_page(ctx: &Ctx) {
    let Some(view) = ctx.view.upgrade() else {
        return;
    };
    let mode = view.mode();
    let (ViewMode::Grid | ViewMode::List) = mode else {
        return;
    };
    let page = ctx.modes.page(view.widget());
    page.set_title(Some(&crate::tr(mode.label())));
    page.set_icon_name(Some(mode.icon_name()));
}

/// Drop the window from the list that keeps its widgets alive.
///
/// Nothing is saved here. Every preference this window can change is written by the
/// command that changes it, onto the file's own contents (see [`edit_prefs`]), and
/// writing this window's whole copy of the set on the way out is the same mistake
/// the star list had, in a file with less in it: it loses a folder's mode rather
/// than a bookmark. The handler holds a weak reference rather than the window
/// itself: it is owned by the window, and a strong reference back would be the
/// cycle this file's second ownership rule is about.
fn wire_close(window: &gtk::ApplicationWindow) {
    let weak = window.downgrade();
    window.connect_close_request(move |_window| {
        if let Some(window) = weak.upgrade() {
            if let Some(deck) = living()
                .into_iter()
                .find(|c| c.window == weak)
                .and_then(|c| c.deck.upgrade())
            {
                deck.preview.clear(&window);
            }
            OPEN.with(|open| {
                let mut open = open.borrow_mut();
                open.retain(|w| w.top != window);
            });
        }
        Propagation::Proceed
    });
}

/// Say what the window should do about an answer from the index.
///
/// Registered here rather than in `wire_handlers` because the bar reports to the
/// window rather than to a widget: the answer replaces the listing, which is the
/// window's own state, and the columns have to be told to stand aside.
fn wire_find(ctx: &Ctx) {
    ctx.find.on_reply({
        let slot = ctx.slot.downgrade();
        move |outcome| {
            let Some(ctx) = by_slot(&slot) else { return };
            match outcome {
                Outcome::Cleared => restored(&ctx),
                Outcome::Found(page) => found(&ctx, page),
                Outcome::Failed(message) => show_banner(&ctx, &message),
            }
        }
    });
}

/// Synchronize window actions with local jobs and the shared transfer hub.
fn wire_jobs(ctx: &Ctx) {
    let window = ctx.window.clone();
    ctx.jobs.on_change(move |status| {
        if let Some(window) = window.upgrade() {
            enable(&window, "cancel", status.running);
            enable(&window, "undo", status.undoable);
            enable(&window, "pause", status.running);
            enable(&window, "transfer", status.running);
            // Pause changes in the popover and detail dialogs reach this action too.
            state(&window, "pause", status.paused);
        }
    });
    // What the transfer table may ask of a window that is still open: the record of a
    // copy whose own window has closed, and one repaint when the dialog holds a job.
    // The closure holds the table weakly, which is what lets a closed window be
    // forgotten rather than kept alive by its own transfers.
    let weak = Rc::downgrade(&ctx.jobs);
    transfer::witness(ctx.jobs.liveness(), move |ask| {
        let Some(jobs) = weak.upgrade() else {
            return;
        };
        match ask {
            transfer::Ask::Undo(record) => jobs.record(record),
            transfer::Ask::Refresh => jobs.refresh(),
        }
    });
}

/// The pane's share of a split of a known total width.
///
/// `AdwOverlaySplitView` stores its sidebar width as a fraction rather than a
/// pixel count, while the preferences file has always held pixels. This is the
/// only place the two meet on the way in; [`persist_sidebar_width`] is the way
/// back out.
fn sidebar_fraction(px: f64, total: f64) -> f64 {
    px / total
}

/// Write a split view's current sidebar width back to the preferences.
///
/// The handler fires whenever the fraction changes, which — an
/// `AdwOverlaySplitView` having no drag handle of its own — means only when this
/// file sets it. It is kept because the property is the only place the width
/// lives, so it is also the only place a future resize gesture could be noticed.
///
/// The 300ms debounce is the old paned handler's, kept for the same reason: a
/// resize is a hundred notifications, and the preferences file is rewritten in
/// full each time. A pending write is cancelled rather than queued behind, so
/// what lands is the final width and not one of the widths on the way to it.
fn persist_sidebar_width(
    shared: &Rc<Shared>,
    split: &adw::OverlaySplitView,
    pending: &Rc<RefCell<Option<glib::SourceId>>>,
    range: std::ops::RangeInclusive<i32>,
    write: fn(&mut Preferences, u32),
) {
    let width = split.width();
    if width <= 0 {
        return;
    }
    let px = (split.sidebar_width_fraction() * f64::from(width)).round() as i32;
    // Out of range means the window is too narrow to have given the pane its
    // real width; remembering that would shrink the pane next time it opened.
    if !range.contains(&px) {
        return;
    }
    if let Some(id) = pending.borrow_mut().take() {
        id.remove();
    }
    let shared = Rc::clone(shared);
    let pending_next = Rc::clone(pending);
    *pending.borrow_mut() = Some(glib::timeout_add_local_once(
        Duration::from_millis(300),
        move || {
            pending_next.borrow_mut().take();
            edit_prefs(&shared, |prefs| write(prefs, px as u32));
        },
    ));
}

fn remember_sidebar_width(prefs: &mut Preferences, px: u32) {
    prefs.sidebar_width_px = px;
}

fn remember_preview_width(prefs: &mut Preferences, px: u32) {
    prefs.preview_width_px = px;
}

/// The window's body: the error strip, the search bar, the sidebar beside the
/// presentations, and the status line.
fn build_page(ctx: &Ctx, view: &View) {
    ctx.body.append(&ctx.normal);
    let content = &ctx.normal;
    content.append(&ctx.banner);
    for (label, action) in [
        (mark("Restore Selected"), "win.restore-trash"),
        (mark("Empty Trash…"), "win.empty-trash"),
    ] {
        let button = gtk::Button::with_label(&crate::tr(label));
        button.set_action_name(Some(action));
        ctx.trash_actions.append(&button);
    }
    ctx.trash_actions.set_margin_top(6);
    ctx.trash_actions.set_margin_bottom(6);
    ctx.trash_actions.set_margin_start(12);
    ctx.trash_actions.set_visible(false);
    content.append(&ctx.trash_actions);
    ctx.caption.add_css_class("heading");
    ctx.caption.set_margin_top(6);
    ctx.caption.set_margin_bottom(6);
    ctx.caption.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    ctx.caption.set_visible(false);
    content.append(&ctx.caption);
    ctx.modes.set_vexpand(true);
    content.append(&ctx.modes);
    content.append(&status_bar(ctx, view));
}
fn build_content(ctx: &Ctx, panel: &Panel, deck: &Rc<Deck>) {
    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);

    // The inspector is the right-hand pane, so it is the split's *sidebar* even
    // though it is on the end: `AdwOverlaySplitView` calls the pane that can be
    // collapsed away its sidebar, whichever side it is drawn on.
    //
    // The stored widths seed the pane directly. `AdwOverlaySplitView` has no drag
    // handle, so the pane is exactly as wide as it is told and the min/max pair
    // is what keeps a nonsense preference from taking the folder away; the
    // fraction is expressed against the width the window opens at, which is the
    // same arithmetic the old `set_position` call did.
    let prefs = ctx.shared.prefs.borrow();
    let sidebar_px = f64::from(prefs.sidebar_width_px);
    let preview_px = f64::from(prefs.preview_width_px);
    drop(prefs);

    let files = &ctx.inspector_split;
    files.set_hexpand(true);
    files.set_vexpand(true);
    files.set_sidebar(Some(ctx.preview.widget()));
    ctx.preview.automatic.connect_state_notify({
        let weak = ctx.deck.clone();
        move |_| {
            if let Some(ctx) = weak.upgrade().and_then(|d| d.active()) {
                ctx.preview.manual.set(None);
                sync_inspector_shown(&ctx);
                sync_inspector(&ctx);
            }
        }
    });
    files.set_content(Some(&deck.stage));
    files.set_sidebar_position(gtk::PackType::End);
    files.set_show_sidebar(ctx.preview.widget().is_visible());
    files.connect_show_sidebar_notify({
        let deck = ctx.deck.clone();
        move |split| {
            if !split.shows_sidebar()
                && let Some(ctx) = deck.upgrade().and_then(|d| d.active())
                && !ctx.preview.expanded.get()
                && let Some(window) = ctx.window.upgrade()
            {
                ctx.preview.clear(&window);
            }
        }
    });
    files.set_min_sidebar_width(260.0);
    files.set_max_sidebar_width(640.0);
    // Prefs hold device pixels; the widget's default unit is the font-relative
    // `sp`, which would make the stored width depend on the text scale.
    files.set_sidebar_width_unit(adw::LengthUnit::Px);
    files.set_sidebar_width_fraction(sidebar_fraction(preview_px, 1080.0));
    files.connect_sidebar_width_fraction_notify({
        let shared = Rc::clone(&ctx.shared);
        let pending = Rc::new(RefCell::new(None::<glib::SourceId>));
        move |split| {
            persist_sidebar_width(&shared, split, &pending, 260..=640, remember_preview_width);
        }
    });

    let split = &ctx.sidebar_split;
    let nav = adw::ToolbarView::new();
    nav.add_css_class("ufm-sidebar-toolbar");
    let bar = adw::HeaderBar::new();
    bar.set_title_widget(Some(&adw::WindowTitle::new(&crate::tr("Files"), "")));
    bar.pack_end(
        &gtk::MenuButton::builder()
            .icon_name("view-more-symbolic")
            .menu_model(&menu())
            .tooltip_text(crate::tr("Main Menu"))
            .build(),
    );
    nav.add_top_bar(&bar);
    nav.set_content(Some(panel.widget()));
    split.set_sidebar(Some(&nav));
    let toolbar = &deck.toolbar;
    toolbar.add_top_bar(&deck.headers);
    toolbar.add_top_bar(&deck.bar);
    content.append(files);
    toolbar.set_content(Some(&content));
    split.set_content(Some(toolbar));
    deck.overview.set_child(Some(split));
    split.set_sidebar_position(gtk::PackType::Start);
    split.set_show_sidebar(panel.widget().is_visible());
    split.set_min_sidebar_width(160.0);
    split.set_max_sidebar_width(sidebar_px.clamp(200.0, 400.0));
    split.set_sidebar_width_unit(adw::LengthUnit::Px);
    split.set_sidebar_width_fraction(sidebar_fraction(sidebar_px, 1080.0));
    split.connect_sidebar_width_fraction_notify({
        let shared = Rc::clone(&ctx.shared);
        let pending = Rc::new(RefCell::new(None::<glib::SourceId>));
        move |split| {
            persist_sidebar_width(&shared, split, &pending, 160..=400, remember_sidebar_width);
        }
    });
    // A pane drawn over the folder is a temporary thing, so Escape puts it away
    // again. When a split is not collapsed the pane is part of the layout and
    // Escape is the folder view's business, exactly as before.
    let escape = gtk::EventControllerKey::new();
    escape.connect_key_pressed({
        let deck = ctx.deck.clone();
        move |_, key, _, _| {
            let Some(ctx) = deck.upgrade().and_then(|d| d.active()) else {
                return Propagation::Proceed;
            };
            if key != gtk::gdk::Key::Escape {
                return Propagation::Proceed;
            }
            let mut closed = false;
            if ctx.sidebar_split.is_collapsed() && ctx.sidebar_split.shows_sidebar() {
                ctx.sidebar_split.set_show_sidebar(false);
                closed = true;
            }
            if ctx.inspector_split.is_collapsed() && ctx.inspector_split.shows_sidebar() {
                ctx.preview.manual.set(None);
                ctx.inspector_split.set_show_sidebar(false);
                // Hidden rather than merely unhitched: the pane stays closed
                // until the user asks for it again, which is what the old
                // overlaid child did when the width handler hid it.
                ctx.preview.widget().set_visible(false);
                if let Some(window) = ctx.window.upgrade() {
                    ctx.preview.clear(&window);
                }
                closed = true;
            }
            if closed {
                if let Some(view) = ctx.view.upgrade() {
                    view.widget().child_focus(gtk::DirectionType::TabForward);
                }
                Propagation::Stop
            } else {
                Propagation::Proceed
            }
        }
    });
    split.add_controller(escape);
}

fn show_inspector(ctx: &Ctx, visible: bool) {
    ctx.preview.widget().set_visible(visible);
    ctx.inspector_split.set_show_sidebar(visible);
}

fn sync_inspector_shown(ctx: &Ctx) {
    if !tabs::active(ctx) || ctx.preview.expanded.get() {
        return;
    }
    let has_selection = !targets(ctx).is_empty();
    let auto = ctx.preview.auto_enabled() && !ctx.inspector_split.is_collapsed();
    show_inspector(
        ctx,
        has_selection && ctx.preview.manual.get().unwrap_or(auto),
    );
}

fn selection_changed(ctx: &Ctx) {
    if !tabs::active(ctx) {
        return;
    }
    sync_ops(ctx);
    if ctx.preview.manual.get() == Some(false) || targets(ctx).is_empty() {
        ctx.preview.manual.set(None);
    }
    sync_inspector_shown(ctx);
    sync_inspector(ctx);
}

/// Everything a handler touches, by value or weakly. Handlers cannot borrow the
/// components, because they outlive the call that installed them.
#[derive(Clone)]
struct Ctx {
    deck: Weak<Deck>,
    slot: gtk::Box,
    caption: gtk::Label,
    window: glib::WeakRef<gtk::ApplicationWindow>,
    panel: Weak<Panel>,
    view: Weak<View>,
    /// Strong rather than weak: the columns widget owns the listings its panes
    /// cached, and the handlers that write into it hold this same `Rc`. The
    /// cycle is broken by the window, which is what drops the last one.
    columns: Rc<Columns>,
    /// The cards for `computer://`, for the same reason and by the same argument.
    /// Repainted by the handlers that hear about mounts, unmounts and free space.
    computer: Rc<ComputerView>,
    network: Rc<ComputerView>,
    applications: Rc<std::cell::OnceCell<Rc<super::applications::Page>>>,
    /// Grid/list against columns against the cards. The view keeps its own stack
    /// inside this one.
    modes: adw::ViewStack,
    /// The location, typed. Replaces the breadcrumb bar: the same widget serves
    /// as the header title, so there is one place that says where you are.
    address: gtk::Entry,
    /// The presentation the window is showing, kept beside the stack because a
    /// `gtk::Stack` cannot be asked which of its own pages it was configured for.
    mode: Rc<Cell<ViewMode>>,
    /// The window's vertical body: error strip, search bar, the splits,
    /// status line. The child of the `AdwToolbarView`'s content slot.
    body: gtk::Box,
    admin: Rc<RefCell<Option<Rc<admin::Session>>>>,
    authenticating: Rc<Cell<bool>>,
    admin_header: adw::HeaderBar,
    normal: gtk::Box,
    /// The header bar, stored rather than fetched from the window: an
    /// `AdwApplicationWindow` has no titlebar to fetch it from. `header` fills it
    /// in and the toolbar shows it. Its title widget is the address field.
    zoom: gtk::Adjustment,
    header: adw::HeaderBar,
    header_tint: Rc<Cell<Option<HeaderTint>>>,
    /// The header's title: the address, the folder filter and the whole-directory
    /// find bar, stacked in one slot the way Nautilus does it.
    ///
    /// A search replaces the address rather than pushing the header taller or
    /// stealing width from the buttons beside it, and because all three live in
    /// the same place there is no second toolbar row to keep in step with them.
    title: gtk::Stack,
    banner: adw::Banner,
    trash_actions: gtk::Box,
    search: Rc<RefCell<Option<gtk::SearchEntry>>>,
    /// Previews for this window's rows. The window answers for it because a
    /// reply arrives on the listing queue, and the queue reports here.
    thumbs: Pipeline,
    /// The bar that asks the index, as opposed to the filter above, which only
    /// narrows what this window already read.
    find: Search,
    shared: Rc<Shared>,
    /// Filled in once the queue exists, which is after the handlers are built.
    handle: Rc<RefCell<Option<Handle>>>,
    /// The right-click menu. Strong rather than weak: the handlers that fill it are
    /// owned by widgets inside the window, and the menu is parented to that window,
    /// so nothing else in the tree would keep it alive.
    popup: Rc<Popup>,
    writable: Rc<Cell<bool>>,
    writable_query: Rc<RefCell<Option<gio::Cancellable>>>,
    /// The right-hand selection inspector.
    preview: Rc<Inspector>,
    /// The sidebar beside the presentations, and the inspector beside those.
    ///
    /// Both are `AdwOverlaySplitView` rather than `GtkPaned`: the pair of them
    /// used to be two paned boxes inside two overlays, with a hand-written
    /// width handler that reparented each side into its overlay below a
    /// threshold and back out above it. The widget does that itself — below its
    /// threshold it simply reports `collapsed` and draws the pane over the
    /// folder — so the handler, the overlays and the two "is it currently
    /// overlaid" flags all go away with it.
    sidebar_split: adw::OverlaySplitView,
    inspector_split: adw::OverlaySplitView,
    /// Local actions and undo for the operations this window started.
    jobs: Rc<Jobs>,
    /// The folders this window has on screen, watched. `None` when the kernel
    /// refused an inotify instance, which leaves the window refreshing on
    /// navigation alone exactly as it did before there were watches.
    ///
    /// `Rc` because it is filled in after the handlers are built, and shared rather
    /// than copied like [`Ctx::handle`]. Weak inside, because the source that wakes
    /// this window up is owned by the main loop: a strong reference here would be
    /// held by a callback the watcher itself keeps alive.
    live: Rc<RefCell<Option<Weak<Live>>>>,
}

/// State shared by every handler in one window.
struct Shared {
    prefs: RefCell<Preferences>,
    /// The user's stars, kept in memory for the life of the window and saved
    /// on every change. Listings are stamped with it on their way in, which is
    /// what lets a badge appear in a folder, a search page and the collection
    /// itself from one copy of the truth.
    starred: RefCell<Starred>,
    /// The sidebar's bookmarks, kept in memory for the life of the window and
    /// saved on every change — the same shape as [`Shared::starred`], and for the
    /// same reason: the sidebar is rebuilt from it rather than read per row.
    bookmarks: RefCell<Bookmarks>,
    state: RefCell<State>,
    readers: Arc<Readers>,
    /// Whether the kernel reported a change to the folder on screen while a
    /// listing for it was already on its way from a worker.
    ///
    /// The reason this exists is the ordering. A listing is read on a worker, so
    /// the window cannot simply re-read on every event: a change arriving while a
    /// read is in flight would cancel it and start another, and a program writing
    /// ten files would cost ten walks of the folder instead of one. Such a change
    /// is noted here instead, and answered by the event that closes the read —
    /// which is also where the flag is cleared, so a burst of writes costs one
    /// extra walk rather than one per write.
    missed: Cell<bool>,
    /// Whether a listing for the folder on screen is on its way from a worker.
    ///
    /// While one is, a change reported by the watcher is only recorded rather than
    /// acted on, for the reason above. Cleared by the event that answers the read.
    reading: Cell<bool>,
    restore_drop: RefCell<Option<Box<drops::Origin>>>,
    /// A message an operation asked the strip to say, waiting out the re-read
    /// that the operation itself caused.
    ///
    /// An operation that touched the folder on screen re-reads it, and a clean
    /// read normally hides the strip — which would hide the message a fraction of
    /// a second after it appeared, leaving a user who moved, renamed or threw
    /// away a row with no answer at all. So the message is kept here and put back
    /// by the event answering the read. Only an operation's own report is kept:
    /// a read failure describes a broken folder and must not outlive the next
    /// clean read of it, while "Moved back 1 item" stays true however often the
    /// folder is walked. Navigation clears it — a message about the folder being
    /// left should not follow the window to the next one.
    spoken: RefCell<Option<String>>,
}

impl Shared {
    /// Filesystem capacity for one path, read through the same reader the
    /// listings come from so the two cannot disagree about what exists.
    fn hints(&self, path: &std::path::Path) -> FsHints {
        self.readers.local().hints(path)
    }

    /// The bookmarks, as an owned list. Copied rather than borrowed because the
    /// callers build a sidebar out of them and cannot hold the borrow across a
    /// call that repaints — the panel is free to ask what the places are while
    /// the store is still being read.
    fn bookmark_items(&self) -> Vec<Bookmark> {
        self.bookmarks.borrow().items.clone()
    }
}

/// The mutable part of one window's view of the filesystem.
struct State {
    current: Option<Location>,
    history: History,
    /// The read in flight, if any. Replaced and cancelled on every navigation.
    cancel: Option<Cancel>,
    read: Option<ReadId>,
    /// The listing as read, before the search filter. Kept so that deleting a
    /// character from the query restores rows instead of asking the disk again.
    shown: Vec<Entry>,
    /// Index results standing in for the listing, or `None` while the folder
    /// itself is on screen. Kept apart from `shown` so that putting the search
    /// bar away can bring the folder back without reading it again.
    results: Option<Vec<Entry>>,
    query: String,
    runner: Runner,
    /// What this window has picked up for a paste. Per window rather than
    /// shared: a cut in one window pasting into another would need rows that the
    /// other window has never read.
    clipboard: ops::Clipboard,
}

impl State {
    /// What the in-folder filter narrows: the results when there are results,
    /// and the folder otherwise.
    fn base(&self) -> &[Entry] {
        self.results.as_deref().unwrap_or(&self.shown)
    }
}

impl State {
    fn new(start: &Location) -> Self {
        let runner = Runner::open(Layout::system());
        let mut history = History::default();
        history.push(start.clone());
        Self {
            current: Some(start.clone()),
            history,
            cancel: None,
            read: None,
            shown: Vec::new(),
            results: None,
            query: String::new(),
            runner,
            clipboard: ops::Clipboard::default(),
        }
    }

    /// Whether `location` is still the folder on screen. Events from a read the
    /// user has navigated away from are dropped rather than painted over the
    /// folder they can no longer describe.
    fn shows(&self, location: &Location) -> bool {
        self.current.as_ref() == Some(location)
    }

    fn accepts(&self, read: ReadId, location: &Location) -> bool {
        self.read == Some(read) && self.shows(location)
    }
}

/// Where the user has been. A list with a cursor, not a stack: going back must
/// not forget the forward half of the trip.
#[derive(Clone, Debug, Default)]
pub(super) struct History {
    items: Vec<Location>,
    index: usize,
}

impl History {
    /// Record a new location, dropping everything ahead of the cursor. Going
    /// somewhere new from the middle of the history invalidates the forward
    /// branch, which is what every browser does and what users expect.
    ///
    /// The location already visited is recognised by comparing it with the entry
    /// under the cursor rather than with the tip of the list. Comparing with the
    /// tip looks equivalent and is not: after up and back, the folder gone up
    /// from is still the tip while the cursor has moved off it, and a push that
    /// then returns early leaves the cursor where it was — so the window shows
    /// the parent folder while the history believes it shows the child, and
    /// `Back` has nowhere to go from the first entry.
    pub(super) fn push(&mut self, location: Location) {
        if self
            .items
            .get(self.index)
            .is_some_and(|here| *here == location)
        {
            return;
        }
        self.items.truncate(self.index + 1);
        self.items.push(location);
        self.index = self.items.len() - 1;
    }

    pub(super) fn go_back(&mut self) -> Option<Location> {
        let next = self.index.checked_sub(1)?;
        self.index = next;
        self.items.get(next).cloned()
    }

    pub(super) fn go_forward(&mut self) -> Option<Location> {
        let next = self.index + 1;
        let location = self.items.get(next).cloned()?;
        self.index = next;
        Some(location)
    }

    pub(super) fn can_back(&self) -> bool {
        self.index > 0
    }

    pub(super) fn can_forward(&self) -> bool {
        self.index + 1 < self.items.len()
    }
}

/// The window, held by [`OPEN`] so that closing it is what frees it.
struct Window {
    _deck: Rc<Deck>,
    /// Called `top` rather than `window`: a field named after its own struct
    /// reads as a typo, and clippy says so too.
    top: gtk::ApplicationWindow,
    /// Enough to repaint this window from the outside, which is what a change made
    /// in another window needs. Held rather than reached through `_shared` because
    /// the helpers that repaint take a [`Ctx`]: they enable buttons on the window
    /// and rebuild the sidebar, and neither is something `Shared` knows about.
    /// Cheap to keep — the widgets inside it are weak or `Rc`.
    ctx: Ctx,
    _panel: Rc<Panel>,
    _view: Rc<View>,
    _columns: Rc<Columns>,
    /// Likewise the cards. Their widget is inside `modes`, which is inside the
    /// window, but the handlers that repaint them hold this `Rc` and must not be
    /// the only thing keeping the flow alive.
    _computer: Rc<ComputerView>,
    _shared: Rc<Shared>,
    /// The preview worker and its token table. Dropping this is what tells the
    /// worker to stop, so it has to outlive the widgets it paints into.
    _thumbs: Pipeline,
    /// Removing the fd source is what stops the wake-ups; the field owns it.
    _queue: Queue,
    /// Likewise the watch: dropping this detaches the source and releases the
    /// kernel watches. `None` when inotify refused an instance.
    _live: Option<Rc<Live>>,
    /// The right-click menu. Parented to `top`, so it goes with the window; held
    /// because a popover with no other owner is freed as soon as the call that
    /// built it returns.
    _popup: Rc<Popup>,
    /// Likewise the preview pane.
    _preview: Rc<Inspector>,
}

/// Where the first window should start.
fn initial(urls: &[String], prefs: &Preferences) -> Location {
    urls.iter()
        .find_map(|url| Location::parse(url).ok())
        .or_else(|| prefs.startup_location.clone())
        .unwrap_or_else(Location::computer)
}

/// Show `location`, reading it on a worker thread.
///
/// `record` says whether this is somewhere the user went to, as opposed to a
/// refresh of where they already are; a refresh must not push the history.
fn navigate(ctx: &Ctx, location: Location, record: bool) {
    ctx.shared.restore_drop.take();
    let Some(view) = ctx.view.upgrade() else {
        return;
    };
    let cancel = Cancel::new();

    {
        let mut state = ctx.shared.state.borrow_mut();
        if record {
            state.history.push(location.clone());
        }
        // The old read keeps running until it notices. Its events are dropped by
        // the check in `apply`, which is cheaper than joining the thread.
        if let Some(old) = state.cancel.replace(cancel.clone()) {
            old.cancel();
        }
        state.current = Some(location.clone());
        state.read = None;
        ctx.shared.reading.set(false);
        state.shown = Vec::new();
        state.results = None;
        state.query.clear();
        // A change noted against the folder being left says nothing about the one
        // arriving, whose listing is being read right now.
        ctx.shared.missed.set(false);
        // The same for a message about the folder being left: it is about a
        // listing that is on its way out.
        *ctx.shared.spoken.borrow_mut() = None;
        // A listing read through a mount counts as using it, so auto-unmount
        // does not cut a share the user is still looking at.
        let used = state
            .runner
            .table()
            .iter()
            .find(|record| location.is_within(&Location::file(record.mountpoint.clone())))
            .map(|record| record.id.clone());
        if let Some(id) = used {
            state.runner.touch(&id);
        }
    }
    ctx.trash_actions
        .set_visible(location.virtual_dir() == Some(VirtualDir::Trash));
    if tabs::active(ctx) {
        ctx.preview.manual.set(None);
        show_inspector(ctx, false);
    }

    prepare_folder_menu(ctx, &location);
    tabs::title(ctx, &location);
    set_address(ctx, &location);
    tint_header(ctx, &location, None);
    ctx.banner.set_revealed(false);
    // A menu left open over the folder being left would offer rows for rows that
    // are about to be replaced, and points at a widget that may not survive the
    // repaint.
    ctx.popup.hide();
    // A preview left open says what one row of the folder being left was, and a
    // text read in flight belongs to a file that may not be on screen a moment
    // later. Closing it is cheaper than tracking whether it still applies.
    if tabs::active(ctx)
        && let Some(window) = ctx.window.upgrade()
    {
        ctx.preview.clear(&window);
    }
    // Results describe a query, not this folder, so they leave when the folder
    // does. `reset` rather than `clear`: the listing coming on screen is the
    // thing that replaces them, and reporting `Cleared` here would paint over it.
    ctx.find.reset();
    ctx.find.set_folder(location.as_path());
    if let Some(entry) = ctx.search.borrow().as_ref() {
        entry.set_text("");
        entry.set_visible(false);
    }
    show_location(ctx, &location, &view);
    // Empty first, so a folder that is slow to read shows an empty view rather
    // than the folder being left. For a virtual location this also clears the
    // override the cards left in the status bar.
    view.set_entries(Vec::new());
    view.set_status(Some(&crate::tr("Loading…")));
    // A synthesized collection has no reader, and a worker that cannot answer a
    // location reports that as a failure — which is how `computer://` used to
    // arrive with a banner saying it was not a local path. The two that are
    // listings get one built here; the cards are the third presentation.
    if let Some(dir) = location.virtual_dir() {
        show_virtual(ctx, dir, &view);
        select_place(ctx, &location);
        sync_buttons(ctx);
        sync_watches(ctx);
        return;
    }
    select_place(ctx, &location);
    sync_buttons(ctx);

    spawn_read(ctx, location, cancel, &view);
    sync_watches(ctx);
}

// Collections and search results have no column chain. Keep the requested
// mode in the tab so leaving the collection restores its columns.
fn flat_mode(mode: ViewMode, child: &str) -> ViewMode {
    if mode == ViewMode::Columns && child == "view" {
        ViewMode::List
    } else {
        mode
    }
}

/// Apply the destination's presentation without recording history or reading it.
fn show_location(ctx: &Ctx, location: &Location, view: &View) {
    let mode = ctx.mode.get();
    let key = ctx.shared.prefs.borrow().sort_for(location);
    let child = presentation(location, mode);
    if child == "applications" {
        ctx.applications.get_or_init(|| {
            let page = super::applications::Page::new(ctx.view.clone());
            packages::attach(&page.widget, &ctx.slot);
            ctx.modes
                .add_named(&page.widget, Some("applications"))
                .set_visible(false);
            page
        });
    }
    view.set_mode_at(
        flat_mode(mode, child),
        zoom::pixels(&ctx.shared.prefs.borrow(), flat_mode(mode, child)),
    );
    retitle_view_page(ctx);
    view.resort(key);
    ctx.columns.resort(key);
    if tabs::active(ctx)
        && let Some(window) = ctx.window.upgrade()
    {
        if let Some(action) = window
            .lookup_action("mode")
            .and_then(|action| action.downcast::<gio::SimpleAction>().ok())
        {
            // Before the stack moves, not after: the switcher's handler reads the
            // state to decide whether a change of page is something the user asked
            // for, and a state still saying the old mode would make it answer this
            // navigation by re-running the whole mode switch.
            action.set_state(&mode_name(mode).to_variant());
        }
    }
    ctx.modes.set_visible_child_name(child);
    if child == "columns" {
        ctx.columns.show_chain(location);
    } else {
        ctx.columns.forget();
    }
}

/// Highlight the sidebar row a location belongs to, or clear the highlight.
fn select_place(ctx: &Ctx, location: &Location) {
    if !tabs::active(ctx) {
        return;
    }
    if let Some(panel) = ctx.panel.upgrade() {
        let mounts = mount_rows(&ctx.shared);
        match place_for(&ctx.shared.bookmark_items(), &mounts, location) {
            Some(place) => panel.select(&place),
            None => panel.clear_selection(),
        }
    }
}

fn display_state(runner: &Runner, id: &str) -> ufm_mount::MountState {
    use ufm_mount::MountState;
    let Some(record) = runner.table().get(id) else {
        return MountState::Absent;
    };
    if !runner.listed_mount(&record.mountpoint) {
        MountState::Absent
    } else if STALE_MOUNTS.with_borrow(|stale| stale.contains(&record.mountpoint)) {
        MountState::Stale
    } else {
        MountState::Mounted
    }
}

// One outstanding probe for all windows, separate from local hotplug discovery.
// A stuck FUSE daemon must never hold up a window or queue more probes.
fn check_mounts(ctx: &Ctx) {
    if CHECKING_MOUNTS.get() {
        return;
    }
    let points = {
        let state = ctx.shared.state.borrow();
        state
            .runner
            .table()
            .iter()
            .map(|r| {
                (
                    r.mountpoint.clone(),
                    state.runner.listed_mount(&r.mountpoint),
                )
            })
            .collect::<Vec<_>>()
    };
    if points.is_empty() {
        return;
    }
    CHECKING_MOUNTS.set(true);
    glib::spawn_future_local(async move {
        let reply = gio::spawn_blocking(move || {
            let observer = ufm_mount::monitor::Observer::new();
            let mut changed = false;
            let mut stale = std::collections::HashSet::new();
            for (path, was_mounted) in points {
                let entry = observer.points().iter().find(|p| p.path == path);
                changed |= was_mounted != entry.is_some();
                if entry.is_some_and(ufm_mount::monitor::MountPoint::fuse)
                    && observer.state(&path).needs_detach()
                {
                    stale.insert(path);
                }
            }
            (changed, stale)
        })
        .await;
        CHECKING_MOUNTS.set(false);
        if let Ok((changed, stale)) = reply
            && STALE_MOUNTS.with_borrow_mut(|old| {
                let refresh = changed || *old != stale;
                *old = stale;
                refresh
            })
        {
            tell_windows_about_mounts();
        }
    });
}

/// Put the current cards on screen, and the count of them in the status bar.
fn show_cards(ctx: &Ctx) {
    if matches!(
        ctx.modes.visible_child_name().as_deref(),
        Some("computer" | "network")
    ) {
        paint_cards(ctx, &card_data(&ctx.shared));
    }
    if let Some(deck) = ctx.deck.upgrade()
        && deck.devices.borrow().is_none()
    {
        let handle = deck.queue.handle();
        deck.devices.replace(Some(devices::subscribe(move |cards| {
            handle.send(Event::Devices { cards })
        })));
    }
}

fn present_initial(deck: &Rc<Deck>) {
    if let Some(window) = deck.window.upgrade()
        && window.application().is_some()
        && !window.is_visible()
    {
        gtk::prelude::WidgetExt::realize(&window);
        fit_initial_sidebar(&window, deck.panel.widget());
        window.present();
        if let Some(view) = deck.active().and_then(|ctx| ctx.view.upgrade()) {
            view.focus_listing();
        }
    }
}

/// Show a set of cards that has already been built, and the count of them.
///
/// Both, always. The count lives in the status bar rather than beside the cards,
/// so a window showing the cards has two places saying how many drives there
/// are, and only one of them is the card set; repainting the cards alone leaves
/// a window that started with three drives and lost one saying "3 items" over
/// two.
///
/// The bar is left alone unless the cards are what this window is showing, since
/// a mount that happened in a folder window would otherwise replace that
/// folder's count of entries with a count of filesystems.
fn paint_cards(ctx: &Ctx, cards: &[Card]) {
    ctx.computer.set_cards(cards);
    ctx.network.set_cards(cards);
    update_card_count(ctx);
}

fn update_card_count(ctx: &Ctx) {
    let mode = ctx.modes.visible_child_name();
    if mode.as_deref() == Some("network") {
        if let Some(view) = ctx.view.upgrade() {
            view.set_status(Some(&format_items(ctx.network.card_count() as u64)));
        }
        return;
    }
    if mode.as_deref() != Some("computer") {
        return;
    }
    // The cards are not rows, so the count in the bar would say "Empty folder"
    // about a window showing six machines.
    if let Some(view) = ctx.view.upgrade() {
        let count = u64::try_from(ctx.computer.card_count()).unwrap_or(u64::MAX);
        view.set_status(Some(&format_items(count)));
    }
}

/// Put a synthesized collection on screen: the cards, or a listing assembled from
/// the history rather than read from a directory.
///
/// The stack is switched here rather than left to the preference for this location,
/// because a collection is one presentation and not a choice the user makes per
/// folder: the cards are the only way to show a set of capacities, and a list of
/// files is a list of files.
fn show_virtual(ctx: &Ctx, dir: VirtualDir, _view: &View) {
    match dir {
        VirtualDir::Applications => {
            ctx.modes.set_visible_child_name("applications");
            if let Some(page) = ctx.applications.get().filter(|p| p.widget.is_mapped()) {
                page.refresh();
            }
        }
        VirtualDir::Computer => {
            ctx.modes.set_visible_child_name("computer");
            show_cards(ctx);
        }
        VirtualDir::Network => {
            ctx.modes.set_visible_child_name("network");
            paint_cards(ctx, &card_data(&ctx.shared));
        }
        VirtualDir::Recent | VirtualDir::Starred | VirtualDir::Trash => load_collection(ctx, dir),
    }
}

/// The starred collection, assembled from the store rather than read from a
/// folder. Each star is asked for its current metadata, which is what makes a
/// share that is not mounted right now, or a folder deleted outside the
/// window, simply absent from a collection that otherwise looks fine.
///
/// The rows are kept rather than dropped when they cannot be read, and the
/// count of them goes in the bar: a collection that quietly shrinks is worse
/// than one that says how much of it it could not show.
fn show_starred(ctx: &Ctx, _view: &View) {
    load_collection(ctx, VirtualDir::Starred);
}

fn load_collection(ctx: &Ctx, dir: VirtualDir) {
    ctx.modes.set_visible_child_name("view");
    let read = ReadId::new();
    ctx.shared.state.borrow_mut().read = Some(read);
    let readers = ctx.shared.readers.clone();
    let cancel = ctx.shared.state.borrow().cancel.clone().unwrap_or_default();
    let stars: Vec<_> = ctx
        .shared
        .starred
        .borrow()
        .stars()
        .iter()
        .map(|star| star.location.clone())
        .collect();
    let Some(handle) = ctx.handle.borrow().clone() else {
        return;
    };
    let worker = handle.clone();
    let spawned = thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(move || {
            let entries = match dir {
                VirtualDir::Trash => trash::listing(&readers, &cancel),
                VirtualDir::Recent => recent::load()
                    .iter()
                    .take_while(|_| !cancel.is_cancelled())
                    .filter_map(|record| {
                        readers.metadata(&Location::file(record.path.clone())).ok()
                    })
                    .collect(),
                VirtualDir::Starred => stars
                    .iter()
                    .take_while(|_| !cancel.is_cancelled())
                    .filter_map(|location| readers.metadata(location).ok())
                    .collect(),
                _ => Vec::new(),
            };
            if !cancel.is_cancelled() {
                worker.send(Event::Finished {
                    read,
                    location: Location::Virtual(dir),
                    entries,
                    hints: None,
                });
            }
        });
    if spawned.is_err() {
        handle.send(Event::Failed {
            read,
            location: Location::Virtual(dir),
            message: crate::tr("Could not start loading this collection."),
        });
    }
}

/// The cards for the My Computer view, read from the window's own mount table and
/// filesystem capabilities.
///
/// Use the latest mount snapshot. FUSE probes run in `check_mounts`.
fn card_data(shared: &Rc<Shared>) -> Vec<Card> {
    let state = shared.state.borrow();
    computer::cards(
        state.runner.table(),
        |id| display_state(&state.runner, id),
        |path| {
            if path == std::path::Path::new("/") || path == paths::home() {
                shared.hints(path)
            } else {
                shared
                    .readers
                    .local()
                    .cached_mount(path)
                    .unwrap_or_default()
            }
        },
    )
}

/// Re-read the folder on screen because the kernel said it changed.
///
/// Not [`navigate`], which does four things a change made by another program must
/// not: it empties the view first, so the window would flash blank on every save
/// in an editor; it drops the in-folder filter, so a query typed by the user would
/// disappear under them; it resets the index bar, which is showing results the
/// folder has nothing to do with; and it repaints the path label and the sidebar
/// selection, which have not changed. What is left is the read itself, which is
/// [`spawn_read`], and the leaf column, which has to be told to expect the listing
/// the window is about to deliver.
fn reread(ctx: &Ctx, location: Location) {
    let Some(view) = ctx.view.upgrade() else {
        return;
    };
    let cancel = Cancel::new();
    {
        let mut state = ctx.shared.state.borrow_mut();
        // The user moved on between the event and now. The read that is in flight
        // is the one answering where they went, and cancelling it would leave the
        // window showing nothing.
        if state.current.as_ref() != Some(&location) {
            return;
        }
        if let Some(old) = state.cancel.replace(cancel.clone()) {
            old.cancel();
        }
    }
    spawn_read(ctx, location, cancel, &view);
    // Re-declaring the watches is what picks up a folder that was deleted and
    // created again: deleting a directory makes the kernel retire its watch, and
    // this is the moment the window has just learned the directory is back.
    sync_watches(ctx);
}

/// Read `location` on a worker and report the listing through the queue.
///
/// The caller owns the bookkeeping: `location` has to be the window's current
/// folder and `cancel` has to be the flag in `State`, because [`apply`] drops
/// events whose location the window no longer shows.
fn spawn_read(ctx: &Ctx, location: Location, cancel: Cancel, view: &View) {
    let Some(handle) = ctx.handle.borrow().clone() else {
        return;
    };
    let read = ReadId::new();
    ctx.shared.state.borrow_mut().read = Some(read);
    if columns_on(ctx) {
        ctx.columns.expect_leaf(read);
    }
    let readers = Arc::clone(&ctx.shared.readers);
    let key = view.sort_key();
    let show_hidden = ctx.shared.prefs.borrow().show_hidden;
    // From here until the event answering this read, a change reported by the
    // watcher is only recorded. See [`Shared::missed`].
    ctx.shared.reading.set(true);
    let token = cancel.clone();
    // Taken before the location moves into the worker, for the one message that
    // is written after the spawn.
    let display = location.display();
    let spawned = thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(move || {
            let mut sink = Sink {
                handle: handle.clone(),
                read,
                cancel: token.clone(),
                location: location.clone(),
                final_entries: Vec::new(),
                initial_limit: usize::MAX,
            };
            match readers.read_streaming(&location, key, show_hidden, None, &token, &mut sink) {
                Ok(_) if token.is_cancelled() => {}
                Ok(_) => {
                    let hints = location.as_path().map(|path| readers.local().hints(path));
                    handle.send(Event::Finished {
                        read,
                        location,
                        entries: sink.final_entries,
                        hints,
                    });
                }
                Err(error) if error.is_cancelled() => {}
                Err(error) => handle.send(Event::Failed {
                    read,
                    location,
                    message: error.to_string(),
                }),
            }
        });
    if spawned.is_err() {
        // Out of threads. The window stays on the folder it had, which is
        // confusing but recoverable, so say which folder was not read.
        ctx.shared.reading.set(false);
        ctx.shared.state.borrow_mut().read = None;
        view.set_entries(Vec::new());
        show_banner(
            ctx,
            &crate::tr("{path}: cannot start a reader.").replace("{path}", &display),
        );
    }
}

/// Keep the watched set in step with what this window has on screen.
///
/// A window whose watcher could not be created skips this and behaves the way it
/// did before live updates existed: the listing changes when the user asks.
///
/// A folder that could not be watched is reported rather than left quiet. It is
/// the one failure of this function a person can see the effects of and not the
/// cause: the rows stay exactly as they were, forever, however much the folder
/// behind them changes.
fn sync_watches(ctx: &Ctx) {
    let Some(live) = ctx.live.borrow().as_ref().and_then(Weak::upgrade) else {
        return;
    };
    let current = ctx.shared.state.borrow().current.clone();
    let missing = if ctx.deck.upgrade().is_some_and(|d| d.visible(ctx)) {
        live.sync(current.as_ref(), &ctx.columns.pane_locations())
    } else {
        live.sync(None, &[])
    };
    // The folder in the title bar if it is one of them — a column beside it is a
    // smaller thing to be told about than the folder being looked at.
    let here = current.as_ref().and_then(Location::as_path);
    let blamed = here
        .filter(|path| missing.iter().any(|gone| gone == *path))
        .or_else(|| missing.first().map(PathBuf::as_path));
    if let Some(folder) = blamed {
        show_banner(
            ctx,
            &crate::tr("{path}: changes here will not appear until this folder is reloaded.")
                .replace("{path}", &folder.display().to_string()),
        );
    }
}

/// Start watching this window's folders, or explain why nothing will be watched.
///
/// Built after the queue rather than with the rest of the window because the
/// answer to a change is a re-read, and a re-read that cannot report back is a
/// directory walk nobody will ever look at.
fn watch_for(ctx: &Ctx) -> Option<Rc<Live>> {
    let shared = Rc::clone(&ctx.shared);
    let weak = ctx.clone();
    let live = Live::new(move |paths, overflowed| changed(&shared, &weak, paths, overflowed))?;
    *ctx.live.borrow_mut() = Some(Rc::downgrade(&live));
    Some(live)
}

/// The worker's sink: batches go out as they are read, the sorted listing is
/// kept for the one `Finished` event.
pub(super) struct Sink {
    pub(super) handle: Handle,
    pub(super) read: ReadId,
    pub(super) cancel: Cancel,
    pub(super) location: Location,
    pub(super) final_entries: Vec<Entry>,
    pub(super) initial_limit: usize,
}

impl ufm_vfs::ListingSink for Sink {
    fn batch(&mut self, entries: &[Entry]) {
        if self.cancel.is_cancelled() || self.initial_limit == 0 {
            return;
        }
        let entries = &entries[..entries.len().min(self.initial_limit)];
        self.initial_limit -= entries.len();
        self.handle.send(Event::Batch {
            read: self.read,
            location: self.location.clone(),
            entries: entries.to_vec(),
        });
    }

    fn sorted(&mut self, entries: &[Entry]) {
        self.final_entries.clear();
        self.final_entries.extend_from_slice(entries);
        for entry in &mut self.final_entries {
            if self.cancel.is_cancelled() {
                break;
            }
            links::describe(entry);
        }
    }
}

/// Put one delivered event on screen.
fn apply(ctx: &Ctx, mut event: Event) {
    // Stamping happens here rather than in each reader so that every listing
    // carries the same flags: folder reads, archive members and the virtual
    // views all arrive through this one point. The columns are updated below
    // from the same event, so a parent column's badges come from here too.
    if let Event::Batch { entries, .. } | Event::Finished { entries, .. } = &mut event {
        ctx.shared.starred.borrow().stamp(entries);
    }
    // First for the columns, which match events against their own panes rather
    // than against the window's current folder: a parent column's listing is not
    // for the folder in the title bar, and the check below would drop it.
    ctx.columns.apply(&event);
    // The two job events are answered before the view is looked for. Neither is
    // about a listing, and a window whose grid had gone away still has to hear
    // that a copy it started has finished — otherwise the strip would report a
    // job that had already stopped, with no way left to clear it.
    if let Event::Progress { report } = event {
        ctx.jobs.apply(&report);
        return;
    }
    if let Event::JobFinished { id, outcome } = event {
        ctx.jobs.finish(id);
        operated(ctx, outcome);
        return;
    }
    let Some(view) = ctx.view.upgrade() else {
        return;
    };
    match event {
        Event::Batch {
            read,
            location,
            entries,
        } => {
            if !ctx.shared.state.borrow().accepts(read, &location) {
                return; // the user moved on while this was read
            }
            // Only stream an initial listing. Refreshes keep the old rows
            // until the final sorted replacement, including on tab switches.
            let state = ctx.shared.state.borrow();
            if ctx.find.is_open() || !state.shown.is_empty() || !state.query.is_empty() {
                return;
            }
            drop(state);
            view.push_batch(&entries);
        }
        Event::Finished {
            read,
            location,
            entries,
            hints,
        } => {
            let query = {
                let state = ctx.shared.state.borrow();
                if !state.accepts(read, &location) {
                    return;
                }
                state.query.clone()
            };
            let filtered = filter(&entries, &query);
            ctx.shared.state.borrow_mut().shown = entries;
            // A clean read hides the strip, unless an operation asked for a
            // message to stay: the read answering that operation would otherwise
            // eat its own report. See [`Shared::spoken`].
            match ctx.shared.spoken.borrow_mut().take().as_deref() {
                Some(message) => show_banner(ctx, message),
                None => ctx.banner.set_revealed(false),
            }
            tint_header(ctx, &location, hints.map(|hints| hints.remote));

            // Index results are on screen rather than this folder's listing, so
            // the rows go into `shown` and wait there: the folder is still the
            // folder, and putting the bar away should show it without a re-read.
            // Everything above still happens, because a folder that read cleanly
            // is not an error even when its rows are not what is visible.
            if ctx.find.is_open() {
                settled(ctx);
                return;
            }
            let empty = filtered.is_empty();
            view.set_listing(filtered);
            match location.virtual_dir() {
                Some(VirtualDir::Trash) if empty => {
                    view.set_status(Some(&crate::tr("Trash is empty")))
                }
                Some(VirtualDir::Recent) if empty => {
                    view.set_status(Some(&crate::tr("No recent files")))
                }
                Some(VirtualDir::Starred) => {
                    let shown = ctx.shared.state.borrow().shown.len();
                    let missing = ctx.shared.starred.borrow().len().saturating_sub(shown);
                    if shown == 0 && missing == 0 {
                        view.set_status(Some(&crate::tr("Nothing starred yet")));
                    } else if missing > 0 {
                        let text = crate::tr("{available} · {unavailable} unavailable")
                            .replace("{available}", &ops::count(shown))
                            .replace(
                                "{unavailable}",
                                &ufm_core::regional::number(missing as f64, 0),
                            );
                        view.set_status(Some(&text));
                    }
                }
                _ => {}
            }
            settled(ctx);
        }
        Event::Failed {
            read,
            location,
            message,
        } => {
            if !ctx.shared.state.borrow().accepts(read, &location) {
                return;
            }
            settled(ctx);
            // The failure replaces any operation message: it is the newer fact
            // about this folder, and a strip holding both would have to choose.
            *ctx.shared.spoken.borrow_mut() = None;
            view.set_status(Some(&crate::tr(
                "Could not load this location. Press F5 to retry.",
            )));
            show_banner(ctx, &format!("{}: {message}", location.display()));
            if location.as_path().is_some() {
                ctx.banner
                    .set_button_label(Some(&crate::tr("Enter Administrator Mode")));
                ctx.banner.set_action_name(Some("win.admin"));
            }
        }
        Event::Mounted { report } => mounted(ctx, report),
        Event::Unmounted { report } => unmounted(ctx, report),
        Event::Operation { outcome } => operated(ctx, outcome),
        // Already answered above, before the view was looked for. The arm exists
        // because the match has to say something about every event, and a wildcard
        // here would swallow a future variant instead of asking about it. A
        // transfer's beginning and end are the same kind of no-op: they go to the
        // process's transfer table, whose queue is not this window's, and a window
        // that heard them would have nothing to paint that the strip has not already
        // painted.
        Event::Progress { .. } | Event::JobFinished { .. } | Event::Ended { .. } => {}
        // Not about a folder, so no location to match against the window: the
        // token says which widget asked, and the pipeline knows whether that
        // widget is still showing the file it asked about.
        Event::Thumb { token, png } => ctx.thumbs.deliver(token, png),
        // Also not about the folder on screen: a folder's total belongs to the
        // dialog that asked for it, which decides whether it is still open.
        Event::Sized {
            ref path,
            ref tally,
        } => props::deliver(path, tally),
        // Also not about the folder on screen: a member written out belongs to the
        // chooser that asked for it, which decides whether it is still open. The
        // chooser itself is built here rather than on the worker, because a
        // `gio::AppInfo` is neither `Send` nor `Sync` and the list of programs has
        // to be read on the main thread.
        Event::Materialised { id, ref path } => openwith::arrived(id, path),
        // Also not about the folder on screen: a text head belongs to the popover
        // that asked for it, and the token says which label it was. A preview
        // dismissed while its file was being read is the ordinary case, which is
        // why the answer is looked up rather than assumed wanted.
        Event::Preview { token, ref text } => preview::arrived(token, text.as_deref()),
        Event::Devices { cards } => {
            if let Some(deck) = ctx.deck.upgrade()
                && let Some(timer) = deck.initial.take()
            {
                timer.remove();
                glib::idle_add_local_once(move || present_initial(&deck));
            }
            let present: std::collections::HashSet<_> = cards
                .iter()
                .filter_map(|card| card.volume.as_ref().map(|volume| volume.token.as_str()))
                .collect();
            ATTEMPTED.with_borrow_mut(|seen| seen.retain(|token| present.contains(token.as_str())));
            let lost: Vec<_> = DEVICES.with(|devices| {
                devices
                    .borrow()
                    .iter()
                    .filter_map(|old| {
                        if let CardId::Device {
                            path,
                            mountpoint: Some(mount),
                        } = &old.id
                        {
                            if mount != Path::new("/") && !cards.iter().any(|c| matches!(&c.id,CardId::Device{ path:p,mountpoint:Some(m) } if p == path && m == mount)) {
                                return Some(mount.clone());
                            }
                        }
                        None
                    })
                    .collect()
            });
            let changed = DEVICES.with(|devices| *devices.borrow() != cards);
            if !changed {
                return;
            }
            DEVICES.with_borrow_mut(|devices| devices.clone_from(&cards));
            for card in &cards {
                if let CardId::Device { path, mountpoint } = &card.id
                    && let Some(volume) = &card.volume
                    && mountpoint.is_none()
                    && volume.automount
                    && ATTEMPTED.with_borrow_mut(|seen| seen.insert(volume.token.clone()))
                {
                    start_device_action(ctx, path.clone(), None, false, true);
                }
            }
            for other in living() {
                other.computer.set_devices(cards.clone());
                other.network.set_devices(cards.clone());
                update_card_count(&other);
                repaint_places(&other);
                let current = other.shared.state.borrow().current.clone();
                if current
                    .as_ref()
                    .and_then(Location::as_path)
                    .is_some_and(|p| lost.iter().any(|mount| p.starts_with(mount)))
                {
                    navigate(&other, Location::computer(), true);
                }
            }
            if ctx.modes.visible_child_name().as_deref() == Some("computer") {
                if let Some(view) = ctx.view.upgrade() {
                    view.set_status(Some(&format_items(ctx.computer.card_count() as u64)));
                }
            }
        }
        Event::DeviceAction {
            message,
            success,
            target,
            mounted,
            open_after,
        } => {
            if !success && !message.is_empty() {
                show_banner(ctx, &message);
            }
            if success {
                devices::invalidate();
                if mounted && open_after {
                    navigate(ctx, Location::file(target.clone()), true);
                }
                if !mounted
                    && ctx
                        .shared
                        .state
                        .borrow()
                        .current
                        .as_ref()
                        .is_some_and(|loc| loc.as_path().is_some_and(|p| p.starts_with(&target)))
                {
                    navigate(ctx, Location::computer(), true);
                } else if ctx.modes.visible_child_name().as_deref() == Some("computer") {
                    show_cards(ctx);
                }
            }
        }
    }
}

/// The listing that was on its way has arrived, so a change the watcher reported
/// while it was can be answered now.
///
/// One re-read per round, whatever accumulated: a program that wrote forty files
/// has already been answered by the listing that just landed, and the change it
/// triggered is either in that listing or is a change to something the window is
/// not showing.
fn settled(ctx: &Ctx) {
    ctx.shared.reading.set(false);
    drops::restore_view(ctx);
    ctx.shared.state.borrow_mut().read = None;
    if !ctx.shared.missed.replace(false) {
        return;
    }
    let Some(location) = ctx.shared.state.borrow().current.clone() else {
        return;
    };
    reread(ctx, location);
}

/// The kernel says one of this window's folders changed.
///
/// `paths` are the folders that went quiet long enough to re-read, `overflowed`\
/// says the kernel dropped events and nothing can be trusted. Both are already
/// debounced and coalesced by the watcher; what is left to decide is which half of
/// the window to re-read, and when.
fn changed(shared: &Rc<Shared>, ctx: &Ctx, paths: &[PathBuf], overflowed: bool) {
    let current = shared.state.borrow().current.clone();
    let here = current.as_ref().and_then(Location::as_path);
    let reported = |path: &Path| paths.iter().any(|p| p == path);
    // The folder in the title bar. Its rows belong to the view, so the window
    // re-reads it; the leaf column is told to expect that listing rather than
    // walking the same directory a second time.
    let touched_here = overflowed || here.is_some_and(reported);
    // A column beside it: the rows on screen are unaffected, so only that pane is
    // re-read. Deletions arrive as `IN_DELETE_SELF` for the folder itself, which is
    // why a reported path is taken at face value rather than checked for still
    // existing. An overflow says nothing about which folder moved, so every pane is
    // re-read, which is the same pair the reload button runs.
    //
    // The listings go first, in every branch. A re-read that is served from the
    // cache shows the rows the event was reported in order to get rid of, and a
    // column that is not re-read here still has to forget what it remembered, or
    // the next visit to it shows a folder that no longer exists as it was.
    if overflowed {
        shared.readers.clear_listings();
        ctx.columns.reload();
    } else {
        for path in paths {
            shared.readers.invalidate_around(path);
        }
        for pane in ctx.columns.pane_locations().iter().filter(|pane| {
            pane.as_path()
                .is_some_and(|path| Some(path) != here && reported(path))
        }) {
            ctx.columns.reload_one(pane);
        }
    }
    let Some(location) = current.filter(|_| touched_here) else {
        return;
    };
    if shared.reading.get() {
        // A listing for this folder is already on its way, and it may or may not
        // contain the change. Note it and let the event answering that read decide,
        // which is what keeps a burst of writes at one directory walk.
        shared.missed.set(true);
        return;
    }
    reread(ctx, location);
}

/// A file operation finished on a worker.
///
/// Only failures need a banner. Undo stays available from the menu and keyboard.
///
/// The folder on screen is re-read rather than patched. A paste adds rows and a
/// rename reorders them, so the sorted listing the window keeps would have to be
/// rebuilt anyway, and one directory walk costs less than the bookkeeping. Parent
/// columns are the other half: [`Columns::reload`] re-reads every pane but the
/// deepest, so this is the same pair the reload button runs, and the two never
/// read one folder twice.
fn operated(ctx: &Ctx, outcome: ops::Outcome) {
    for other in living() {
        if other.slot != ctx.slot
            && other
                .shared
                .state
                .borrow()
                .current
                .as_ref()
                .is_some_and(|location| location.virtual_dir() == Some(VirtualDir::Trash))
        {
            load_collection(&other, VirtualDir::Trash);
        }
    }
    if let Some(window) = ctx.window.upgrade() {
        clipboard::prune_moved(window.clipboard());
    }
    // The record goes to the table before anything else, so that the Undo
    // button is sensitive by the time the message that offers it has been read.
    // An operation that changed nothing carries no record, which is what stops a
    // refused paste from lighting a button that would undo the operation before it.
    if let Some(record) = outcome.undo {
        ctx.jobs.record(record);
    }
    // A star on a name that no longer exists is not a star on some future file
    // that happens to take the name, so the rows an operation destroyed are
    // dropped here. Trashed rows are not: Undo can bring them back, and with
    // them the star.
    //
    // Through `edit_stars` rather than this window's own copy: an operation that
    // deleted six names has no business rewriting a star another window put down a
    // second ago, and the broadcast is what takes the badges off in every window
    // rather than only in the one that ran the delete.
    if !outcome.removed.is_empty() {
        let removed = &outcome.removed;
        let _ = edit_stars(&ctx.shared, |starred| {
            (starred.forget(removed) > 0).then_some(())
        });
    }
    let current = ctx.shared.state.borrow().current.clone();
    let here = current.as_ref();
    // The folder in the title bar changed, so its rows and its count are both
    // wrong and only a re-read fixes either.
    let changed_here = outcome.changed.iter().any(|folder| here == Some(folder))
        || here.is_some_and(|location| location.virtual_dir() == Some(VirtualDir::Trash));
    // A change one column to the left does not touch the rows on screen, but it
    // does touch the column that shows them, and a pane holding a row that has
    // been moved is a pane lying about the folder it names.
    let changed_above = outcome
        .changed
        .iter()
        .any(|folder| here.is_some_and(|location| location.is_within(folder)));
    // Whatever the operation touched has to be forgotten before anything is
    // re-read, and for the folders it touched that are not on screen at all —
    // the source of a move, a directory that was deleted outright — there will be
    // no re-read to do it. `invalidate_around` covers the parent columns a paste
    // empties as well as the folder it fills.
    for folder in &outcome.changed {
        if let Some(path) = folder.as_path() {
            ctx.shared.readers.invalidate_around(path);
        }
    }
    if changed_here || changed_above {
        ctx.columns.reload();
    }
    if changed_here && let Some(location) = current {
        navigate(ctx, location, false);
    }
    // The message goes up last, after any re-read this operation caused has
    // been set in motion: `navigate` clears what the strip is holding, and the
    // read answering that navigation would otherwise hide the report again a
    // moment later. Kept in `spoken` so that the read repainting the folder
    // puts the message back rather than eating it. See [`Shared::spoken`].
    if !outcome.ok && !outcome.message.is_empty() {
        *ctx.shared.spoken.borrow_mut() = Some(outcome.message.clone());
        show_banner(ctx, &outcome.message);
    }
    if matches!(
        ctx.modes.visible_child_name().as_deref(),
        Some("computer" | "network")
    ) {
        show_cards(ctx);
    }
}

/// A share a card's Disconnect asked to be let go, on a worker.
///
/// The shape of this handler is the difference between a mount and an unmount: a
/// mount steps into the share, because a user who typed an address wants to be
/// standing in it. An unmount does not move anybody — the share that just left is
/// the one the window may be showing, and walking out of it would be the window
/// admitting it did not know. So every window follows the table, and the answer
/// is said out loud in the one that was asked.
fn unmounted(ctx: &Ctx, report: Report) {
    // The mount point is gone, and so is every fact cached about it: the listing of
    // the folder it held, and the capacity and permissions of the filesystem that
    // was behind it. Without this the sidebar keeps a bar for a share that is now
    // an empty directory, and the folder keeps rows read through a share that is
    // gone and cannot serve them.
    tell_windows_about_mounts();
    if !report.ok {
        show_banner(ctx, &report.message);
    }
}

/// The window and the queue, for the handlers that need both. Either can be gone
/// by the time a handler runs — a window closes and its queue goes with it — and
/// a command issued to a window that is already gone has nowhere to be reported.
fn sink_for(ctx: &Ctx) -> Option<(gtk::ApplicationWindow, Handle)> {
    let handle = ctx.deck.upgrade()?.queue.handle();
    let window = ctx.window.upgrade()?;
    Some((window, handle))
}

/// The rows a file operation should act on: the selection in grid and list, the
/// row the column keyboard is on in columns, and nothing else. Acting on rows the
/// user cannot see is worse than acting on none, which is why the columns report
/// one row rather than every pane's selection.
fn targets(ctx: &Ctx) -> Vec<Entry> {
    if ctx.modes.visible_child_name().as_deref() == Some("applications") {
        return Vec::new();
    }
    if columns_on(ctx) {
        return ctx.columns.selected();
    }
    ctx.view
        .upgrade()
        .map_or_else(Vec::new, |view| view.selected())
}

/// The folder operations write into. Index results can be on screen while the
/// folder behind them is not, so this is the folder in the title bar rather than
/// what the rows describe — which is also what a paste into a search should do.
fn target_folder(ctx: &Ctx) -> Option<Location> {
    let state = ctx.shared.state.borrow();
    if !state.current.as_ref().is_some_and(Location::is_real) {
        return None;
    }
    state.current.clone()
}

/// Put one page of index results on screen, in place of the folder.
///
/// The rows go into the same view the folder uses, so opening a row, sorting,
/// and the in-folder filter all work on them without knowing where they came
/// from. The columns are dropped rather than updated: matches from all over the
/// disk are not a chain of folders, and a pane each would be a pane per match.
/// The flat presentations are also what a ranked list wants, so the stack is
/// switched to one for as long as the results are up.
fn found(ctx: &Ctx, page: Found) {
    let Some(view) = ctx.view.upgrade() else {
        return;
    };
    // Index results arrive from the search runner rather than through the queue,
    // so they miss the stamping in `apply` and need it here. Without it a star
    // would show in a folder and disappear in a search for the same file.
    let mut entries = page.entries;
    ctx.shared.starred.borrow().stamp(&mut entries);
    let filtered = filter(&entries, &ctx.shared.state.borrow().query);
    ctx.shared.state.borrow_mut().results = Some(entries);
    ctx.columns.forget();
    view.set_mode_at(
        flat_mode(ctx.mode.get(), "view"),
        zoom::pixels(
            &ctx.shared.prefs.borrow(),
            flat_mode(ctx.mode.get(), "view"),
        ),
    );
    ctx.modes.set_visible_child_name("view");
    view.set_entries(filtered);
    view.set_status(Some(&page.status));
}

/// The bar was dismissed, so the folder it was standing in front of comes back —
/// from memory rather than from disk, since the listing was kept for exactly this.
fn restored(ctx: &Ctx) {
    let Some(view) = ctx.view.upgrade() else {
        return;
    };
    let (shown, query, current) = {
        let mut state = ctx.shared.state.borrow_mut();
        state.results = None;
        (
            state.shown.clone(),
            state.query.clone(),
            state.current.clone(),
        )
    };
    view.set_entries(filter(&shown, &query));
    let Some(location) = current else {
        return;
    };
    show_location(ctx, &location, &view);
    if let Some(dir) = location.virtual_dir() {
        show_virtual(ctx, dir, &view);
    } else if columns_on(ctx) {
        let read = ctx.shared.state.borrow().read;
        if let Some(read) = read {
            ctx.columns.expect_leaf(read);
        } else {
            ctx.columns.fill_leaf(&location, &shown);
        }
        ctx.columns.set_filter(&location, &filter(&shown, &query));
    }
    sync_watches(ctx);
}

/// Which child of the mode stack a location should be shown in.
///
/// The cards win over the preference: a set of filesystems is one presentation, not
/// a choice between grid and list, and a preference that moved the window off the
/// cards would leave the window showing a folder that is not the one in the title
/// bar. Columns are asked for only where there is a chain of folders to build.
fn presentation(location: &Location, mode: ViewMode) -> &'static str {
    if location.virtual_dir() == Some(VirtualDir::Applications) {
        return "applications";
    }
    if location.virtual_dir() == Some(VirtualDir::Network) {
        return "network";
    }
    if location.virtual_dir() == Some(VirtualDir::Computer) {
        return "computer";
    }
    // The other two collections are listings, so they use the ordinary view, and
    // only a real folder has a chain of folders to put in columns.
    if location.is_virtual() || mode != ViewMode::Columns {
        return "view";
    }
    "columns"
}

/// A share the connect dialog asked for has been attempted, on a worker.
///
/// The window's own runner knows nothing about it — the worker owned a runner of
/// its own and wrote the record to disk — so the first thing this does is re-read
/// that file. Without it the sidebar would go on listing the shares that were
/// there when the window opened, and a share that had just connected would look
/// like it never had. Every other window reads the same file, and is told to
/// re-read it at the same moment.
///
/// The share that just appeared is a card, and a window may be looking at the
/// cards rather than at a folder — in which case navigating below would be the
/// only other way to learn the mount happened.
fn mounted(ctx: &Ctx, report: Report) {
    // Also what brings the filesystem capabilities back: free space and the trash
    // badge come from the cached answers, and a mount point that has just become a
    // share has both of them wrong until they are probed again.
    tell_windows_about_mounts();
    if !report.ok {
        show_banner(ctx, &report.message);
        return;
    }
    // Step into the share that just appeared, which is what a user who typed an
    // address expects to see — and which is the success message, so no banner is
    // needed for it. The id is the record's, so the mount point comes from the
    // table that was just re-read rather than from anything the worker kept.
    let target = report.id.as_deref().and_then(|id| {
        let state = ctx.shared.state.borrow();
        state
            .runner
            .table()
            .get(id)
            .filter(|record| display_state(&state.runner, &record.id).alive())
            .map(|record| mount_place(&state.runner, record))
    });
    // A mount point is a folder that was there before the share was. If this
    // window had looked at it — the empty folder in the sidebar, or the parent it
    // sits in — the listing it remembered says "empty", and navigating in would
    // repaint that rather than the share. The whole neighbourhood goes, because a
    // parent column is what a sidebar user is looking at while the mount appears.
    // `Place::location` returns a location by value, so it is bound rather than
    // borrowed from: the path inside it would otherwise not outlive the call.
    let mount = target.as_ref().map(Place::location);
    if let Some(path) = mount.as_ref().and_then(Location::as_path) {
        ctx.shared.readers.invalidate_around(path);
    }
    match target {
        Some(place) => navigate(ctx, place.location(), true),
        // Connected but the record is not where it should be: the mount happened,
        // and the only way to say so is in words.
        None => show_banner(ctx, &report.message),
    }
}

/// Re-sort what is on screen and remember the choice for this folder.
fn resort(ctx: &Ctx, key: SortKey) {
    let Some(view) = ctx.view.upgrade() else {
        return;
    };
    view.resort(key);
    ctx.columns.resort(key);
    let current = ctx.shared.state.borrow().current.clone();
    if let Some(location) = current {
        edit_prefs(&ctx.shared, |prefs| prefs.set_sort_for(&location, key));
    }
}

/// React to the user opening a row.
fn activate(ctx: &Ctx, row: &Row) {
    let entry = row.entry();
    activate_entry(ctx, &entry);
}

/// Open one entry. Takes an [`Entry`] rather than a row so that the column
/// panes, whose rows are their own widgets, can share the path.
fn activate_entry(ctx: &Ctx, entry: &Entry) {
    if ctx
        .shared
        .state
        .borrow()
        .current
        .as_ref()
        .is_some_and(|here| here.virtual_dir() == Some(VirtualDir::Trash))
    {
        show_banner(
            ctx,
            &crate::tr("Restore this item from Trash before opening it."),
        );
        return;
    }
    if let Some(path) = entry.location.as_path()
        && (entry.flags.contains(EntryFlags::SYMLINK)
            || (entry.name.ends_with(".desktop") && !entry.kind.is_dir()))
    {
        links::open(ctx, path, false);
        return;
    }
    if !entry.kind.is_dir()
        && entry
            .location
            .as_path()
            .is_some_and(packages::is_windows_program)
    {
        if entry.location.is_real()
            && ctx.admin.borrow().is_none()
            && entry.kind == ufm_core::EntryKind::File
        {
            if let Some(path) = entry.location.as_path() {
                packages::open_windows_program(ctx, path);
            }
        } else {
            show_banner(
                ctx,
                &crate::tr("Open a local Windows program outside Administrator Mode."),
            );
        }
        return;
    }
    if ctx.admin.borrow().is_none()
        && entry.location.is_real()
        && entry.kind == ufm_core::EntryKind::File
        && let Some(path) = entry.location.as_path()
        && packages::is_appimage(path)
    {
        packages::open_appimage(ctx, path, &entry.name);
        return;
    }
    if entry.navigable()
        && !(entry.kind == ufm_core::EntryKind::Archive
            && entry.location.as_path().is_some_and(create::is_rar))
    {
        let target =
            if entry.kind == ufm_core::entry::EntryKind::Archive && entry.location.is_real() {
                Location::archive(
                    entry.location.as_path().expect("a local archive"),
                    &[] as &[&str],
                )
            } else {
                Ok(entry.location.clone())
            };
        match target {
            Ok(location) => navigate(ctx, location, true),
            Err(error) => show_banner(ctx, &error.to_string()),
        }
        return;
    }
    let uri = entry.location.as_path().map_or_else(
        || entry.location.to_string().into(),
        |path| gio::File::for_path(path).uri(),
    );
    if let Err(error) = ufm_links::launch_default(&uri) {
        show_banner(
            ctx,
            &crate::tr("Cannot open {name}: {error}")
                .replace("{name}", &entry.name)
                .replace("{error}", &error.to_string()),
        );
    }
}

/// Go to the folder above the one on screen, from the toolbar or from the
/// keyboard in a column pane.
fn go_up(ctx: &Ctx) {
    let target = ctx
        .shared
        .state
        .borrow()
        .current
        .as_ref()
        .and_then(Location::parent);
    if let Some(location) = target {
        navigate(ctx, location, true);
    }
}

/// Whether the columns are what the user is looking at right now.
fn columns_on(ctx: &Ctx) -> bool {
    ctx.modes
        .visible_child_name()
        .is_some_and(|name| name == "columns")
}

/// Narrow the listing to the rows whose name contains `query`, ignoring case.
///
/// Substring rather than prefix, and no word segmentation: the point is to throw
/// rows away while the user is still typing, and a name typed from the middle or
/// with the wrong case should still match.
fn filter(entries: &[Entry], query: &str) -> Vec<Entry> {
    if query.is_empty() {
        return entries.to_vec();
    }
    let needle = query.to_lowercase();
    entries
        .iter()
        .filter(|entry| entry.name.to_lowercase().contains(&needle))
        .cloned()
        .collect()
}

/// The sidebar rows: the standard places, the user's bookmarks, and whatever is
/// in the mount table. The order belongs to [`Place::with_bookmarks`]; the mounts
/// are added last because they are their own group and appear below both.
fn places(shared: &Rc<Shared>) -> Vec<Place> {
    let mut places = Place::with_bookmarks(&shared.bookmark_items());
    DEVICES.with(|devices| {
        places.extend(
            devices
                .borrow()
                .iter()
                .filter_map(|card| devices::sidebar_place(card, true)),
        );
    });
    places.retain(|p| !matches!(p, Place::Network));
    places.push(Place::Network);
    places.extend(mount_rows(shared));
    places
}

/// The rows for the shares in the mount table, in the table's order.
///
/// One function rather than a literal at each place a mount row is needed, because
/// the panel matches a usage bar and a selection to a row by comparing [`Place`]
/// values: two builders that disagree about one field produce two different places
/// for one share, and the bar or the highlight for that share then goes missing
/// with no error anywhere. The three callers — the rows, the bars, and the
/// highlight — all go through here.
fn mount_rows(shared: &Rc<Shared>) -> Vec<Place> {
    let state = shared.state.borrow();
    state
        .runner
        .table()
        .iter()
        .filter(|record| display_state(&state.runner, &record.id).alive())
        .map(|record| mount_place(&state.runner, record))
        .collect()
}

/// One mount row, carrying the three answers its menu is built from: the kernel's
/// about the mount point, the store's about the password, and the table's about the
/// next session. All three come from what the runner already holds in memory plus
/// one small file, so rebuilding the rows on every listing costs what reading a
/// folder costs.
fn mount_place(runner: &Runner, record: &MountRecord) -> Place {
    Place::Mount {
        id: record.id.clone(),
        label: record.share.label(),
        state: display_state(runner, &record.id),
        can_reconnect: runner.listed_credentials(&record.share),
        // Let users turn off an existing mark, including one from a previous release.
        autostart: (record.autostart || !record.share.protocol.requires_authorization())
            .then_some(record.autostart),
    }
}

fn place_for(bookmarks: &[Bookmark], mounts: &[Place], location: &Location) -> Option<Place> {
    if let Some(bookmark) = bookmarks
        .iter()
        .find(|bookmark| &bookmark.location == location)
    {
        return Some(Place::Bookmark(bookmark.clone()));
    }
    if let Some(mount) = mounts.iter().find(|place| place.location() == *location) {
        return Some(mount.clone());
    }
    Place::standard()
        .into_iter()
        .find(|place| place.location() == *location)
}

fn show_banner(ctx: &Ctx, message: &str) {
    ctx.banner.set_action_name(None);
    ctx.banner.set_button_label(Some(&crate::tr("Dismiss")));
    ctx.banner.set_title(&crate::tr(message));
    ctx.banner.set_revealed(true);
}

/// Enable or disable the navigation buttons to match the history. GTK disables a
/// button whose action name resolves to a disabled action, so the buttons need no
/// reference here.
fn sync_buttons(ctx: &Ctx) {
    if !tabs::active(ctx) {
        return;
    }
    let Some(window) = ctx.window.upgrade() else {
        return;
    };
    let state = ctx.shared.state.borrow();
    let back = state.history.can_back();
    let forward = state.history.can_forward();
    let up = state
        .current
        .as_ref()
        .is_some_and(|here| here.parent().is_some_and(|parent| !parent.is_virtual()));
    drop(state);
    enable(&window, "back", back);
    enable(&window, "forward", forward);
    enable(&window, "up", up);
    // Paste belongs here rather than beside the three above: it is the one action
    // whose availability depends on the folder as well as on the clipboard, and
    // this runs on every navigation.
    drop(window);
    sync_paste(ctx);
    sync_ops(ctx);
}

fn enable(window: &gtk::ApplicationWindow, name: &str, on: bool) {
    let action = ActionMapExt::lookup_action(window, name)
        .and_then(|action| action.downcast::<gio::SimpleAction>().ok());
    if let Some(action) = action {
        action.set_enabled(on);
    }
}

/// State a window's boolean action without asking it to do anything: `set_state` does
/// not run the change handler, so this is how a fact owned elsewhere — whether the
/// running jobs are being held — is shown on a control owned here.
fn state(window: &gtk::ApplicationWindow, name: &str, on: bool) {
    let action = ActionMapExt::lookup_action(window, name)
        .and_then(|action| action.downcast::<gio::SimpleAction>().ok());
    if let Some(action) = action {
        action.set_state(&on.to_variant());
    }
}

/// The header bar: navigation, the path, and the menu.
///
/// Each tab keeps its own header widget in the shared toolbar.
fn header(ctx: &Ctx) -> adw::HeaderBar {
    let bar = ctx.header.clone();
    bar.set_show_start_title_buttons(true);
    let controls = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let sidebar = gtk::Button::from_icon_name("sidebar-show-symbolic");
    sidebar.set_action_name(Some("win.sidebar"));
    let toggle = crate::tr("Toggle Sidebar (F9)");
    sidebar.set_tooltip_text(Some(&toggle));
    sidebar.update_property(&[gtk::accessible::Property::Label(&toggle)]);

    if let Some(deck) = ctx.deck.upgrade() {
        let tabs = adw::TabButton::new();
        tabs.set_view(Some(&deck.tabs));
        tabs.set_action_name(Some("win.overview"));
        tabs.set_tooltip_text(Some(&crate::tr("Show All Tabs")));
        controls.prepend(&tabs);
    }
    bar.set_show_end_title_buttons(true);
    for (name, icon, tip) in [
        ("back", "go-previous-symbolic", mark("Back")),
        ("forward", "go-next-symbolic", mark("Forward")),
    ] {
        let button = gtk::Button::from_icon_name(icon);
        button.set_action_name(Some(&format!("win.{name}")));
        button.set_tooltip_text(Some(&crate::tr(tip)));
        button.update_property(&[gtk::accessible::Property::Label(&crate::tr(tip))]);
        bar.pack_start(&button);
    }

    bar.pack_start(&sidebar);
    let main_menu = gtk::MenuButton::builder()
        .icon_name("view-more-symbolic")
        .menu_model(&menu())
        .tooltip_text(crate::tr("Main menu"))
        .build();
    main_menu.update_property(&[gtk::accessible::Property::Label(&crate::tr("Main menu"))]);
    ctx.sidebar_split
        .bind_property("show-sidebar", &main_menu, "visible")
        .invert_boolean()
        .sync_create()
        .build();
    controls.prepend(&main_menu);
    // Sort order and the per-folder view options live here rather than in the
    // main menu, where they sat behind four other items.
    let view_menu = gtk::MenuButton::builder()
        .icon_name("view-sort-ascending-symbolic")
        .menu_model(&view_menu())
        .tooltip_text(crate::tr("View and sort"))
        .build();
    view_menu.update_property(&[gtk::accessible::Property::Label(&crate::tr(
        "View and sort",
    ))]);
    zoom::controls(ctx, &view_menu);
    controls.prepend(&view_menu);
    let search_button = gtk::Button::from_icon_name("system-search-symbolic");
    search_button.set_tooltip_text(Some(&crate::tr("Search files")));
    search_button.set_action_name(Some("win.find"));
    controls.prepend(&search_button);
    let entry = ctx.address.clone();
    entry.set_hexpand(true);
    entry.set_width_chars(12);
    entry.set_max_width_chars(60);
    entry.update_property(&[gtk::accessible::Property::Label(&crate::tr("Address"))]);

    entry.connect_activate({
        let slot = ctx.slot.downgrade();
        move |entry| {
            let Some(ctx) = by_slot(&slot) else { return };
            let input = entry.text();
            let input = if input == "~" {
                paths::home().display().to_string()
            } else if let Some(rest) = input.strip_prefix("~/") {
                paths::home().join(rest).display().to_string()
            } else {
                input.to_string()
            };
            match Location::parse(&input) {
                Ok(location) => {
                    entry.remove_css_class("error");
                    entry.set_tooltip_text(None);
                    navigate(&ctx, location, true);
                    if let Some(view) = ctx.view.upgrade() {
                        view.focus_listing();
                    }
                }
                Err(error) => {
                    entry.add_css_class("error");
                    entry.set_tooltip_text(Some(&error.to_string()));
                }
            }
        }
    });
    let keys = gtk::EventControllerKey::new();
    keys.connect_key_pressed({
        let slot = ctx.slot.downgrade();
        move |_, key, _, _| {
            let Some(ctx) = by_slot(&slot) else {
                return Propagation::Proceed;
            };
            if key == gtk::gdk::Key::Escape {
                if let Some(location) = ctx.shared.state.borrow().current.as_ref() {
                    set_address(&ctx, location);
                }
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        }
    });
    entry.add_controller(keys);
    // One slot for the address and both kinds of search, the way Nautilus does
    // it: a search takes the address's place rather than pushing the header
    // taller or stealing width from the buttons beside it.
    let title = &ctx.title;
    let filter = ctx.search.borrow().clone();
    title.set_hexpand(true);
    let crumbs = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    crumbs.add_css_class("ufm-path");
    title.add_named(&crumbs, Some("crumbs"));
    title.add_named(&entry, Some("address"));
    if let Some(filter) = filter.as_ref() {
        title.add_named(filter, Some("filter"));
    }
    title.add_named(ctx.find.widget(), Some("find"));
    title.set_hhomogeneous(false);
    title.set_halign(gtk::Align::Fill);
    bar.set_centering_policy(adw::CenteringPolicy::Loose);
    title.set_visible_child_name("crumbs");
    // The fields hide themselves — the filter when its search stops, the find
    // bar when it is cleared — and the stack follows them back to the address,
    // so nothing has to remember to switch pages.
    for (widget, name) in [
        (
            filter
                .as_ref()
                .map(gio::prelude::Cast::upcast_ref::<gtk::Widget>),
            "filter",
        ),
        (Some(ctx.find.widget().upcast_ref::<gtk::Widget>()), "find"),
    ] {
        let Some(widget) = widget else { continue };
        let title = title.downgrade();
        let widget = widget.clone();
        widget.connect_visible_notify(move |widget| {
            let Some(title) = title.upgrade() else {
                return;
            };
            if widget.get_visible() {
                title.set_visible_child_name(name);
            } else if title.visible_child_name().as_deref() == Some(name) {
                title.set_visible_child_name("crumbs");
            }
        });
    }
    // Put the browsing controls in one expanding title slot. This keeps
    // the path next to navigation instead of centering it between unequal
    // button groups.
    controls.prepend(title);
    bar.set_title_widget(Some(&controls));
    bar
}

/// Runs `update` with the window's width, now and whenever the surface is
/// resized. Anything that trades header buttons for room needs this; the
/// alternative is a hand-picked breakpoint that nobody can reach.
fn watch_width(ctx: &Ctx, update: impl Fn(i32) + 'static) {
    let Some(window) = ctx.window.upgrade() else {
        return;
    };
    let update = Rc::new(update);
    window.connect_realize(move |window| {
        if let Some(surface) = window.surface() {
            let update = Rc::clone(&update);
            surface.connect_layout(move |_, width, _| update(width));
        }
    });
}

/// The box that narrows the listing as the user types. Filtering happens in
/// memory against the listing already on screen, so typing costs no disk reads
/// and a folder that took a second to read does not take a second per keystroke.
fn folder_filter(ctx: &Ctx) -> gtk::SearchEntry {
    let search = gtk::SearchEntry::new();
    search.set_placeholder_text(Some(&crate::tr("Filter names in this folder")));
    search.set_visible(false);
    search.set_width_chars(12);
    search.set_max_width_chars(12);
    search.connect_search_changed({
        let slot = ctx.slot.downgrade();
        move |entry| {
            let Some(ctx) = by_slot(&slot) else { return };
            if !entry.get_visible() {
                return;
            }
            let text = entry.text().to_string();
            let filtered = {
                let state = ctx.shared.state.borrow();
                filter(state.base(), &text)
            };
            ctx.shared.state.borrow_mut().query = text.clone();
            if let Some(view) = ctx.view.upgrade() {
                view.set_entries(filtered.clone());
                if filtered.is_empty() && !text.is_empty() {
                    view.set_status(Some(&crate::tr(
                        "No matches. Clear the search to show all items.",
                    )));
                }
            }
            let current = ctx.shared.state.borrow().current.clone();
            if let Some(location) = current {
                ctx.columns.set_filter(&location, &filtered);
            }
        }
    });
    search.connect_stop_search({
        let slot = ctx.slot.downgrade();
        move |entry| {
            let Some(ctx) = by_slot(&slot) else { return };
            entry.set_text("");
            entry.set_visible(false);
            let shown = ctx.shared.state.borrow().base().to_vec();
            ctx.shared.state.borrow_mut().query.clear();
            if let Some(view) = ctx.view.upgrade() {
                view.set_entries(shown.clone());
            }
            let current = ctx.shared.state.borrow().current.clone();
            if let Some(location) = current {
                ctx.columns.set_filter(&location, &shown);
            }
        }
    });
    search
}

fn menu() -> gio::Menu {
    let menu = gio::Menu::new();
    let window = gio::Menu::new();
    for (label, action) in [
        (mark("New Tab"), "win.new-tab"),
        ("Show All Tabs", "win.overview"),
        ("Restore Closed Tab", "win.restore-tab"),
        (mark("Split View"), "win.split"),
    ] {
        window.append(Some(label), Some(action));
    }
    window.append(
        Some(&crate::tr("Enter Administrator Mode")),
        Some("win.admin"),
    );
    window.append(
        Some(&crate::tr("Keyboard Shortcuts")),
        Some("win.shortcuts"),
    );
    window.append(Some(&crate::tr("Undo")), Some("win.undo"));
    window.append(Some(&crate::tr("Sidebar")), Some("win.sidebar"));
    window.append(
        Some(&crate::tr("Automatic Preview")),
        Some("win.automatic-preview"),
    );
    let create = gio::Menu::new();
    create.append(Some(&crate::tr("New Folder")), Some("win.new-folder"));
    let show = gio::Menu::new();
    show.append(Some(&crate::tr("Show hidden files")), Some("win.hidden"));
    show.append(
        Some(&crate::tr("Show file extensions")),
        Some("win.extensions"),
    );
    show.append(Some(&crate::tr("File previews")), Some("win.thumbnails"));
    let network = gio::Menu::new();
    network.append(Some(&crate::tr("Connect to Server…")), Some("win.connect"));
    let search = gio::Menu::new();
    search.append(
        Some(&crate::tr("Filter names in this folder")),
        Some("win.search"),
    );
    search.append(Some(&crate::tr("Search files and apps")), Some("win.find"));
    search.append(Some(&crate::tr("New window")), Some("win.new-window"));
    menu.append_section(None, &create);
    menu.append_section(None, &window);
    menu.append_section(None, &show);
    menu.append_section(None, &network);
    menu.append_section(None, &search);
    menu
}

/// Shared view and sort controls, including when the mode buttons are hidden.
/// The "View and sort" popover.
///
/// Two labelled sections rather than three loose items over a submenu: the
/// headings come from the menu model, so the popover draws them itself, and the
/// mode rows get their radio marks for free because `win.mode` is a stateful
/// action whose state type is the detail — a model button whose action has a
/// non-boolean state is drawn as a radio, which is the whole reason the rows
/// used to need a hand-built check state.
fn view_menu() -> gio::Menu {
    let view = gio::Menu::new();
    let modes = gio::Menu::new();
    for mode in [ViewMode::Grid, ViewMode::List, ViewMode::Columns] {
        modes.append(
            Some(&crate::tr(mode.label())),
            Some(&format!("win.mode('{}')", mode_name(mode))),
        );
    }
    let sorting = gio::Menu::new();
    for (label, value) in [
        (mark("Name"), "name"),
        (mark("Size"), "size"),
        (mark("Type"), "type"),
        (mark("Date modified"), "modified"),
        (mark("Reverse order"), "reverse"),
    ] {
        sorting.append(
            Some(&crate::tr(label)),
            Some(&format!("win.sort('{value}')")),
        );
    }
    let zoom = gio::MenuItem::new(None, None);
    zoom.set_attribute_value("custom", Some(&"zoom".to_variant()));
    view.append_item(&zoom);
    view.append_section(Some(&crate::tr("View")), &modes);
    view.append_section(Some(&crate::tr("Sort By")), &sorting);
    view
}

fn mode_name(mode: ViewMode) -> &'static str {
    match mode {
        ViewMode::Grid => "grid",
        ViewMode::List => "list",
        ViewMode::Columns => "columns",
    }
}

/// The mode named by a menu parameter.
fn mode_named(name: &str) -> Option<ViewMode> {
    match name {
        "grid" => Some(ViewMode::Grid),
        "list" => Some(ViewMode::List),
        "columns" => Some(ViewMode::Columns),
        _ => None,
    }
}

/// Say what each component does when the user acts on it. Every one of these
/// handlers outlives the call that installed it, so each takes a clone of the
/// context and reaches the component it writes to through a weak reference.
fn wire_handlers(panel: &Rc<Panel>, view: &Rc<View>, columns: &Rc<Columns>, ctx: &Ctx) {
    panel.on_open({
        let deck = ctx.deck.clone();
        move |place| {
            let Some(ctx) = deck.upgrade().and_then(|d| d.active()) else {
                return;
            };
            if ctx.sidebar_split.is_collapsed() {
                ctx.sidebar_split.set_show_sidebar(false);
            }
            if let Some(session) = ctx.admin.borrow().as_ref() {
                session.visit(&place.location());
                return;
            }
            if let Place::Mount { id, state, .. } = place
                && !state.alive()
            {
                reconnect_row(&ctx, id);
            } else {
                navigate(&ctx, place.location(), true);
            }
        }
    });
    view.on_activate({
        let slot = ctx.slot.downgrade();
        move |row| {
            let Some(ctx) = by_slot(&slot) else { return };
            activate(&ctx, row)
        }
    });
    view.install_headers({
        let slot = ctx.slot.downgrade();
        move |sort| {
            let Some(ctx) = by_slot(&slot) else { return };
            resort(&ctx, sort)
        }
    });
    // The columns report an `Entry` rather than a row: a pane's rows are its own
    // widgets, and the entry underneath them is the part the window understands.
    columns.on_open({
        let slot = ctx.slot.downgrade();
        move |entry| {
            let Some(ctx) = by_slot(&slot) else { return };
            activate_entry(&ctx, entry)
        }
    });
    columns.on_up({
        let slot = ctx.slot.downgrade();
        move || {
            let Some(ctx) = by_slot(&slot) else { return };
            go_up(&ctx)
        }
    });
    // Extract is the one command that has to hear about the selection: whether it
    // applies depends on what the row under the keyboard *is*, and moving that row
    // fires no navigation and changes no clipboard.
    view.on_selection({
        let slot = ctx.slot.downgrade();
        move || {
            let Some(ctx) = by_slot(&slot) else { return };
            selection_changed(&ctx);
        }
    });
    columns.on_selection({
        let slot = ctx.slot.downgrade();
        move || {
            let Some(ctx) = by_slot(&slot) else { return };
            selection_changed(&ctx);
        }
    });
    // One subscriber for both presentations, so that a right-click answers with the
    // same menu wherever it lands. The row was selected before the press was
    // reported — the view does that for itself, the panes in
    // [`super::columns::build`] — so the menu is built from the selection like
    // every other command is.
    let on_context = {
        let slot = ctx.slot.downgrade();
        move |widget: &gtk::Widget, target: popup::Target, x: f64, y: f64| {
            let Some(ctx) = by_slot(&slot) else { return };
            show_context_menu(&ctx, widget, target, x, y);
        }
    };
    view.on_context(on_context.clone());
    columns.on_context(on_context);
    ctx.network.on_open({
        let slot = ctx.slot.downgrade();
        move |id| {
            let Some(ctx) = by_slot(&slot) else { return };
            open_card(&ctx, id)
        }
    });
    for page in [&ctx.computer, &ctx.network] {
        let slot = ctx.slot.downgrade();
        page.on_menu(move |id, widget, point| {
            let Some(ctx) = by_slot(&slot) else { return };
            let Some(window) = ctx.window.upgrade() else {
                return;
            };
            let mut rows = Vec::new();
            let folder = match id {
                CardId::Local(path) => Some(Location::file(path.clone())),
                CardId::Device { path, mountpoint } => {
                    if let Some(v) = DEVICES.with_borrow(|cards| {
                        cards
                            .iter()
                            .find(|c| matches!(&c.id, CardId::Device {path:p,..} if p == path))
                            .and_then(|c| c.volume.clone())
                    }) {
                        rows = v.menu();
                    }
                    mountpoint.clone().map(Location::file)
                }
                CardId::Mount(id) => {
                    let state = ctx.shared.state.borrow();
                    let Some(record) = state.runner.table().get(id) else {
                        return;
                    };
                    rows = super::panel::menu_for(&mount_place(&state.runner, record));
                    display_state(&state.runner, id)
                        .alive()
                        .then(|| Location::file(record.mountpoint.clone()))
                }
            };
            if let Some(row) = folder.as_ref().and_then(popup::terminal_row) {
                rows.insert(0, row);
            }
            if !rows.is_empty() {
                ctx.popup
                    .show_rows(&window, &rows, point.map(|(x, y)| (widget, x, y)));
            }
        });
    }
    ctx.network.on_unmount({
        let slot = ctx.slot.downgrade();
        move |id| {
            let Some(ctx) = by_slot(&slot) else { return };
            unmount_card(&ctx, &id)
        }
    });
    ctx.computer.on_open({
        let slot = ctx.slot.downgrade();
        move |id| {
            let Some(ctx) = by_slot(&slot) else { return };
            open_card(&ctx, id)
        }
    });
    ctx.computer.on_shortcut({
        let slot = ctx.slot.downgrade();
        move |location| {
            let Some(ctx) = by_slot(&slot) else { return };
            navigate(&ctx, location, true)
        }
    });
    ctx.computer.on_device({
        let slot = ctx.slot.downgrade();
        move |device, mountpoint| {
            let Some(ctx) = by_slot(&slot) else { return };
            device_action(&ctx, device, mountpoint)
        }
    });
    DEVICES.with(|devices| ctx.computer.set_devices(devices.borrow().clone()));
    ctx.computer.on_connect({
        let slot = ctx.slot.downgrade();
        move || {
            let Some(ctx) = by_slot(&slot) else { return };
            if let Some(window) = ctx.window.upgrade() {
                if let Err(error) =
                    gtk::prelude::WidgetExt::activate_action(&window, "win.connect", None)
                {
                    show_banner(
                        &ctx,
                        &crate::tr("Cannot open network connection: {error}")
                            .replace("{error}", &error.to_string()),
                    );
                }
            }
        }
    });
    ctx.computer.on_unmount({
        let slot = ctx.slot.downgrade();
        move |id| {
            let Some(ctx) = by_slot(&slot) else { return };
            unmount_card(&ctx, &id)
        }
    });
}

/// Walk into the folder or the mount point a card names.
fn open_card(ctx: &Ctx, id: CardId) {
    let location = match id {
        CardId::Local(path) => Location::file(path),
        CardId::Device {
            mountpoint: Some(path),
            ..
        } => Location::file(path),
        ref device @ CardId::Device {
            mountpoint: None, ..
        } => {
            if let Some(v) = DEVICES.with_borrow(|cards| {
                cards
                    .iter()
                    .find(|c| &c.id == device)
                    .and_then(|c| c.volume.clone())
            }) {
                if v.blank && v.format {
                    run_drive_action(ctx, "format-volume", &v.token);
                } else if v.mount
                    && let CardId::Device { path, .. } = device
                {
                    start_device_action(ctx, path.clone(), None, true, false);
                }
            }
            return;
        }
        // The mount point comes from the table rather than from a rule about where
        // mount points are made: the record is what the mount was made against,
        // and a card whose share has since been re-mounted elsewhere should open
        // where the record says it is now.
        CardId::Mount(id) => {
            if !display_state(&ctx.shared.state.borrow().runner, &id).alive() {
                reconnect_row(ctx, &id);
                return;
            }
            let state = ctx.shared.state.borrow();
            match state.runner.table().get(&id) {
                Some(record) => Location::file(record.mountpoint.clone()),
                // The share left between the repaint and the click. The card is
                // already gone from the table, so the next repaint drops it too.
                None => return,
            }
        }
    };
    navigate(ctx, location, true);
}

fn run_drive_action(ctx: &Ctx, action: &str, token: &str) {
    let Some((card, volume)) = DEVICES.with_borrow(|cards| {
        cards.iter().find_map(|card| {
            let volume = card.volume.as_ref()?;
            (volume.token == token).then(|| (card.id.clone(), volume.clone()))
        })
    }) else {
        return;
    };
    if action == "unmount-volume" {
        if volume.managed
            && let CardId::Device {
                path,
                mountpoint: Some(point),
            } = card
        {
            device_action(ctx, path, Some(point));
        }
        return;
    }
    let operation = match action {
        "drive-properties" => devices::DriveAction::Properties,
        "format-volume" => devices::DriveAction::Format,
        "eject" => devices::DriveAction::Eject,
        _ => return,
    };
    let drive = volume.drive;
    if !DRIVE_BUSY.with_borrow_mut(|busy| busy.insert(drive.clone())) {
        return;
    }
    let slot = ctx.slot.downgrade();
    glib::spawn_future_local(async move {
        let outcome =
            gio::spawn_blocking(move || devices::drive_operation(&volume.token, operation)).await;
        DRIVE_BUSY.with_borrow_mut(|busy| busy.remove(&drive));
        if let Some(ctx) = by_slot(&slot) {
            match outcome {
                Ok(Ok(())) if operation == devices::DriveAction::Eject => {
                    show_banner(&ctx, &crate::tr("Drive ejected."));
                }
                Ok(Ok(())) => (),
                Ok(Err(message)) => show_banner(&ctx, &message),
                Err(_) => show_banner(&ctx, &crate::tr("Drive operation failed.")),
            }
            show_cards(&ctx);
        }
    });
}

fn device_action(ctx: &Ctx, device: PathBuf, mountpoint: Option<PathBuf>) {
    start_device_action(ctx, device, mountpoint, false, false);
}

fn start_device_action(
    ctx: &Ctx,
    device: PathBuf,
    mountpoint: Option<PathBuf>,
    open_after: bool,
    automatic: bool,
) {
    let Some(handle) = ctx.handle.borrow().clone() else {
        return;
    };
    let token = DEVICES.with_borrow(|cards| {
        cards.iter().find_map(|card| {
            let CardId::Device { path, .. } = &card.id else {
                return None;
            };
            (path == &device).then_some(card.volume.as_ref()?.token.clone())
        })
    });
    let Some(token) = token else { return };
    thread::spawn(move || {
        let mounted = mountpoint.is_none();
        let result = devices::change_mount(&token, mountpoint.as_ref(), automatic);
        let success = result.is_ok();
        let (target, message) = match result {
            Ok(point) => (
                point,
                if mounted {
                    crate::tr("Volume mounted")
                } else {
                    crate::tr("Volume safe to remove")
                },
            ),
            Err(error) => (
                mountpoint.unwrap_or_default(),
                if automatic { String::new() } else { error },
            ),
        };
        handle.send(Event::DeviceAction {
            message,
            success,
            target,
            mounted,
            open_after,
        });
    });
}

/// Let go of a share, on a worker.
///
/// [`Runner::unmount`] blocks on `umount`, on a FUSE daemon's shutdown and
/// sometimes on polkit, and a window that froze for two seconds over a share that
/// was busy looked broken even when it was only waiting. The worker owns its own
/// runner, the same as the connect dialog's, because the record it retires has to
/// be written against a table read after the dialog's answer rather than against
/// one read when the window opened.
fn unmount_card(ctx: &Ctx, id: &str) {
    let Some(handle) = ctx.handle.borrow().clone() else {
        return;
    };
    let id = id.to_string();
    let spawned = thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(move || {
            let mut runner = Runner::open(Layout::system());
            let report = runner.unmount(&id);
            handle.send(Event::Unmounted { report });
        });
    if spawned.is_err() {
        // Out of threads. Nothing was attempted, so the message says so rather
        // than naming a backend that never ran.
        if let Some(handle) = ctx.handle.borrow().clone() {
            handle.send(Event::Unmounted {
                report: Report {
                    message: crate::tr("cannot start an unmount"),
                    id: None,
                    ok: false,
                },
            });
        }
    }
}

/// The window actions and their accelerators. Split in three because each part
/// is a coherent set — moving, displaying, and the extras — and one function
/// holding all of them is longer than it is deep.
fn wire_actions(app: &gtk::Application, window: &gtk::ApplicationWindow, ctx: &Ctx) {
    let mut actions = nav_actions(ctx);
    actions.extend(view_actions(app, ctx));
    actions.extend(zoom::actions(ctx));
    actions.extend(op_actions(ctx));
    actions.extend(links::actions(ctx));
    actions.extend(bookmark_actions(ctx));
    actions.extend(mount_actions(ctx));
    for name in [
        "format-volume",
        "eject",
        "unmount-volume",
        "drive-properties",
    ] {
        let action = gio::SimpleAction::new(name, Some(glib::VariantTy::STRING));
        let slot = ctx.slot.downgrade();
        action.connect_activate(move |_, value| {
            if let Some(ctx) = by_slot(&slot)
                && let Some(token) = value.and_then(glib::Variant::str)
            {
                run_drive_action(&ctx, name, token);
            }
        });
        actions.push(Rc::new(action));
    }
    actions.extend(context_actions(ctx));
    for action in &actions {
        if ctx.admin.borrow().is_some() {
            ActionMapExt::remove_action(window, &action.name());
        } else {
            ActionMapExt::add_action(window, action.as_ref());
        }
    }
    install_accels(app);
    sync_buttons(ctx);
    enable(window, "undo", ctx.jobs.is_undoable());
    for name in ["cancel", "pause", "transfer"] {
        enable(window, name, ctx.jobs.is_running());
    }
    state(window, "pause", ctx.jobs.is_paused());
}

/// The four commands a mount row's menu offers, each about the share the row names
/// rather than about the folder in the title bar.
///
/// None is ever disabled, for the reason [`bookmark_actions`] gives: the gate is
/// the menu, which [`panel::menu_for`] builds only for a mount row and only in the
/// rows that row's state allows. What the kernel says can change while a menu sits
/// open — another window, the sweep on its timer, the share's own daemon dying — so
/// each handler asks again and says what it finds.
///
/// Disconnect, Reconnect and Forget may all need a helper and run on workers.
fn mount_actions(ctx: &Ctx) -> Vec<Rc<gio::SimpleAction>> {
    let disconnect = gio::SimpleAction::new("disconnect", Some(glib::VariantTy::STRING));
    disconnect.connect_activate({
        let ctx = ctx.clone();
        move |_action, parameter| {
            let Some(id) = share_named(parameter) else {
                return;
            };
            unmount_card(&ctx, &id);
        }
    });

    let reconnect = gio::SimpleAction::new("reconnect", Some(glib::VariantTy::STRING));
    reconnect.connect_activate({
        let ctx = ctx.clone();
        move |_action, parameter| {
            let Some(id) = share_named(parameter) else {
                return;
            };
            reconnect_row(&ctx, &id);
        }
    });

    let forget = gio::SimpleAction::new("forget-share", Some(glib::VariantTy::STRING));
    forget.connect_activate({
        let ctx = ctx.clone();
        move |_action, parameter| {
            let Some(id) = share_named(parameter) else {
                return;
            };
            forget_share(&ctx, &id);
        }
    });

    let autostart = gio::SimpleAction::new("autostart-share", Some(glib::VariantTy::STRING));
    autostart.connect_activate({
        let ctx = ctx.clone();
        move |_action, parameter| {
            let Some(id) = share_named(parameter) else {
                return;
            };
            set_share_autostart(&ctx, &id);
        }
    });

    vec![
        Rc::new(disconnect),
        Rc::new(reconnect),
        Rc::new(forget),
        Rc::new(autostart),
    ]
}

/// The record id a sidebar menu row named.
///
/// An id rather than a URI, where a bookmark's menu row carries a URI: a share has
/// no location of its own until it is mounted, and the mount point is derived from
/// the id anyway. What the two have in common is that neither is a position in the
/// list, so a menu left open across a rebuild still names the row it opened over.
fn share_named(parameter: Option<&glib::Variant>) -> Option<String> {
    Some(parameter?.str()?.to_string())
}

/// Mount a listed share again, on a worker.
///
/// The same shape as [`unmount_card`] and for the same reason: mounting waits on a
/// helper process and sometimes on polkit, and the window that asked stays
/// responsive while it waits. The worker owns its own runner, so the answer arrives
/// as [`Event::Mounted`] and is handled by [`mounted`] — which re-reads the table,
/// repaints, and steps into the share. Stepping in is what a user who pressed
/// Reconnect wants too: the point of the row is to be standing in the share
/// afterwards, and the share's own contents are the success message.
///
fn reconnect_row(ctx: &Ctx, id: &str) {
    let Some(handle) = ctx.handle.borrow().clone() else {
        return;
    };
    let retry = {
        let state = ctx.shared.state.borrow();
        let Some(record) = state.runner.table().get(id) else {
            return;
        };
        if display_state(&state.runner, id) == ufm_mount::MountState::Stale {
            drop(state);
            show_banner(
                ctx,
                &crate::tr("Disconnect the stale share before reconnecting."),
            );
            return;
        }
        (!state.runner.can_reconnect(&record.share)
            || record.last_error.is_some()
                && record.share.protocol.uses_password()
                && record.share.user.is_some())
        .then(|| record.share.clone())
    };
    if let Some(share) = retry
        && let Some(window) = ctx.window.upgrade()
    {
        connect::reconnect(&window, &handle, share);
        return;
    }
    let id = id.to_string();
    let spawned = thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(move || {
            let mut runner = Runner::open(Layout::system());
            let report = runner.reconnect(&id);
            handle.send(Event::Mounted { report });
        });
    if spawned.is_err() {
        // Out of threads. Nothing was attempted, so the message says so rather
        // than naming a backend that never ran.
        if let Some(handle) = ctx.handle.borrow().clone() {
            handle.send(Event::Mounted {
                report: Report {
                    message: "cannot start a mount".to_string(),
                    id: None,
                    ok: false,
                },
            });
        }
    }
}

/// Stop listing a share, from the sidebar row that named it.
///
/// The worker detaches stale endpoints first. Live shares require Disconnect.
fn forget_share(ctx: &Ctx, id: &str) {
    let Some(handle) = ctx.handle.borrow().clone() else {
        return;
    };
    let id = id.to_owned();
    gio::spawn_blocking(move || {
        let report = Runner::open(Layout::system()).forget_share(&id);
        handle.send(Event::Unmounted { report });
    });
}

/// Flip whether a share connects at login, from the sidebar row that named it.
///
/// The action toggles rather than sets, because the menu row it comes from reads as
/// the opposite of the current answer and carries no boolean of its own: one
/// parameter shape for all four mount rows keeps [`panel::MenuRow`] a label plus an
/// action plus an id, and the row's label is already the feedback about what state
/// the press found. A menu left open across a change in another window therefore
/// acts on the state as it is now, which is what the other three rows do too.
///
/// This changes one preference and never launches a mount helper.
fn set_share_autostart(ctx: &Ctx, id: &str) {
    let wanted = {
        let state = ctx.shared.state.borrow();
        !state
            .runner
            .table()
            .get(id)
            .is_some_and(|record| record.autostart)
    };
    let saved = ctx
        .shared
        .state
        .borrow_mut()
        .runner
        .set_autostart(id, wanted);
    tell_windows_about_mounts();
    if !saved
        && !ctx
            .shared
            .state
            .borrow()
            .runner
            .table()
            .get(id)
            .is_some_and(|r| r.autostart == wanted)
    {
        show_banner(
            ctx,
            &crate::tr("Could not save the login preference. Try again shortly."),
        );
    }
}

/// Where the window can go: back, forward, up, and a re-read of where we are.
fn nav_actions(ctx: &Ctx) -> Vec<Rc<gio::SimpleAction>> {
    let back = gio::SimpleAction::new("back", None);
    back.connect_activate({
        let ctx = ctx.clone();
        move |_action, _parameter| {
            let target = ctx.shared.state.borrow_mut().history.go_back();
            if let Some(location) = target {
                navigate(&ctx, location, false);
            }
        }
    });

    let forward = gio::SimpleAction::new("forward", None);
    forward.connect_activate({
        let ctx = ctx.clone();
        move |_action, _parameter| {
            let target = ctx.shared.state.borrow_mut().history.go_forward();
            if let Some(location) = target {
                navigate(&ctx, location, false);
            }
        }
    });

    let up = gio::SimpleAction::new("up", None);
    up.connect_activate({
        let ctx = ctx.clone();
        move |_action, _parameter| go_up(&ctx)
    });

    let refresh = gio::SimpleAction::new("refresh", None);
    refresh.connect_activate({
        let ctx = ctx.clone();
        move |_action, _parameter| {
            // The cached parent columns first, then the folder itself, which is
            // what `navigate` re-reads. Without the first half a refresh would
            // leave a stale column on screen next to a fresh one.
            //
            // Everything is forgotten rather than just the folders on screen: the
            // point of the button is that the user distrusts what the window
            // remembers, and a re-read that answers from the cache would prove
            // them right in the worst way.
            devices::invalidate();
            if ctx.modes.visible_child_name().as_deref() == Some("applications")
                && let Some(page) = ctx.applications.get()
            {
                page.invalidate();
            }
            ctx.shared.readers.clear_listings();
            ctx.columns.reload();
            let current = ctx.shared.state.borrow().current.clone();
            if let Some(location) = current {
                navigate(&ctx, location, false);
            }
        }
    });

    // Close. GTK has one already, `window.close`, installed on the widget class
    // and wired to the title bar's button, and it does the same thing this does.
    // It is not enough: the set of actions a window exports over D-Bus is the set
    // added to its `win` group, and GTK's built-ins are not in that group, so a
    // window this program can be told about over the bus cannot be told to go away
    // over the bus. That is a hole in the interface rather than in the test that
    // found it — an automation client, or another program on the session, is
    // offered a window it cannot close.
    //
    // `close` rather than a request: this asks the window to close, which runs the
    // close handler that drops it from `OPEN`, and a handler that came back
    // `Propagation::Stop` would leave the window on screen with no way to say so.
    vec![
        Rc::new(back),
        Rc::new(forward),
        Rc::new(up),
        Rc::new(refresh),
    ]
}

/// What the window shows, and the two commands that are neither. The mode action
/// is in [`mode_action`] and the two search commands in [`search_actions`].
fn view_actions(app: &gtk::Application, ctx: &Ctx) -> Vec<Rc<gio::SimpleAction>> {
    let mut actions = vec![mode_action(ctx)];
    let drop_files = gio::SimpleAction::new(
        "drop-files",
        Some(glib::VariantTy::new("(sasb)").expect("drop argument type")),
    );
    drop_files.connect_activate({
        let ctx = ctx.clone();
        move |_, value| {
            let Some((destination, uris, moving)) =
                value.and_then(|value| value.get::<(String, Vec<String>, bool)>())
            else {
                return;
            };
            drops::submit(
                &ctx,
                &destination,
                uris,
                if moving { "move" } else { "copy" },
            );
        }
    });
    actions.push(Rc::new(drop_files));
    let transfer = gio::SimpleAction::new(
        "transfer-files",
        Some(glib::VariantTy::new("(sass)").unwrap()),
    );
    let slot = ctx.slot.downgrade();
    transfer.connect_activate(move |_, value| {
        if let Some((destination, uris, mode)) =
            value.and_then(|v| v.get::<(String, Vec<String>, String)>())
            && let Some(ctx) = by_slot(&slot)
        {
            drops::submit(&ctx, &destination, uris, &mode);
        }
    });
    actions.push(Rc::new(transfer));
    let drop_app = gio::SimpleAction::new("drop-app", Some(glib::VariantTy::new("(ss)").unwrap()));
    let slot = ctx.slot.downgrade();
    drop_app.connect_activate(move |_, value| {
        let Some((destination, id)) = value.and_then(|v| v.get::<(String, String)>()) else {
            return;
        };
        let Some(ctx) = by_slot(&slot) else { return };
        if ctx.admin.borrow().is_some() {
            return;
        }
        let Some(folder) = Location::parse(&destination).ok().filter(Location::is_real) else {
            return;
        };
        let Some(dir) = folder.as_path().map(Path::to_owned) else {
            return;
        };
        let Some((_, handle)) = sink_for(&ctx) else {
            return;
        };
        let failure = crate::tr("Could not create link.");
        ops::spawn(&handle, move || {
            match ufm_links::create_application_link(&dir, &id) {
                Ok(path) => {
                    let mut done = ops::Outcome::done("");
                    done.note(&folder);
                    done.undo = Some(undo::Record {
                        effect: undo::Effect::Created(vec![Location::file(path)]),
                        replaced: Vec::new(),
                        stash: None,
                    });
                    done
                }
                Err(e) => ops::Outcome::failed(format!("{failure} {e}")),
            }
        });
    });
    actions.push(Rc::new(drop_app));

    let restore = gio::SimpleAction::new("restore-trash", None);
    restore.connect_activate({
        let ctx = ctx.clone();
        move |_, _| {
            let Some(handle) = ctx.deck.upgrade().map(|d| d.queue.handle()) else {
                return;
            };
            let picked = targets(&ctx);
            ops::spawn_transfer(
                &handle,
                &ctx.jobs,
                transfer::Watch::bare(
                    super::jobs::Kind::Undo,
                    mark("Restoring from Trash"),
                    &ctx.jobs,
                ),
                Some(picked.len() as u64),
                super::jobs::Unit::Rows,
                move |brake, reporter| {
                    let rows = picked
                        .iter()
                        .filter_map(|entry| trash::find(&entry.location))
                        .map(|item| undo::Trashed {
                            home: Location::file(item.original),
                            entry: Some(item.stored),
                        })
                        .collect();
                    let record = undo::Record {
                        effect: undo::Effect::Trashed(rows),
                        replaced: Vec::new(),
                        stash: None,
                    };
                    let mut outcome = record.apply(brake, reporter);
                    outcome.changed.push(Location::Virtual(VirtualDir::Trash));
                    outcome
                },
            );
        }
    });
    actions.push(Rc::new(restore));
    actions.push(discard_action("empty-trash", true, ctx));
    let sort = gio::SimpleAction::new("sort", Some(glib::VariantTy::STRING));
    sort.connect_activate({
        let ctx = ctx.clone();
        move |_, parameter| {
            let Some(field) = parameter.and_then(|value| value.get::<String>()) else {
                return;
            };
            let Some(view) = ctx.view.upgrade() else {
                return;
            };
            let mut key = view.sort_key();
            match field.as_str() {
                "name" => key.field = SortField::Name,
                "size" => key.field = SortField::Size,
                "type" => key.field = SortField::Kind,
                "modified" => key.field = SortField::Modified,
                "reverse" => key.descending = !key.descending,
                _ => return,
            }
            resort(&ctx, key);
        }
    });
    actions.push(Rc::new(sort));
    actions.extend(search_actions(ctx));

    let hidden = gio::SimpleAction::new_stateful(
        "hidden",
        Some(glib::VariantTy::BOOLEAN),
        &ctx.shared.prefs.borrow().show_hidden.to_variant(),
    );
    hidden.connect_change_state({
        let ctx = ctx.clone();
        move |action, value| {
            let show = value.and_then(glib::Variant::get::<bool>).unwrap_or(false);
            edit_prefs(&ctx.shared, |prefs| prefs.show_hidden = show);
            action.set_state(&show.to_variant());
            // Cached panes were read under the other rule.
            ctx.columns.set_show_hidden(show);
            // And so was the last page of results, which is why the bar gets the
            // switch too rather than being left to disagree with the view.
            ctx.find.set_show_hidden(show);
            let current = ctx.shared.state.borrow().current.clone();
            if let Some(location) = current {
                navigate(&ctx, location, false);
            }
        }
    });

    // The same shape as `hidden`: a switch whose state is the preference, so the
    // menu shows a checkmark that matches what the window is doing. Unlike
    // `hidden` this one needs no re-read — the rows on screen are the same files
    // either way — so it re-binds them instead, which is what asks the factories
    // for a picture or leaves them with the themed icon.
    let thumbnails = gio::SimpleAction::new_stateful(
        "thumbnails",
        Some(glib::VariantTy::BOOLEAN),
        &ctx.shared.prefs.borrow().thumbnails.to_variant(),
    );
    thumbnails.connect_change_state({
        let ctx = ctx.clone();
        move |action, value| {
            let on = value.and_then(glib::Variant::get::<bool>).unwrap_or(false);
            edit_prefs(&ctx.shared, |prefs| prefs.thumbnails = on);
            action.set_state(&on.to_variant());
            ctx.thumbs.set_enabled(on);
            for tab in living().into_iter().filter(|tab| tab.window == ctx.window) {
                tab.shared.prefs.borrow_mut().thumbnails = on;
                if tab.deck.upgrade().is_some_and(|deck| deck.visible(&tab))
                    && let Some(view) = tab.view.upgrade()
                {
                    view.rebind();
                }
                tab.columns.rebind();
            }
            sync_inspector(&ctx);
        }
    });

    let new_window = gio::SimpleAction::new("new-window", None);
    new_window.connect_activate({
        let app = app.clone();
        move |_action, _parameter| open(&app, &[])
    });

    // The dialog needs the window to be transient for and the queue to report
    // through, both of which a handler can only reach by upgrading — the point of
    // `Ctx` being cheap to clone rather than of passing widgets around.
    let connect_server = gio::SimpleAction::new("connect", None);
    connect_server.connect_activate({
        let ctx = ctx.clone();
        move |_action, _parameter| {
            let (Some(window), Some(handle)) = (
                ctx.window.upgrade(),
                ctx.deck.upgrade().map(|d| d.queue.handle()),
            ) else {
                return;
            };
            connect::open(&window, &handle);
        }
    });

    actions.extend([
        Rc::new(hidden),
        Rc::new(thumbnails),
        Rc::new(new_window),
        Rc::new(connect_server),
    ]);
    actions
}

/// The three presentations, as one stateful action so GTK can draw a radio group
/// without three separate actions.
fn mode_action(ctx: &Ctx) -> Rc<gio::SimpleAction> {
    let mode = gio::SimpleAction::new_stateful(
        "mode",
        Some(glib::VariantTy::STRING),
        &mode_name(ctx.mode.get()).to_variant(),
    );
    mode.connect_activate({
        let ctx = ctx.clone();
        move |action, parameter| {
            let Some(name) = parameter.and_then(glib::Variant::get::<String>) else {
                return;
            };
            let Some(mode) = mode_named(&name) else {
                return;
            };
            ctx.mode.set(mode);
            let columns = mode == ViewMode::Columns;
            let was_columns = columns_on(&ctx);
            let here = ctx.shared.state.borrow().current.clone();
            let child = here.as_ref().map_or_else(
                || if columns { "columns" } else { "view" },
                |location| presentation(location, mode),
            );
            let child = if ctx.shared.state.borrow().results.is_some() {
                "view"
            } else {
                child
            };
            if let Some(view) = ctx.view.upgrade() {
                view.set_mode_at(
                    flat_mode(mode, child),
                    zoom::pixels(&ctx.shared.prefs.borrow(), flat_mode(mode, child)),
                );
            }
            retitle_view_page(&ctx);
            ctx.modes.set_visible_child_name(child);
            if child != "columns" {
                ctx.columns.forget();
            }
            // Coming back to columns after a while, or arriving here for the
            // first time: the chain has to be built, and any pane that was
            // dropped while hidden has to come back.
            if columns && !was_columns && child == "columns" {
                let current = ctx.shared.state.borrow().current.clone();
                if let Some(location) = current {
                    ctx.columns.show_chain(&location);
                    // The chain leaves the deepest pane to a read the window
                    // would normally be making. Here it is not: the folder is
                    // already on screen in another form, and its listing is
                    // sitting in `shown`. Handing those rows over is what stops
                    // the column for the folder in the title bar appearing empty
                    // until the next navigation. While a read really is running
                    // the pane stays as the chain left it, because those rows
                    // would then be thrown away by the answer that is coming.
                    let read = ctx.shared.state.borrow().read;
                    if let Some(read) = read {
                        ctx.columns.expect_leaf(read);
                    } else {
                        let state = ctx.shared.state.borrow();
                        if state.query.is_empty()
                            && let Some(view) = ctx.view.upgrade()
                        {
                            drop(state);
                            ctx.columns.share_leaf(&location, &view);
                        } else {
                            ctx.columns.fill_leaf(&location, &state.shown);
                            ctx.columns
                                .set_filter(&location, &filter(&state.shown, &state.query));
                        }
                    }
                }
            }
            action.set_state(&name.to_variant());
            sync_watches(&ctx);
        }
    });
    Rc::new(mode)
}

/// The two search commands. The filter is free and instant but cannot see
/// outside the folder; the bar costs a round trip and finds the file that is
/// three folders down. Opening one hides the other, because the two do not
/// compose — index results are already a narrowed set.
fn search_actions(ctx: &Ctx) -> Vec<Rc<gio::SimpleAction>> {
    let filter = gio::SimpleAction::new("search", None);
    filter.connect_activate({
        let ctx = ctx.clone();
        move |_action, _parameter| {
            ctx.find.clear();
            if let Some(entry) = ctx.search.borrow().as_ref() {
                entry.set_visible(true);
                entry.grab_focus();
            }
        }
    });

    let find = gio::SimpleAction::new("find", None);
    find.connect_activate({
        let ctx = ctx.clone();
        move |_action, _parameter| {
            if let Some(entry) = ctx.search.borrow().as_ref() {
                if entry.get_visible() {
                    entry.emit_by_name::<()>("stop-search", &[]);
                }
            }
            ctx.find.show_here();
        }
    });

    let clear = gio::SimpleAction::new("clear-search", None);
    clear.connect_activate({
        let ctx = ctx.clone();
        move |_, _| {
            ctx.find.clear();
            if let Some(entry) = ctx.search.borrow().as_ref() {
                entry.emit_by_name::<()>("stop-search", &[]);
            }
        }
    });
    vec![Rc::new(filter), Rc::new(find), Rc::new(clear)]
}

/// The file operations: create, rename, throw away, and move between folders.
///
/// Every handler reaches the window and the queue by upgrading, for the same
/// reason the connect action does: a handler outlives the call that installed it
/// and cannot hold either by reference. Nothing here reads a directory. The rows
/// to act on come from the selection, the work happens on a worker, and the
/// answer arrives through [`operated`] — which is also why no handler has to be
/// careful about a folder that changes underneath it.
fn op_actions(ctx: &Ctx) -> Vec<Rc<gio::SimpleAction>> {
    let new_folder = gio::SimpleAction::new("new-folder", None);
    new_folder.connect_activate({
        let ctx = ctx.clone();
        move |_action, _parameter| {
            let Some((window, handle)) = sink_for(&ctx) else {
                return;
            };
            let Some(folder) = target_folder(&ctx) else {
                return;
            };
            ops::ask_new_folder(&window, &handle, &folder);
        }
    });

    let rename = one_row_action("rename", ctx, |window, handle, entry| {
        ops::ask_rename(&window, &handle, entry);
    });

    let paste = gio::SimpleAction::new("paste", None);
    paste.connect_activate({
        let ctx = ctx.clone();
        move |_action, _parameter| {
            let Some((window, handle)) = sink_for(&ctx) else {
                return;
            };
            let Some(folder) = target_folder(&ctx) else {
                return;
            };
            let clipboard = window.clipboard();
            let readers = ctx.shared.readers.clone();
            let ctx = ctx.clone();
            glib::spawn_future_local(async move {
                match clipboard::read(clipboard, readers).await {
                    Ok((entries, transfer)) => {
                        let plan = ops::plan(&entries, &folder, transfer);
                        // The conflict chooser runs a nested main loop. Dispatch it
                        // after the clipboard future has returned to avoid polling
                        // the same GLib future recursively while a dialog is open.
                        glib::idle_add_local_once(move || {
                            conflict::paste(&window, &handle, &ctx.jobs, plan, transfer);
                        });
                    }
                    Err(message) => show_banner(&ctx, &message),
                }
            });
        }
    });

    let unpack = gio::SimpleAction::new("extract", None);
    unpack.connect_activate({
        let ctx = ctx.clone();
        move |_action, _parameter| {
            let Some(handle) = ctx.deck.upgrade().map(|d| d.queue.handle()) else {
                return;
            };
            let Some(container) = extract_target(&ctx) else {
                return;
            };
            extract::extract(&handle, &ctx.jobs, container);
        }
    });

    // Registered disabled, and enabled by the table's own change callback rather
    // than by a sync function: unlike the other actions here, the answer to "is
    // there a job to stop?" changes while the window sits still, because a worker
    // finishes whenever it finishes. See [`cancel_action`].
    let cancel = cancel_action(ctx);
    let cancel_job = gio::SimpleAction::new("cancel-job", Some(glib::VariantTy::UINT64));
    cancel_job.connect_activate({
        let jobs = ctx.jobs.clone();
        move |_, value| {
            if let Some(id) = value.and_then(|value| value.get::<u64>()) {
                jobs.pull(id);
            }
        }
    });
    // The same treatment for the same reason: an operation becomes available to
    // undo when its worker reports, and stops being available when it is spent.
    // See [`undo_action`].
    let undo = undo_action(ctx);

    // The shared brakes hold the state across all transfer controls.
    let pause = gio::SimpleAction::new_stateful("pause", None, &false.to_variant());
    pause.set_enabled(false);
    pause.connect_change_state({
        let jobs = Rc::clone(&ctx.jobs);
        move |action, value| {
            let held = value.and_then(glib::Variant::get::<bool>).unwrap_or(false);
            jobs.set_paused(held);
            action.set_state(&held.to_variant());
        }
    });
    // Transfer ids remain valid across windows.
    let details = gio::SimpleAction::new("transfer", Some(glib::VariantTy::UINT64));
    details.set_enabled(false);
    details.connect_activate(|_action, value| {
        if let Some(id) = value.and_then(glib::Variant::get::<u64>) {
            transfer::open(id);
        }
    });

    let star = star_action(ctx);
    let bookmark = bookmark_action(ctx);

    let slot = ctx.slot.downgrade();
    let facts = one_row_action("properties", ctx, move |window, handle, entry| {
        let Some(c) = by_slot(&slot) else { return };
        let slot = slot.clone();
        props::show(&window, &handle, entry, &c.thumbs, move |loc| {
            if let Some(c) = by_slot(&slot) {
                navigate(&c, loc, true);
            }
        });
    });

    let chooser = one_row_action("open-with", ctx, |window, handle, entry| {
        openwith::show(&window, &handle, entry);
    });

    vec![
        Rc::new(new_folder),
        rename,
        star,
        bookmark,
        discard_action("trash", false, ctx),
        discard_action("delete", true, ctx),
        pickup_action("copy", ops::Transfer::Copy, ctx),
        pickup_action("cut", ops::Transfer::Move, ctx),
        Rc::new(paste),
        Rc::new(unpack),
        cancel,
        undo,
        Rc::new(pause),
        Rc::new(details),
        chooser,
        facts,
    ]
}

/// `star`: add or remove a star on every row the operation would act on.
///
/// One action for both directions, and the rows decide which way each of them
/// goes: a selection of three holding two stars and one plain row stars the
/// plain one and leaves the others alone, which is the only reading that never
/// destroys a star the user put somewhere else. The label the menu shows comes
/// from [`popup::Scope::starred`], which says whether every row is starred.
///
/// The listings are re-stamped rather than re-read — a star is not something the
/// filesystem stores — and the file is read once, inside [`edit_stars`], so that a
/// star this window put on lands on top of whatever another window saved rather
/// than on top of the list this window loaded when it opened.
fn star_action(ctx: &Ctx) -> Rc<gio::SimpleAction> {
    let star = gio::SimpleAction::new("star", None);
    star.connect_activate({
        let ctx = ctx.clone();
        move |_action, _parameter| {
            let picked = targets(&ctx);
            if picked.is_empty() {
                return;
            }
            let now = SystemTime::now();
            // `None` when nothing moved, which leaves the file alone: a selection
            // of three rows that were all already starred is not a change worth a
            // write, and writing would move another window's star for no reason.
            let _ = edit_stars(&ctx.shared, |starred| {
                let changed = picked
                    .iter()
                    // `toggle` reports the state a row is in afterwards rather
                    // than whether it moved, so counting its answer would count
                    // the stars put on and miss every star taken off — which
                    // would leave an un-star unpersisted and its badge lit.
                    .filter(|entry| {
                        let before = starred.contains(&entry.location);
                        starred.toggle(entry.location.clone(), now) != before
                    })
                    .count();
                (changed > 0).then_some(())
            });
        }
    });
    Rc::new(star)
}

/// Whether every row a menu covers already carries a star. An empty selection
/// counts as not starred: over the background there is no row to unstar, and the
/// menu leaves the command out there anyway.
fn all_starred(picked: &[Entry]) -> bool {
    !picked.is_empty()
        && picked
            .iter()
            .all(|entry| entry.flags.contains(EntryFlags::STARRED))
}

/// Tell everything on screen that the star list changed, so a badge follows the
/// change without a directory being read a second time.
///
/// Three places hold a row: the listings the window keeps, the model behind the
/// grid and list views, and the cached listings inside each column pane. All
/// three are re-stamped from the store. A star is not something the filesystem
/// stores, so a re-read would not settle it — the flags have to be rewritten
/// where they already are.
fn refresh_badges(ctx: &Ctx) {
    let starred = ctx.shared.starred.borrow().clone();
    {
        let mut state = ctx.shared.state.borrow_mut();
        starred.stamp(&mut state.shown);
        if let Some(results) = state.results.as_mut() {
            starred.stamp(results);
        }
    }
    if let Some(view) = ctx.view.upgrade() {
        view.restamp(&starred);
    }
    ctx.columns.restamp(&starred);
    // The collection itself can be the thing on screen, and a star removed from
    // a row there takes the row away rather than re-labelling it.
    let on_collection = ctx
        .shared
        .state
        .borrow()
        .current
        .as_ref()
        .is_some_and(|here| here.virtual_dir() == Some(VirtualDir::Starred));
    if on_collection && let Some(view) = ctx.view.upgrade() {
        show_starred(ctx, &view);
    }
}

/// An action whose handler acts on exactly one selected row, and stays quiet
/// otherwise rather than guessing which of them the user meant.
///
/// Renaming a selection of three has no obvious answer, and neither does a dialog
/// about three files or a chooser asked which of three to open: a user who
/// selected three usually wanted the folder they are looking at rather than a
/// summary of a third of it. `act` runs on the one row the selection holds.
fn one_row_action(
    name: &str,
    ctx: &Ctx,
    act: impl Fn(gtk::ApplicationWindow, Handle, &Entry) + 'static,
) -> Rc<gio::SimpleAction> {
    let action = gio::SimpleAction::new(name, None);
    action.connect_activate({
        let ctx = ctx.clone();
        move |_action, _parameter| {
            let Some((window, handle)) = sink_for(&ctx) else {
                return;
            };
            let picked = targets(&ctx);
            let [entry] = picked.as_slice() else {
                return;
            };
            act(window, handle, entry);
        }
    });
    Rc::new(action)
}

/// `undo`: put the last operation this window did back.
///
/// Built disabled like `win.cancel`, and for the same reason — the moment an
/// operation becomes undoable is a worker reporting an outcome, not a moment the
/// window picked, so [`wire_jobs`] connects the action to the job table. The table
/// holds one record, which is what makes the button say no the second time.
fn undo_action(ctx: &Ctx) -> Rc<gio::SimpleAction> {
    let undo = gio::SimpleAction::new("undo", None);
    undo.set_enabled(false);
    undo.connect_activate({
        let ctx = ctx.clone();
        move |_action, _parameter| {
            let Some(handle) = ctx.deck.upgrade().map(|d| d.queue.handle()) else {
                return;
            };
            undo::undo(&handle, &ctx.jobs);
        }
    });
    Rc::new(undo)
}

/// `cancel`: stop everything this window has running.
///
/// Built disabled. The window does not enable it from a sync function the way the
/// other file commands are synced, because a job ends on a worker at a moment the
/// window is not involved in; [`wire_jobs`] connects the action to the job table
/// itself, which is the only thing that always knows.
fn cancel_action(ctx: &Ctx) -> Rc<gio::SimpleAction> {
    let cancel = gio::SimpleAction::new("cancel", None);
    cancel.set_enabled(false);
    cancel.connect_activate({
        let jobs = Rc::clone(&ctx.jobs);
        move |_action, _parameter| jobs.pull_all()
    });
    Rc::new(cancel)
}

/// Which row the "Open With" chooser would be opened for, mirroring the
/// sensitivity rule in [`sync_open_with`] so the two cannot disagree.
///
/// Exactly one row, and one that an external program could be pointed at: a folder
/// is entered rather than opened, and a virtual location has no bytes to hand over.
fn open_with_target(ctx: &Ctx) -> Option<Entry> {
    let picked = targets(ctx);
    let [entry] = picked.as_slice() else {
        return None;
    };
    openwith::openable(entry).then(|| entry.clone())
}

/// Which container the extract command would unpack, mirroring the sensitivity
/// rule in [`sync_extract`] so the two can never disagree about what is on screen.
///
/// One selected row wins when it names a container. Otherwise the folder in the
/// title bar is the candidate, which is what makes the command work from inside
/// an archive: the user is standing in the thing they want unpacked.
fn extract_target(ctx: &Ctx) -> Option<Location> {
    let picked = targets(ctx);
    if let [entry] = picked.as_slice() {
        // A directory called `bundle.tar` has the right name and is still not
        // something to unpack; the reader would fail on it either way.
        if !entry.kind.is_dir() && extract::container_of(&entry.location).is_some() {
            return Some(entry.location.clone());
        }
    }
    let current = ctx.shared.state.borrow().current.clone()?;
    extract::container_of(&current).is_some().then_some(current)
}

/// Enable or disable the two commands whose answer depends on the selection
/// rather than on the folder or the clipboard. Both are synced from navigation
/// and from every change of selection, which is the only moment their answer can
/// change without a navigation.
fn in_trash(ctx: &Ctx) -> bool {
    ctx.shared
        .state
        .borrow()
        .current
        .as_ref()
        .is_some_and(|location| location.virtual_dir() == Some(VirtualDir::Trash))
}

fn sync_ops(ctx: &Ctx) {
    if !tabs::active(ctx) {
        return;
    }
    if let Some(window) = ctx.window.upgrade() {
        let in_trash = ctx
            .shared
            .state
            .borrow()
            .current
            .as_ref()
            .is_some_and(|here| here.virtual_dir() == Some(VirtualDir::Trash));
        let picked = targets(ctx);
        let local_selection =
            !picked.is_empty() && picked.iter().all(|entry| entry.location.is_real());
        // For search and collection results the parent can differ for each item.
        let editable = local_selection
            && (ctx.writable.get()
                || !ctx
                    .shared
                    .state
                    .borrow()
                    .current
                    .as_ref()
                    .is_some_and(Location::is_real));
        enable(&window, "restore-trash", in_trash && !picked.is_empty());
        enable(
            &window,
            "empty-trash",
            in_trash && !ctx.shared.state.borrow().shown.is_empty(),
        );
        enable(
            &window,
            "rename",
            !in_trash && editable && picked.len() == 1,
        );
        enable(&window, "trash", !in_trash && editable);
        enable(&window, "delete", editable);
        enable(&window, "cut", !in_trash && editable);
        enable(&window, "copy", local_selection);
        let other = ctx
            .deck
            .upgrade()
            .and_then(|d| d.other(ctx))
            .and_then(|c| target_folder(&c));
        for name in ["copy-other", "move-other"] {
            enable(
                &window,
                name,
                local_selection
                    && (name == "copy-other" || editable)
                    && !in_trash
                    && other.as_ref().is_some_and(Location::is_real),
            );
        }
        enable(&window, "expand", picked.len() == 1);
        enable(
            &window,
            "new-folder",
            !in_trash && ctx.writable.get() && target_folder(ctx).is_some(),
        );
        let apps = ctx.modes.visible_child_name().as_deref() == Some("applications");
        enable(
            &window,
            "drop-files",
            !in_trash && !apps && ctx.admin.borrow().is_none(),
        );
        enable(&window, "transfer-files", ctx.admin.borrow().is_none());
        enable(&window, "drop-app", ctx.admin.borrow().is_none());
    }
    sync_extract(ctx);
    sync_open_with(ctx);
    sync_properties(ctx);
    sync_preview(ctx);
    sync_star(ctx);
    sync_bookmark(ctx);
}

/// Enable or disable the bookmark. The condition is the folder in the title bar
/// rather than the selection: a bookmark is a name for a place you can return to,
/// and the place a window is standing in is the one thing a user cannot mistake
/// for another. So the command needs a real folder — `computer://` and the two
/// collections are not places a later window can be pointed at.
fn sync_bookmark(ctx: &Ctx) {
    if !tabs::active(ctx) {
        return;
    }
    let Some(window) = ctx.window.upgrade() else {
        return;
    };
    enable(&window, "bookmark", target_folder(ctx).is_some());
}

/// Whether the folder on screen is already in the sidebar, which is what decides
/// whether a menu says `Bookmark` or `Remove Bookmark`. Asked of the store rather
/// than of the sidebar's rows, because the rows are a rendering of it — and through
/// [`Bookmarks::find`], so that the answer follows the same comparison the store
/// itself makes rather than a second rule written beside it.
fn current_bookmarked(ctx: &Ctx) -> bool {
    target_folder(ctx).is_some_and(|folder| ctx.shared.bookmarks.borrow().find(&folder).is_some())
}

/// `bookmark`: put the folder in the title bar in the sidebar, or take it out.
///
/// One action for both directions, like `star`, and for the same reason: a menu
/// that offered both would ask the user which one takes effect. The label is
/// decided per opening by [`popup::Scope::bookmarked`], which can tell the two
/// apart because it is built after the folder is known.
///
/// The folder in the title bar and not the selected row, because a bookmark names
/// a place to return to and a row inside a folder is not that folder. The sidebar
/// is rebuilt from the list rather than patched, and the list is read once, inside
/// [`edit_bookmarks`], so a row this window adds lands on top of whatever another
/// window saved rather than replacing it.
fn bookmark_action(ctx: &Ctx) -> Rc<gio::SimpleAction> {
    let action = gio::SimpleAction::new("bookmark", None);
    action.connect_activate({
        let ctx = ctx.clone();
        move |_action, _parameter| {
            let Some(folder) = target_folder(&ctx) else {
                return;
            };
            let name = folder
                .file_name()
                .map_or_else(|| folder.display(), ToString::to_string);
            let Some(_) = edit_bookmarks(&ctx.shared, |bookmarks| {
                let message = if bookmarks.find(&folder).is_some() {
                    bookmarks.remove(&folder);
                    crate::tr("Bookmark removed for {name}").replace("{name}", &name)
                } else {
                    // No label, so the row says the folder's own name. That is the
                    // right default rather than a placeholder: the name a person
                    // would type is usually the one already on the folder, and
                    // `Rename` on the sidebar's menu is there for the times it is
                    // not.
                    bookmarks.add(folder.clone(), None);
                    crate::tr("Bookmarked {name}").replace("{name}", &name)
                };
                Some(message)
            }) else {
                return;
            };
        }
    });
    Rc::new(action)
}

/// The bookmark a sidebar menu row named.
///
/// The parameter is the URI the row was built with, re-parsed rather than carried
/// as a position: the menu can sit open across a rebuild, and a position says
/// nothing about which bookmark was meant once the list has moved. A URI that no
/// longer names a bookmark is not an error to report — the store lookup that
/// follows answers it — so this only answers whether there is a place to look up.
fn bookmark_named(parameter: Option<&glib::Variant>) -> Option<Location> {
    Location::parse(parameter?.str()?).ok()
}

/// The four commands a sidebar row offers, all of them about the bookmark the row
/// names rather than about the folder in the title bar.
///
/// None of the four is ever disabled, unlike [`bookmark_action`]: the gate is the
/// menu itself, which [`panel::menu_for`] only builds for a bookmark row. What the
/// store holds can change while the menu is open — another window, or a folder
/// deleted out from under the row — so each handler asks the store again and says
/// so when the answer has gone.
fn bookmark_actions(ctx: &Ctx) -> Vec<Rc<gio::SimpleAction>> {
    vec![
        rename_bookmark_action(ctx),
        shift_bookmark_action("bookmark-up", true, ctx),
        shift_bookmark_action("bookmark-down", false, ctx),
        remove_bookmark_action(ctx),
    ]
}

/// `rename-bookmark`: ask what the shortcut should be called, then write it.
///
/// The prompt is the reason this is a separate action from [`bookmark_action`]:
/// that one knows the folder and not the new name, and this one knows the name and
/// not the folder. The initial text is [`Bookmark::display`] rather than the stored
/// label, so a bookmark that has never been renamed is offered the name its row
/// actually shows rather than an empty box.
fn rename_bookmark_action(ctx: &Ctx) -> Rc<gio::SimpleAction> {
    let action = gio::SimpleAction::new("rename-bookmark", Some(glib::VariantTy::STRING));
    action.connect_activate({
        let ctx = ctx.clone();
        move |_action, parameter| {
            let (Some(window), Some(location)) = (ctx.window.upgrade(), bookmark_named(parameter))
            else {
                return;
            };
            let Some(bookmark) = ctx
                .shared
                .bookmark_items()
                .into_iter()
                .find(|bookmark| bookmark.location == location)
            else {
                return;
            };
            let current = bookmark.display();
            let worker = ctx.clone();
            ops::ask_bookmark_label(&window, &current, move |typed| {
                // Nothing is written when the rename finds no such row: the prompt
                // outlived the bookmark, removed in another window or by the same
                // keystroke twice, and the message says so rather than claiming a
                // rename that did not happen.
                let renamed = edit_bookmarks(&worker.shared, |bookmarks| {
                    bookmarks
                        .rename(&location, Some(typed))
                        .then_some(mark("Bookmark renamed"))
                });
                if renamed.is_none() {
                    show_banner(&worker, mark("That bookmark is no longer in the sidebar"));
                }
            });
        }
    });
    Rc::new(action)
}

/// `bookmark-up` and `bookmark-down`: one row, one direction, so one function.
///
/// The store's own reorder is what decides whether anything moves: a bookmark
/// already at the end of the list asked to go further down stays where it is, which
/// is why the row is offered rather than hidden at the edges — a menu whose rows
/// appear and disappear as the list moves is harder to learn than one that is
/// sometimes inert.
fn shift_bookmark_action(name: &'static str, up: bool, ctx: &Ctx) -> Rc<gio::SimpleAction> {
    let action = gio::SimpleAction::new(name, Some(glib::VariantTy::STRING));
    action.connect_activate({
        let ctx = ctx.clone();
        move |_action, parameter| {
            let Some(location) = bookmark_named(parameter) else {
                return;
            };
            let Some(_) = edit_bookmarks(&ctx.shared, |bookmarks| {
                let at = bookmarks.find(&location)?;
                let name = bookmarks.items[at].display();
                let to = if up {
                    at.saturating_sub(1)
                } else {
                    at.saturating_add(1)
                };
                bookmarks.move_item(at, to);
                let message = if up {
                    crate::tr("Moved {name} up")
                } else {
                    crate::tr("Moved {name} down")
                };
                Some(message.replace("{name}", &name))
            }) else {
                return;
            };
        }
    });
    Rc::new(action)
}

/// `remove-bookmark`: take the row out of the sidebar.
///
/// Not the same action as <kbd>Ctrl</kbd>D, which acts on the folder in the title
/// bar. Reached from a row, this one has to act on the row, and standing in
/// `~/Projects` while right-clicking the shortcut for `/srv/data` is exactly the
/// case where the two differ.
fn remove_bookmark_action(ctx: &Ctx) -> Rc<gio::SimpleAction> {
    let action = gio::SimpleAction::new("remove-bookmark", Some(glib::VariantTy::STRING));
    action.connect_activate({
        let ctx = ctx.clone();
        move |_action, parameter| {
            let Some(location) = bookmark_named(parameter) else {
                return;
            };
            let Some(_) = edit_bookmarks(&ctx.shared, |bookmarks| {
                // Already gone — removed in another window while this menu was open.
                // Nothing to write, and no message claiming a row was taken out.
                let at = bookmarks.find(&location)?;
                let name = bookmarks.items[at].display();
                bookmarks.remove(&location);
                Some(crate::tr("Bookmark removed for {name}").replace("{name}", &name))
            }) else {
                return;
            };
        }
    });
    Rc::new(action)
}

/// Repaint the sidebar from the store, and keep the row that matches the folder on
/// screen lit.
///
/// The whole list is rebuilt rather than one row inserted. A sidebar is a few dozen
/// rows and the rebuild is what [`Panel`] already does for mounts, so a diff would
/// be a second way to get the headings wrong. Rebuilding drops the selection, which
/// is why the current place is re-highlighted afterwards — without it, bookmarking
/// the folder you are standing in would leave the sidebar agreeing with nothing.
///
/// Kept apart from the message a command prints because a window that did not ask
/// for this change has nothing to say about it: [`edit_bookmarks`] calls this for
/// every window open, and telling a window its sidebar grew when nobody touched it
/// is a message that reads as a glitch.
fn repaint_places(ctx: &Ctx) {
    if let Some(panel) = ctx.panel.upgrade() {
        panel.set_places(places(&ctx.shared));
    }
    let current = ctx.shared.state.borrow().current.clone();
    if let Some(location) = current {
        select_place(ctx, &location);
    }
    sync_bookmark(ctx);
}

/// Enable or disable the star. Any row can be starred, and any number of them
/// together, so the condition is the simplest of the row commands: there has to
/// be a row.
fn sync_star(ctx: &Ctx) {
    if !tabs::active(ctx) {
        return;
    }
    let Some(window) = ctx.window.upgrade() else {
        return;
    };
    enable(&window, "star", !targets(ctx).is_empty() && !in_trash(ctx));
}

/// The Computer overview has no selected file to inspect; other views can show
/// facts even before a row is selected.
fn sync_preview(ctx: &Ctx) {
    let Some(window) = ctx.window.upgrade() else {
        return;
    };
    enable(
        &window,
        "preview",
        !ctx.shared
            .state
            .borrow()
            .current
            .as_ref()
            .is_some_and(|location| {
                matches!(
                    location.virtual_dir(),
                    Some(VirtualDir::Computer | VirtualDir::Network | VirtualDir::Applications)
                )
            }),
    );
}

fn sync_inspector(ctx: &Ctx) {
    if !tabs::active(ctx) {
        return;
    }
    if !ctx.preview.expanded.get()
        && (!ctx.preview.widget().is_visible() || !ctx.inspector_split.shows_sidebar())
    {
        return;
    }
    let (Some(window), Some(handle)) = (
        ctx.window.upgrade(),
        ctx.deck.upgrade().map(|d| d.queue.handle()),
    ) else {
        return;
    };
    ctx.preview
        .show_entries(&window, &handle, &ctx.thumbs, &targets(ctx));
}

/// Enable or disable the chooser. Depends on what the one selected row *is* — a
/// folder has no program to take it — which is a third answer than extract's or
/// properties' and so its own function.
fn sync_open_with(ctx: &Ctx) {
    let Some(window) = ctx.window.upgrade() else {
        return;
    };
    enable(
        &window,
        "open-with",
        open_with_target(ctx).is_some() && !in_trash(ctx),
    );
}

/// Enable or disable extract to match the row under the keyboard. The one file
/// command whose answer depends on *what* is selected rather than on how much;
/// properties depends on the count instead — see [`sync_properties`].
fn sync_extract(ctx: &Ctx) {
    let Some(window) = ctx.window.upgrade() else {
        return;
    };
    enable(
        &window,
        "extract",
        extract_target(ctx).is_some() && !in_trash(ctx),
    );
}

/// Enable or disable properties: exactly one row, whatever it is. Every row has
/// a name and a type, so unlike extract the answer never depends on what the row
/// turns out to be — only on there being one and only one of them.
fn sync_properties(ctx: &Ctx) {
    let Some(window) = ctx.window.upgrade() else {
        return;
    };
    enable(&window, "properties", targets(ctx).len() == 1);
}

/// `trash` and `delete` differ by one flag, so they are built by one function.
/// Two near-identical closures would be two places to fix.
fn discard_action(name: &'static str, permanent: bool, ctx: &Ctx) -> Rc<gio::SimpleAction> {
    let action = gio::SimpleAction::new(name, None);
    action.connect_activate({
        let ctx = ctx.clone();
        move |_action, _parameter| {
            let Some(handle) = ctx.deck.upgrade().map(|d| d.queue.handle()) else {
                return;
            };
            let picked = if name == "empty-trash" {
                ctx.shared.state.borrow().shown.clone()
            } else {
                targets(&ctx)
            };
            if picked.is_empty() {
                return;
            }
            if permanent {
                let Some(parent) = ctx.window.upgrade() else {
                    return;
                };
                let dialog = gtk::AlertDialog::builder()
                    .modal(true)
                    .message(crate::trn(
                        "Permanently delete {count} item?",
                        "Permanently delete {count} items?",
                        picked.len(),
                    ))
                    .detail(crate::tr("These items cannot be recovered from Trash."))
                    .buttons([crate::tr("Cancel"), crate::tr("Delete Permanently")])
                    .cancel_button(0)
                    .default_button(0)
                    .build();
                let jobs = ctx.jobs.clone();
                dialog.choose(Some(&parent), None::<&gio::Cancellable>, move |response| {
                    if response == Ok(1) {
                        ops::discard(&handle, &jobs, &picked, true);
                    }
                });
            } else {
                ops::discard(&handle, &ctx.jobs, &picked, false);
            }
        }
    });
    Rc::new(action)
}

/// `copy` and `cut`: remember the selection and say whether a paste should move.
///
/// An empty selection leaves the clipboard alone rather than clearing it. Rows
/// can vanish from under a selection while a folder is being re-read, and losing
/// a carefully built clipboard because one Enter was pressed on a folder would
/// look like the file manager forgot on its own.
fn pickup_action(name: &'static str, transfer: ops::Transfer, ctx: &Ctx) -> Rc<gio::SimpleAction> {
    let action = gio::SimpleAction::new(name, None);
    action.connect_activate({
        let ctx = ctx.clone();
        move |_action, _parameter| {
            let picked = targets(&ctx);
            if picked.is_empty() {
                return;
            }
            if let Some(window) = ctx.window.upgrade() {
                if let Err(error) = clipboard::publish(&window.clipboard(), &picked, transfer) {
                    show_banner(
                        &ctx,
                        &crate::tr("Could not copy files: {error}")
                            .replace("{error}", &error.to_string()),
                    );
                }
            }
            sync_paste(&ctx);
        }
    });
    Rc::new(action)
}

/// Enable or disable paste to match the clipboard. Disabled rather than hidden:
/// the menu is where a user looks for the command that is missing, and a
/// greyed-out row explains itself where an absent one does not.
fn sync_paste(ctx: &Ctx) {
    if !tabs::active(ctx) {
        return;
    }
    let Some(window) = ctx.window.upgrade() else {
        return;
    };
    enable(&window, "paste", can_paste(ctx));
}

/// Whether Paste would have anything to do here: something on the clipboard, and a
/// real folder to put it in. One answer for the action's sensitivity and for
/// whether the context menu offers the row at all.
fn can_paste(ctx: &Ctx) -> bool {
    ctx.writable.get()
        && ctx
            .shared
            .state
            .borrow()
            .current
            .as_ref()
            .is_some_and(Location::is_real)
        && ctx
            .window
            .upgrade()
            .is_some_and(|window| clipboard::available(&window.clipboard()))
}

/// The two commands the context menu needs that nothing else had reason to have.
///
/// `open` is the menu's version of pressing Enter: the other rows are commands
/// that already have an action, and a menu that could not enter a folder would be
/// a menu of edits only. `context-menu` is the keyboard's and the test harness's
/// way of opening the same popover without a pointer to follow.
fn context_actions(ctx: &Ctx) -> Vec<Rc<gio::SimpleAction>> {
    let send = gio::SimpleAction::new("send-bluetooth", None);
    send.connect_activate({
        let ctx = ctx.clone();
        move |_, _| {
            let entries = targets(&ctx);
            let Some(paths) = bluetooth_paths(&entries) else {
                return;
            };
            let mut args = vec![
                std::ffi::OsStr::new("uflinux-settings"),
                std::ffi::OsStr::new("--bluetooth-send"),
            ];
            args.extend(paths.iter().map(|p| p.as_os_str()));
            if let Err(error) = gio::Subprocess::newv(&args, gio::SubprocessFlags::NONE) {
                show_banner(&ctx, &error.to_string());
            }
        }
    });
    let open = gio::SimpleAction::new("open", None);
    open.connect_activate({
        let ctx = ctx.clone();
        move |_action, _parameter| {
            // Exactly one row, which is also what the menu offers Open for.
            let picked = targets(&ctx);
            let [entry] = picked.as_slice() else {
                return;
            };
            activate_entry(&ctx, entry);
        }
    });

    let terminal = gio::SimpleAction::new("terminal", Some(glib::VariantTy::STRING));
    terminal.connect_activate({
        let slot = ctx.slot.downgrade();
        move |_, value| {
            let Some(uri) = value
                .and_then(glib::Variant::str)
                .filter(|s| s.starts_with("file:///"))
            else {
                return;
            };
            let Some(path) = gio::File::for_uri(uri).path() else {
                return;
            };
            let slot = slot.clone();
            glib::spawn_future_local(async move {
                let result = gio::spawn_blocking(move || launch_terminal(&path)).await;
                if let Ok(Err(message)) = result
                    && let Some(ctx) = by_slot(&slot)
                {
                    show_banner(&ctx, &message);
                }
            });
        }
    });
    let menu = gio::SimpleAction::new("context-menu", None);
    menu.connect_activate({
        let ctx = ctx.clone();
        move |_action, _parameter| {
            let Some(window) = ctx.window.upgrade() else {
                return;
            };
            if let Some(focus) = GtkWindowExt::focus(&window)
                && gtk::prelude::WidgetExt::activate_action(&focus, "card.context-menu", None)
                    .is_ok()
            {
                return;
            }
            // No pointer, so the menu points at the focused row instead. The rows
            // are the ones for the folder on screen, which is what a keyboard user
            // standing in a folder means by "the menu here".
            ctx.popup.hide();
            // Two popovers over one row answer one question, so the preview steps
            // aside rather than competing for the same corner of the screen.
            open_context(&ctx, &window, &targets(&ctx), true, None);
        }
    });

    // Space toggles the inspector. A multi-selection gets a count, while one
    // selected file gets its preview and facts.
    let preview = gio::SimpleAction::new("preview", None);
    preview.connect_activate({
        let ctx = ctx.clone();
        move |_action, _parameter| {
            if let Some(window) = ctx.window.upgrade()
                && gtk::prelude::GtkWindowExt::focus(&window)
                    .is_some_and(|focus| focus.is::<gtk::Editable>())
            {
                return;
            }
            let visible = !ctx.inspector_split.shows_sidebar();
            ctx.preview.widget().set_visible(visible);
            ctx.inspector_split.set_show_sidebar(visible);
            // Both panes overlaid means the two of them would cover the folder
            // between them, so opening the inspector closes the sidebar — the
            // same trade the old code made by testing whether both children were
            // sitting in an overlay.
            if visible && ctx.inspector_split.is_collapsed() && ctx.sidebar_split.is_collapsed() {
                ctx.sidebar_split.set_show_sidebar(false);
            }
            ctx.preview.manual.set(Some(visible));
            if visible {
                sync_inspector(&ctx);
            } else if let Some(window) = ctx.window.upgrade() {
                ctx.preview.clear(&window);
            }
        }
    });

    // F9 and both sidebar buttons. The split, not the panel, owns the sidebar's
    // visibility: below the collapse threshold the pane is an overlay, and
    // hiding the widget would leave the split still reporting a shown sidebar.
    let sidebar = gio::SimpleAction::new("sidebar", None);
    sidebar.connect_activate({
        let split = ctx.sidebar_split.clone();
        move |_, _| split.set_show_sidebar(!split.shows_sidebar())
    });
    let document = gio::SimpleAction::new("new-document", Some(glib::VariantTy::STRING));
    document.connect_activate({
        let ctx = ctx.clone();
        move |_, value| {
            let Some(uri) = value.and_then(glib::Variant::str) else {
                return;
            };
            let Some(source) = gio::File::for_uri(uri).path() else {
                return;
            };
            let Some(folder) =
                target_folder(&ctx).and_then(|location| location.as_path().map(Path::to_path_buf))
            else {
                return;
            };
            if let Some((_, handle)) = sink_for(&ctx) {
                create::document(&handle, &ctx.jobs, source, folder);
            }
        }
    });

    let compress = gio::SimpleAction::new("compress", Some(glib::VariantTy::STRING));
    compress.connect_activate({
        let ctx = ctx.clone();
        move |_, value| {
            let Some(format) = value
                .and_then(glib::Variant::str)
                .and_then(create::format_for)
            else {
                return;
            };
            let picked = targets(&ctx);
            if !in_trash(&ctx)
                && let Some(folder) = create::source_folder(&picked)
                && let Some((window, handle)) = sink_for(&ctx)
            {
                if format.extension == ".rar" && glib::find_program_in_path("rar").is_none() {
                    show_banner(
                        &ctx,
                        &crate::tr("The rar command is required to create RAR archives."),
                    );
                    return;
                }
                create::ask_archive(
                    &window,
                    &handle,
                    Rc::clone(&ctx.jobs),
                    folder,
                    picked,
                    format,
                );
            }
        }
    });
    vec![
        Rc::new(send),
        Rc::new(terminal),
        Rc::new(open),
        Rc::new(menu),
        Rc::new(preview),
        Rc::new(ctx.preview.automatic.clone()),
        Rc::new(sidebar),
        Rc::new(document),
        Rc::new(compress),
    ]
}

fn launch_terminal(path: &Path) -> Result<(), String> {
    if !path.is_absolute() || !path.is_dir() {
        return Err(crate::tr("This folder is unavailable."));
    }
    let args: [&std::ffi::OsStr; 4] = [
        "ptyxis".as_ref(),
        "--new-window".as_ref(),
        "--working-directory".as_ref(),
        path.as_os_str(),
    ];
    gio::Subprocess::newv(&args, gio::SubprocessFlags::NONE)
        .map(|_| ())
        .map_err(|e| format!("{} {e}", crate::tr("Could not open Terminal.")))
}

fn bluetooth_paths(entries: &[Entry]) -> Option<Vec<&Path>> {
    if entries.is_empty() || entries.len() > 64 {
        return None;
    }
    entries
        .iter()
        .map(|entry| {
            if entry.kind != ufm_core::EntryKind::File || entry.flags.contains(EntryFlags::SYMLINK)
            {
                return None;
            }
            let path = entry.location.as_path()?;
            path.to_str()?;
            Some(path)
        })
        .collect()
}

fn show_context_menu(ctx: &Ctx, widget: &gtk::Widget, target: popup::Target, x: f64, y: f64) {
    let Some(window) = ctx.window.upgrade() else {
        return;
    };
    let picked = target.position().map_or_else(Vec::new, |_| targets(ctx));
    open_context(
        ctx,
        &window,
        &picked,
        target.in_current(),
        Some((widget, x, y)),
    );
}

fn prepare_folder_menu(ctx: &Ctx, location: &Location) {
    ctx.writable.set(false);
    if let Some(old) = ctx.writable_query.take() {
        old.cancel();
    }
    let Location::File { path } = location else {
        return;
    };
    if ctx
        .shared
        .state
        .borrow()
        .runner
        .table()
        .iter()
        .any(|record| record.share.read_only() && path.starts_with(&record.mountpoint))
    {
        return;
    }
    if let Some(deck) = ctx.deck.upgrade() {
        deck.templates
            .prepare(ctx.shared.prefs.borrow().show_hidden);
    }
    let cancel = gio::Cancellable::new();
    ctx.writable_query.replace(Some(cancel.clone()));
    let slot = ctx.slot.downgrade();
    let token = cancel.clone();
    gio::File::for_path(path).query_info_async(
        "access::can-write",
        gio::FileQueryInfoFlags::NONE,
        glib::Priority::DEFAULT,
        Some(&cancel),
        move |result| {
            if !token.is_cancelled()
                && let Some(ctx) = by_slot(&slot)
            {
                ctx.writable
                    .set(result.is_ok_and(|info| info.boolean("access::can-write")));
                sync_ops(&ctx);
                sync_paste(&ctx);
            }
        },
    );
}

fn bluetooth_menu(model: &gio::Menu, picked: &[Entry]) {
    if bluetooth_paths(picked).is_some()
        && Path::new("/etc/uflinux/bluetooth-enabled").exists()
        && std::env::var("UFLINUX_RDS_SESSION").as_deref() != Ok("1")
        && std::fs::read_dir("/sys/class/bluetooth")
            .into_iter()
            .flatten()
            .flatten()
            .any(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .strip_prefix("hci")
                    .is_some_and(|id| id.parse::<u32>().is_ok())
            })
    {
        let section = gio::Menu::new();
        section.append_item(&popup::menu_item(
            mark("Send via Bluetooth…"),
            "win.send-bluetooth",
            "bluetooth-symbolic",
        ));
        model.append_section(None, &section);
    }
}

fn open_context(
    ctx: &Ctx,
    window: &gtk::ApplicationWindow,
    picked: &[Entry],
    in_current: bool,
    spot: Option<(&gtk::Widget, f64, f64)>,
) {
    let scope = popup::Scope {
        in_current,
        extracting: extract_target(ctx).is_some(),
        openable: open_with_target(ctx).is_some(),
        pastable: can_paste(ctx),
        starred: all_starred(picked),
        bookmarked: current_bookmarked(ctx),
    };
    let model = popup::compact(
        picked,
        scope,
        in_trash(ctx),
        create::source_folder(picked).is_some(),
    );
    if !in_trash(ctx) {
        links::menu(
            &model,
            picked,
            in_current && ctx.writable.get() && target_folder(ctx).is_some(),
            in_current && can_paste(ctx),
        );
    }
    if !in_trash(ctx) {
        bluetooth_menu(&model, picked);
    }
    if picked.is_empty() && !in_trash(ctx) {
        let folder = if columns_on(ctx) {
            ctx.columns.active_location()
        } else {
            target_folder(ctx)
        };
        if let Some(row) = folder.as_ref().and_then(popup::terminal_row) {
            let section = gio::Menu::new();
            section.append_item(&row.item());
            model.append_section(None, &section);
        }
    }
    if picked.is_empty()
        && in_current
        && ctx.writable.get()
        && let Some(deck) = ctx.deck.upgrade()
        && let Some(menu) = deck.templates.snapshot()
    {
        let section = gio::Menu::new();
        section.append_item(&popup::submenu(
            "New Document",
            &menu,
            "document-new-symbolic",
        ));
        model.append_section(None, &section);
    }
    ctx.popup.show_model(window, &model, spot);
}

/// The keyboard. Set on the application rather than the window, so a shortcut
/// works in every window the session opens.
fn install_accels(app: &gtk::Application) {
    app.set_accels_for_action(
        "win.zoom-in",
        &["<Ctrl>plus", "<Ctrl>equal", "<Ctrl>KP_Add"],
    );
    app.set_accels_for_action("win.zoom-out", &["<Ctrl>minus", "<Ctrl>KP_Subtract"]);
    app.set_accels_for_action("win.zoom-reset", &["<Ctrl>0", "<Ctrl>KP_0"]);
    app.set_accels_for_action("win.back", &["<Alt>Left"]);
    app.set_accels_for_action("win.forward", &["<Alt>Right"]);
    app.set_accels_for_action("win.up", &["<Alt>Up"]);
    app.set_accels_for_action("win.refresh", &["F5"]);
    // `<Ctrl>W`, the chord people reach for to get rid of the window in front of
    // them. Deliberately no `<Ctrl>Q`: this program has no quit command, and it
    // ends when its last window does — a chord that looked like it would close
    // every window would be a claim about the others that nothing here keeps.
    app.set_accels_for_action("win.close", &["<Ctrl>W"]);
    app.set_accels_for_action("win.hidden", &["<Ctrl>H"]);
    app.set_accels_for_action("win.sidebar", &["F9"]);
    app.set_accels_for_action("win.location", &["<Ctrl>L"]);
    app.set_accels_for_action("win.search", &["<Ctrl>F"]);
    app.set_accels_for_action("win.find", &["<Ctrl><Shift>F"]);
    app.set_accels_for_action("win.star", &["<Ctrl><Shift>S"]);
    // The bookmark. `<Ctrl>D` is what the browsers and the GNOME files use for it,
    // and unlike the star there is a tradition to follow rather than invent. In an
    // entry the key deletes forward, which the entry's own controller keeps — the
    // same arrangement that lets <kbd>Ctrl</kbd>V paste a file without pasting into
    // a name being renamed.
    app.set_accels_for_action("win.bookmark", &["<Ctrl>D"]);
    // `<Ctrl>F` is the filter, which is the one a user reaching for search in a
    // folder wants. The index is the wider thing, so it gets the wider chord.

    app.set_accels_for_action("win.new-window", &["<Ctrl>N"]);
    // `<Ctrl>K` rather than `<Ctrl>L`: the location bar took that one, and a
    // keyboard shortcut for connecting is the difference between trying a share
    // and giving up on it.
    app.set_accels_for_action("win.connect", &["<Ctrl>K"]);
    // The file operations. `Delete` goes to the trash and `<Shift>Delete` skips
    // it, which is the one pair worth the modifier: the difference between the
    // two is whether a mistake can be undone, and the rarer of the two should be
    // the one that costs a chord. `<Ctrl>C`/`<Ctrl>X`/`<Ctrl>V` are the usual
    // three; a focused text entry keeps its own copy and paste, because an entry
    // binds those keys on its own controller and handles the event before the
    // window's accelerator does — which is what makes renaming a file without
    // accidentally pasting into the middle of a name possible.
    app.set_accels_for_action("win.new-folder", &["<Ctrl><Shift>N"]);
    app.set_accels_for_action("win.rename", &["F2"]);
    app.set_accels_for_action("win.trash", &["Delete"]);
    app.set_accels_for_action("win.delete", &["<Shift>Delete"]);
    app.set_accels_for_action("win.copy", &["<Ctrl>C"]);
    app.set_accels_for_action("win.cut", &["<Ctrl>X"]);
    app.set_accels_for_action("win.paste", &["<Ctrl>V"]);
    // The usual chord, and one deep. `<Ctrl>Z` reaches an entry too, where it
    // undoes typing — but an entry binds the key on its own controller and handles
    // the event before the window's accelerator sees it, the same way it keeps
    // `<Ctrl>V` from pasting a file into the middle of a name being renamed.
    app.set_accels_for_action("win.undo", &["<Ctrl>Z"]);
    // `<Ctrl>E` is free here: the trash is on `Delete`, where GNOME keeps it in
    // the keyboard rather than on a chord, so the letter most people expect for
    // extract is not spoken for.
    app.set_accels_for_action("win.extract", &["<Ctrl>E"]);
    // `<Alt>Return` is the GNOME chord for properties and is bound nowhere else:
    // plain `Return` activates a row, which is the one thing a file manager can
    // never give up.
    app.set_accels_for_action("win.properties", &["<Alt>Return"]);
    // The Menu key, and the chord for keyboards without one. Both go to the same
    // action the pointer uses, so the keyboard gets the same menu rather than a
    // shorter list chosen because it was cheaper to build.
    app.set_accels_for_action("win.context-menu", &["Menu", "<Shift>F10"]);
    // The preview. The rows answer `Return` and the arrows, and Space is what
    // every other file manager uses for this, so the chord costs nothing and
    // buys the feature its name.
    app.set_accels_for_action("win.preview", &["space"]);
    for mode in [ViewMode::Grid, ViewMode::List, ViewMode::Columns] {
        app.set_accels_for_action(
            &format!("win.mode::{}", mode_name(mode)),
            &[mode.accelerator()],
        );
    }
}

// Mount state is shared by the process. Use one timer regardless of how
// many windows or tabs are open, and never tie it to the first tab's lifetime.
fn watch_mounts() {
    if MOUNT_WATCH.replace(true) {
        return;
    }
    let mut last_sweep = std::time::Instant::now();
    glib::timeout_add_seconds_local(2, move || {
        let first = OPEN.with_borrow(|windows| windows.first().map(|w| w.ctx.clone()));
        let Some(ctx) = first else {
            MOUNT_WATCH.set(false);
            return glib::ControlFlow::Break;
        };
        check_mounts(&ctx);
        if last_sweep.elapsed() >= SWEEP_INTERVAL && !SWEEPING.replace(true) {
            last_sweep = std::time::Instant::now();
            glib::spawn_future_local(async {
                let result =
                    gio::spawn_blocking(|| Runner::open(Layout::system()).auto_unmount()).await;
                SWEEPING.set(false);
                if let Ok(Ok(sweep)) = result
                    && !sweep.removed().is_empty()
                {
                    for ctx in living() {
                        for item in sweep.removed() {
                            ctx.shared.readers.invalidate_around(&item.path);
                        }
                    }
                    tell_windows_about_mounts();
                }
            });
        }
        glib::ControlFlow::Continue
    });
}

/// The path shown in place of a title: ellipsised in the middle, so a long path
/// still shows the folder the user is in.
pub(super) fn address_text(location: &Location) -> String {
    match location {
        Location::File { path } if path.to_str().is_some_and(|text| text.trim() == text) => {
            path.to_string_lossy().into_owned()
        }
        _ => location.to_string(),
    }
}

fn set_address(ctx: &Ctx, location: &Location) {
    ctx.address.set_text(&address_text(location));
    ctx.address.remove_css_class("error");
    ctx.address.set_tooltip_text(None);
    let Some(crumbs) = ctx.title.child_by_name("crumbs").and_downcast::<gtk::Box>() else {
        return;
    };
    let slot = ctx.slot.downgrade();
    breadcrumbs(&crumbs, location, move |loc| {
        if let Some(c) = by_slot(&slot) {
            navigate(&c, loc, true)
        }
    });
    ctx.title.set_visible_child_name("crumbs");
}

pub(super) fn breadcrumbs(crumbs: &gtk::Box, location: &Location, go: impl Fn(Location) + 'static) {
    let go = Rc::new(go);
    while let Some(child) = crumbs.first_child() {
        crumbs.remove(&child);
    }
    let mut path = vec![location.clone()];
    while path.len() < 128
        && let Some(parent) = path.last().and_then(Location::parent)
    {
        if path.contains(&parent)
            || path.last().and_then(Location::as_path) == Some(paths::home().as_path())
        {
            break;
        }
        path.push(parent);
    }
    if path.len() > 3 {
        let older = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let popup = gtk::Popover::new();
        let scroll = gtk::ScrolledWindow::builder()
            .child(&older)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_height(true)
            .max_content_height(320)
            .build();
        popup.set_child(Some(&scroll));
        for ancestor in path.drain(2..).rev() {
            let item = gtk::Button::with_label(&ancestor.display());
            item.add_css_class("flat");
            if let Some(label) = item.child().and_downcast::<gtk::Label>() {
                label.set_xalign(0.);
                label.set_max_width_chars(38);
                label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            }
            let go = go.clone();
            let pop = popup.downgrade();
            item.connect_clicked(move |_| {
                if let Some(pop) = pop.upgrade() {
                    pop.popdown();
                }
                go(ancestor.clone());
            });
            older.append(&item);
        }
        let overflow = gtk::MenuButton::builder()
            .icon_name("view-more-horizontal-symbolic")
            .tooltip_text(crate::tr("Parent folders"))
            .popover(&popup)
            .build();
        overflow.add_css_class("flat");
        crumbs.append(&overflow);
        crumbs.append(&gtk::Image::from_icon_name("go-next-symbolic"));
    }
    for (i, loc) in path.into_iter().enumerate().rev() {
        let full = loc.display();
        let short = full.rsplit('/').find(|s| !s.is_empty()).unwrap_or(&full);
        let label = gtk::Label::new(Some(if short == "~" { "Home" } else { short }));
        label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        label.set_max_width_chars(if i == 0 { 24 } else { 12 });
        let btn = gtk::Button::new();
        btn.set_child(Some(&label));
        btn.set_tooltip_text(Some(&full));
        btn.add_css_class("flat");
        super::dnd::place(&btn, loc.clone());
        if i == 0 {
            label.add_css_class("heading");
            btn.set_action_name(Some("win.location"));
            btn.set_hexpand(true);
            label.set_xalign(0.);
        } else {
            label.add_css_class("dim-label");
            let go = go.clone();
            btn.connect_clicked(move |_| go(loc.clone()));
        }
        crumbs.append(&btn);
        if i != 0 {
            crumbs.append(&gtk::Image::from_icon_name("go-next-symbolic"));
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HeaderTint {
    Archive,
    Remote,
}

fn tint_header(ctx: &Ctx, location: &Location, remote: Option<bool>) {
    let tint = if matches!(location, Location::Archive { .. }) {
        Some(HeaderTint::Archive)
    } else if location
        .as_path()
        .is_some_and(|path| remote.unwrap_or_else(|| ufm_vfs::fsinfo::is_remote_mount(path)))
    {
        Some(HeaderTint::Remote)
    } else {
        None
    };
    ctx.header_tint.set(tint);
    if let Some(deck) = ctx.deck.upgrade()
        && tabs::active(ctx)
    {
        deck.update_header_tint(ctx);
    }
}

/// The error strip. A banner rather than a dialog because a failed folder is
/// normal: a disconnected share, a container another program is writing.
///
/// `AdwBanner` rather than a hand-built box: the reveal animation, the warning
/// icon, the ellipsised single-line message, the "Dismiss message" close button
/// and the wiring of an `Actionable` button are all things this widget already
/// gets right, and the `.ufm-banner` CSS class existed only to rebuild them.
fn banner_bar() -> adw::Banner {
    let banner = adw::Banner::new("");
    banner.set_revealed(false);
    banner.set_button_label(Some(&crate::tr("Dismiss")));
    banner.connect_button_clicked(|banner| banner.set_revealed(false));
    banner
}

/// The status bar: the view's own item count, the only number that can agree
/// with what the user sees selected.
///
/// The sidebar toggle lives here below 700px. It is not in the header any more —
/// the menu holds it, where it does not compete with the address for width — but
/// a menu four taps deep is a poor way to get a pane back, so the narrow window
/// that most needs the toggle is also the one that gets it closest to hand.
fn status_bar(ctx: &Ctx, view: &View) -> gtk::Box {
    let box_ = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    box_.set_margin_start(6);
    box_.set_margin_end(6);
    let status = view.status_label();
    status.set_hexpand(true);
    status.set_xalign(0.0);
    box_.append(&status);
    let more = ctx.find.more_button();
    box_.append(more);
    more.set_visible(true);
    let (_, button_height, _, _) = more.measure(gtk::Orientation::Vertical, -1);
    more.set_visible(false);
    box_.set_size_request(-1, button_height.min(28));
    let search_status = ctx.find.status_label();
    search_status.set_hexpand(true);
    search_status.set_xalign(0.0);
    search_status.set_visible(false);
    box_.insert_child_after(search_status, Some(&status));
    search_status.connect_label_notify(move |label| {
        let searching = !label.label().is_empty();
        label.set_visible(searching);
        status.set_visible(!searching);
    });
    box_
}

#[cfg(test)]
mod tests {
    use super::*;
    use ufm_core::{EntryFlags, EntryKind};
    use ufm_mount::monitor::MountState;

    fn location(name: &str) -> Location {
        Location::file(format!("/home/u/{name}"))
    }

    fn entry(name: &str) -> Entry {
        Entry {
            location: Location::file(format!("/tmp/{name}")),
            name: name.to_string(),
            kind: EntryKind::File,
            flags: EntryFlags::WRITABLE,
            size: 4,
            allocated: Some(4096),
            modified: None,
            accessed: None,
            created: None,
            mode: Some(0o644),
            uid: None,
            gid: None,
            mime: None,
            child_count: None,
            icon_key: "text/plain".to_string(),
        }
    }

    #[test]
    fn launcher_artwork_is_separate_from_permission_to_run() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Sample.desktop");
        std::fs::write(
            &path,
            "[Desktop Entry]\nType=Application\nName=Sample\nExec=/bin/true\nIcon=sample-art\n",
        )
        .unwrap();
        let mut file = entry("Sample.desktop");
        file.location = Location::file(&path);
        links::describe(&mut file);
        assert!(file.flags.contains(EntryFlags::APPLICATION));
        assert_eq!(file.icon_key, "sample-art");
        assert!(
            !file
                .flags
                .intersects(EntryFlags::SHORTCUT | EntryFlags::SYMLINK)
        );
        let link = dir.path().join("alias.desktop");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(ufm_links::application_link(&link).is_none());
    }

    #[test]
    fn sidebar_default_fits_content_and_obeys_display_bounds() {
        assert_eq!(initial_height(550, 46, 1040), 680);
        assert_eq!(initial_height(784, 46, 1040), 830);
        assert_eq!(initial_height(784, 46, 680), 680);
        assert_eq!(initial_height(784, 46, 560), 560);
    }

    #[test]
    fn applications_is_a_read_only_page_with_its_own_selection() {
        super::super::tk::ui(|| {
            with_navigation_window(|ctx, _| {
                let loc = Location::parse("applications://").unwrap();
                assert_eq!(loc.to_string(), "applications://");
                assert_eq!(Place::Applications.location(), loc);
                navigate(ctx, loc, true);
                assert_eq!(
                    ctx.modes.visible_child_name().as_deref(),
                    Some("applications")
                );
                assert!(targets(ctx).is_empty() && target_folder(ctx).is_none());
                let window = ctx.window.upgrade().unwrap();
                for name in [
                    "cut",
                    "copy",
                    "delete",
                    "trash",
                    "rename",
                    "new-folder",
                    "drop-files",
                ] {
                    assert!(!window.lookup_action(name).unwrap().is_enabled(), "{name}");
                }
            })
        });
    }

    #[test]
    fn hidden_filter_does_not_replace_collection_status() {
        super::super::tk::ui(|| {
            with_navigation_window(|ctx, view| {
                navigate(ctx, Location::computer(), true);
                let before = view.status_label().text();
                let filter = ctx.search.borrow().as_ref().unwrap().clone();
                assert!(!filter.get_visible());
                filter.emit_by_name::<()>("search-changed", &[]);
                assert_eq!(view.status_label().text(), before);
                filter.set_visible(true);
                filter.set_text("query");
                filter.emit_by_name::<()>("search-changed", &[]);
                let window = ctx.window.upgrade().unwrap();
                gio::prelude::ActionGroupExt::activate_action(&window, "location", None);
                assert!(!filter.get_visible());
                assert!(ctx.shared.state.borrow().query.is_empty());
            })
        });
    }

    fn with_navigation_window(body: impl FnOnce(&Ctx, &View)) {
        let _env = env();
        let _config = ConfigDir::new();
        let _mount = MountRoot::new();
        static NEXT_APP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let id = NEXT_APP.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let app = gtk::Application::new(
            Some(&format!("org.uflinux.NavigationTest.t{id}")),
            gio::ApplicationFlags::NON_UNIQUE,
        );
        app.register(None::<&gio::Cancellable>)
            .expect("register test application");
        open(&app, &["computer://".into()]);
        let ctx = OPEN.with(|windows| windows.borrow().last().expect("test window").ctx.clone());
        // These synchronous navigation tests do not run the main loop
        // that normally presents the window after device discovery.
        ctx.window.upgrade().expect("test window").present();
        let view = ctx.view.upgrade().expect("test view");
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| body(&ctx, &view)));
        if let Some(cancel) = ctx.shared.state.borrow_mut().cancel.take() {
            cancel.cancel();
        }
        ctx.window.upgrade().expect("test window").close();
        if let Err(error) = result {
            std::panic::resume_unwind(error);
        }
    }

    #[test]
    fn admin_header_follows_focus_and_reopened_tabs_are_unprivileged() {
        super::super::tk::ui(|| {
            with_navigation_window(|ctx, _| {
                let deck = ctx.deck.upgrade().unwrap();
                let window = ctx.window.upgrade().unwrap();
                let run = |action| {
                    gtk::prelude::WidgetExt::activate_action(&window, action, None).unwrap()
                };
                admin::attach(ctx, admin::fixture());
                assert!(deck.toolbar.has_css_class("ufm-admin-header"));
                assert!(window.lookup_action("new-folder").is_none());
                run("win.new-tab");
                assert!(!deck.toolbar.has_css_class("ufm-admin-header"));
                run("win.split");
                run("win.focus-other");
                assert!(tabs::active(ctx) && deck.toolbar.has_css_class("ufm-admin-header"));
                run("win.admin");
                assert!(ctx.admin.borrow().is_none() && ctx.normal.is_visible());
                assert!(!deck.toolbar.has_css_class("ufm-admin-header"));
                admin::attach(ctx, admin::fixture());
                run("win.close");
                assert!(ctx.admin.borrow().is_none());
                run("win.restore-tab");
                assert!(deck.active().unwrap().admin.borrow().is_none());
            })
        });
    }

    #[test]
    fn tabs_retain_pair_history_and_focus() {
        super::super::tk::ui(|| {
            with_navigation_window(|ctx, _| {
                let deck = ctx.deck.upgrade().unwrap();
                let window = ctx.window.upgrade().unwrap();
                let run = |action| {
                    gtk::prelude::WidgetExt::activate_action(&window, action, None).unwrap()
                };
                run("win.new-tab");
                let second = deck.active().unwrap();
                assert_ne!(ctx.slot, second.slot);
                navigate(&second, Location::parse("network://").unwrap(), true);
                run("win.split");
                assert!(deck.visible(ctx) && deck.visible(&second));
                run("win.focus-other");
                assert!(tabs::active(ctx));
                run("win.new-tab");
                assert_eq!(deck.tabs.n_pages(), 3);
                assert!(!deck.visible(ctx) && !deck.visible(&second));
                run("win.previous-tab");
                assert!(deck.visible(ctx) && deck.visible(&second));
                run("win.close");
                assert_eq!(deck.tabs.n_pages(), 2);
                assert!(deck.other(ctx).is_none());
                run("win.restore-tab");
                assert_eq!(deck.tabs.n_pages(), 3);
                assert_eq!(
                    deck.active().unwrap().shared.state.borrow().current,
                    Some(Location::parse("network://").unwrap())
                );
                run("win.back");
                assert_eq!(
                    deck.active().unwrap().shared.state.borrow().current,
                    Some(Location::computer())
                );
            })
        });
    }

    #[test]
    fn transferring_a_paired_tab_preserves_its_location_and_history() {
        super::super::tk::ui(|| {
            with_navigation_window(|ctx, _| {
                let source = ctx.deck.upgrade().unwrap();
                let window = ctx.window.upgrade().unwrap();
                gtk::prelude::WidgetExt::activate_action(&window, "win.new-tab", None).unwrap();
                let tab = source.active().unwrap();
                navigate(&tab, Location::parse("network://").unwrap(), true);
                gtk::prelude::WidgetExt::activate_action(&window, "win.split", None).unwrap();
                open(&window.application().unwrap(), &[]);
                let dest = OPEN.with(|o| o.borrow().last().unwrap()._deck.clone());
                let page = source.tabs.selected_page().unwrap();
                source.tabs.transfer_page(&page, &dest.tabs, 0);
                dest.tabs.set_selected_page(&page);
                let target = dest.window.upgrade().unwrap();
                let moved = dest
                    .active()
                    .map(|c| c.shared.state.borrow().current.clone());
                gtk::prelude::WidgetExt::activate_action(&target, "win.back", None).unwrap();
                let back = dest
                    .active()
                    .map(|c| c.shared.state.borrow().current.clone());
                target.close();
                assert!(source.other(ctx).is_none());
                assert_eq!(moved, Some(Some(Location::parse("network://").unwrap())));
                assert_eq!(back, Some(Some(Location::computer())));
            });
        });
    }

    #[test]
    fn navigation_restores_destination_presentations_preferences_and_history() {
        super::super::tk::ui(|| {
            with_navigation_window(|ctx, view| {
                let temp = tempfile::tempdir().unwrap();
                let folder = Location::file(temp.path());
                let key = SortKey {
                    descending: true,
                    ..SortKey::default()
                };
                gtk::prelude::WidgetExt::activate_action(
                    &ctx.window.upgrade().unwrap(),
                    "win.mode",
                    Some(&"columns".to_variant()),
                )
                .unwrap();
                ctx.shared.prefs.borrow_mut().set_sort_for(&folder, key);
                navigate(ctx, folder.clone(), true);
                assert!(columns_on(ctx));
                assert_eq!(view.mode(), ViewMode::Columns);
                assert_eq!(view.sort_key(), key);
                assert_eq!(ctx.columns.pane_locations().last(), Some(&folder));
                let window = ctx.window.upgrade().unwrap();
                assert_eq!(
                    window
                        .lookup_action("mode")
                        .unwrap()
                        .state()
                        .unwrap()
                        .get::<String>()
                        .as_deref(),
                    Some("columns")
                );
                gtk::prelude::WidgetExt::activate_action(&window, "win.back", None).unwrap();
                assert_eq!(ctx.modes.visible_child_name().as_deref(), Some("computer"));
                assert!(ctx.columns.pane_locations().is_empty());
                assert!(!ctx.shared.reading.get());
                gtk::prelude::WidgetExt::activate_action(&window, "win.forward", None).unwrap();
                assert!(columns_on(ctx));
                navigate(ctx, Location::parse("network://").unwrap(), true);
                assert_eq!(ctx.modes.visible_child_name().as_deref(), Some("network"));
                navigate(ctx, folder.clone(), true);
                assert!(columns_on(ctx));
                navigate(ctx, Location::parse("recent://").unwrap(), true);
                assert_eq!(view.mode(), ViewMode::List);
                assert_eq!(ctx.modes.visible_child_name().as_deref(), Some("view"));
                assert!(!ctx.shared.reading.get());
                navigate(ctx, folder.clone(), true);
                assert!(columns_on(ctx));
                let list_path = temp.path().join("list");
                std::fs::create_dir(&list_path).unwrap();
                let list_folder = Location::file(list_path);
                navigate(ctx, list_folder, true);
                // The mode belongs to the window, not the folder: a folder that
                // has never been given one still shows the window's own.
                assert_eq!(view.mode(), ViewMode::Columns);
                assert!(columns_on(ctx));
                go_up(ctx);
                assert_eq!(ctx.shared.state.borrow().current.as_ref(), Some(&folder));
                assert!(columns_on(ctx));
            })
        });
    }

    #[test]
    fn zoom_and_extension_actions_track_the_active_tab() {
        super::super::tk::ui(|| {
            with_navigation_window(|ctx, _| {
                let window = ctx.window.upgrade().unwrap();
                let original = ctx.shared.prefs.borrow().clone();
                for mode in ["grid", "list", "columns"] {
                    gtk::prelude::WidgetExt::activate_action(
                        &window,
                        "win.mode",
                        Some(&mode.to_variant()),
                    )
                    .unwrap();
                    for command in ["win.zoom-reset", "win.zoom-in"] {
                        gtk::prelude::WidgetExt::activate_action(&window, command, None).unwrap();
                    }
                    assert_eq!(
                        zoom::pixels(&ctx.shared.prefs.borrow(), ctx.mode.get()),
                        match mode {
                            "grid" => 80,
                            "list" => 20,
                            _ => 24,
                        }
                    );
                }
                gtk::prelude::WidgetExt::activate_action(&window, "win.extensions", None).unwrap();
                assert_ne!(
                    ctx.shared.prefs.borrow().show_extensions,
                    original.show_extensions
                );
                gtk::prelude::WidgetExt::activate_action(&window, "win.extensions", None).unwrap();
                edit_prefs(&ctx.shared, |p| p.zoom_steps = original.zoom_steps);
            });
        });
    }

    #[test]
    fn mode_changes_are_private_to_the_window() {
        super::super::tk::ui(|| {
            with_navigation_window(|ctx, _| {
                let window = ctx.window.upgrade().unwrap();
                let app = window.application().unwrap();
                gtk::prelude::WidgetExt::activate_action(
                    &window,
                    "win.mode",
                    Some(&"columns".to_variant()),
                )
                .unwrap();
                open(&app, &["computer://".into()]);
                let other = OPEN.with(|windows| windows.borrow().last().unwrap().ctx.clone());
                assert_eq!(ctx.mode.get(), ViewMode::Columns);
                assert_eq!(other.mode.get(), ViewMode::Grid);
                other.window.upgrade().unwrap().close();
                open(&app, &["computer://".into()]);
                let reopened = OPEN.with(|windows| windows.borrow().last().unwrap().ctx.clone());
                assert_eq!(reopened.mode.get(), ViewMode::Grid);
                reopened.window.upgrade().unwrap().close();
            })
        });
    }

    #[test]
    fn a_search_takes_the_address_slot_and_the_address_gives_it_back() {
        super::super::tk::ui(|| {
            with_navigation_window(|ctx, _| {
                let window = ctx.window.upgrade().unwrap();
                assert_eq!(ctx.title.visible_child_name().as_deref(), Some("crumbs"));
                for (action, page) in [("win.search", "filter"), ("win.find", "find")] {
                    gtk::prelude::WidgetExt::activate_action(&window, action, None).unwrap();
                    assert_eq!(
                        ctx.title.visible_child_name().as_deref(),
                        Some(page),
                        "{action} did not take the address's slot"
                    );
                    gtk::prelude::WidgetExt::activate_action(&window, "win.location", None)
                        .unwrap();
                    assert_eq!(
                        ctx.title.visible_child_name().as_deref(),
                        Some("address"),
                        "{action} left the search in the header"
                    );
                    assert_eq!(ctx.address.text(), "computer://");
                }
            })
        });
    }

    #[test]
    fn stale_reads_cannot_replace_a_later_visit_to_the_same_folder() {
        super::super::tk::ui(|| {
            with_navigation_window(|ctx, _view| {
                let temp = tempfile::tempdir().unwrap();
                let folder = Location::file(temp.path());
                navigate(ctx, folder.clone(), true);
                let old = ctx.shared.state.borrow().read.unwrap();
                navigate(ctx, Location::computer(), true);
                navigate(ctx, folder.clone(), true);
                let current = ctx.shared.state.borrow().read.unwrap();
                apply(
                    ctx,
                    Event::Batch {
                        read: old,
                        location: folder.clone(),
                        entries: vec![entry("stale")],
                    },
                );
                apply(
                    ctx,
                    Event::Failed {
                        read: old,
                        location: folder.clone(),
                        message: "stale failure".into(),
                    },
                );
                apply(
                    ctx,
                    Event::Finished {
                        read: old,
                        location: folder.clone(),
                        entries: vec![entry("stale")],
                        hints: None,
                    },
                );
                assert!(ctx.shared.state.borrow().shown.is_empty());
                assert!(!ctx.banner.is_revealed());
                assert_eq!(ctx.shared.state.borrow().read, Some(current));
                apply(
                    ctx,
                    Event::Finished {
                        read: current,
                        location: folder,
                        entries: vec![entry("current")],
                        hints: None,
                    },
                );
                assert_eq!(ctx.shared.state.borrow().shown[0].name, "current");
                assert!(!ctx.shared.reading.get());
            })
        });
    }

    #[test]
    fn dismissing_search_populates_the_restored_column_leaf() {
        super::super::tk::ui(|| {
            with_navigation_window(|ctx, _view| {
                let temp = tempfile::tempdir().unwrap();
                let folder = Location::file(temp.path());
                gtk::prelude::WidgetExt::activate_action(
                    &ctx.window.upgrade().unwrap(),
                    "win.mode",
                    Some(&"columns".to_variant()),
                )
                .unwrap();
                navigate(ctx, folder.clone(), true);
                let read = ctx.shared.state.borrow().read.unwrap();
                ctx.find.show();
                found(
                    ctx,
                    Found {
                        entries: vec![entry("result")],
                        total: 1,
                        status: "1 match".into(),
                    },
                );
                apply(
                    ctx,
                    Event::Finished {
                        read,
                        location: folder.clone(),
                        entries: vec![entry("kept")],
                        hints: None,
                    },
                );
                assert!(!ctx.shared.reading.get());
                ctx.find.clear();
                assert!(columns_on(ctx));
                assert_eq!(
                    ctx.columns.pane_len(ctx.columns.pane_locations().len() - 1),
                    1
                );
                assert_eq!(ctx.shared.state.borrow().shown[0].name, "kept");
            })
        });
    }

    #[test]
    fn address_field_navigates_archive_paths_and_tracks_history() {
        super::super::tk::ui(|| {
            with_navigation_window(|ctx, _view| {
                let temp = tempfile::tempdir().unwrap();
                let path = temp.path().join("bundle.tar");
                std::fs::copy("../../tests/archive-fixtures/nested.tar", &path).unwrap();
                let mut archive = entry("bundle.tar");
                archive.kind = EntryKind::Archive;
                archive.location = Location::file(&path);
                let deck = ctx.deck.upgrade().unwrap();
                let toolbar = &deck.toolbar;
                tint_header(ctx, &Location::file(temp.path()), Some(true));
                assert!(toolbar.has_css_class("ufm-remote-header"));
                activate_entry(ctx, &archive);
                let root = Location::archive(&path, &[] as &[&str]).unwrap();
                assert_eq!(ctx.shared.state.borrow().current.as_ref(), Some(&root));
                let inner = root.join("docs").unwrap().join("deep").unwrap();
                assert_eq!(ctx.address.text(), address_text(&root));
                assert!(toolbar.has_css_class("ufm-archive-header"));
                assert!(!toolbar.has_css_class("ufm-remote-header"));
                let local = add_tab(&deck, Location::file(temp.path()), ctx.mode.get()).unwrap();
                assert!(!toolbar.has_css_class("ufm-archive-header"));
                let window = ctx.window.upgrade().unwrap();
                gtk::prelude::WidgetExt::activate_action(&window, "win.previous-tab", None)
                    .unwrap();
                assert!(toolbar.has_css_class("ufm-archive-header"));
                tint_header(&local, &Location::file(temp.path()), Some(true));
                assert!(!toolbar.has_css_class("ufm-remote-header"));
                ctx.address.set_text(&address_text(&inner));
                ctx.address.emit_activate();
                assert_eq!(ctx.shared.state.borrow().current.as_ref(), Some(&inner));
                go_up(ctx);
                assert_eq!(ctx.address.text(), address_text(&inner.parent().unwrap()));
                ctx.address.set_text("invalid path");
                ctx.address.emit_activate();
                assert!(ctx.address.has_css_class("error"));
                navigate(ctx, Location::computer(), true);
                assert_eq!(ctx.address.text(), "computer://");
                assert!(!ctx.address.has_css_class("error"));
                assert!(!toolbar.has_css_class("ufm-archive-header"));
                gtk::prelude::WidgetExt::activate_action(&window, "win.next-tab", None).unwrap();
                assert!(toolbar.has_css_class("ufm-remote-header"));
            })
        });
    }

    #[test]
    fn a_fresh_history_has_nowhere_to_go() {
        let history = History::default();
        assert!(!history.can_back());
        assert!(!history.can_forward());
    }

    #[test]
    fn going_back_and_forth_walks_the_whole_history() {
        let mut history = History::default();
        history.push(location("a"));
        history.push(location("b"));
        history.push(location("c"));
        assert_eq!(history.go_back(), Some(location("b")));
        assert_eq!(history.go_back(), Some(location("a")));
        assert_eq!(history.go_back(), None);
        assert_eq!(history.go_forward(), Some(location("b")));
        assert!(history.can_forward());
    }

    #[test]
    fn going_somewhere_new_forgets_the_forward_branch() {
        let mut history = History::default();
        history.push(location("a"));
        history.push(location("b"));
        history.go_back();
        history.push(location("c"));
        assert!(!history.can_forward());
        assert!(history.can_back());
    }

    #[test]
    fn revisiting_a_folder_does_not_grow_the_history() {
        let mut history = History::default();
        history.push(location("a"));
        history.push(location("a"));
        assert_eq!(history.items.len(), 1);
        assert!(!history.can_back());
    }

    // Going up and back and up again, which is the shape the up button makes a
    // user walk: the parent is recorded, the child is returned to, and the parent
    // is visited a second time. The second visit must move the cursor back to the
    // entry that is already there rather than being ignored, because a cursor left
    // behind reports the wrong window for the history and strands `Back`.
    #[test]
    fn returning_to_a_folder_that_is_still_recorded_rejoins_it() {
        let mut history = History::default();
        history.push(location("child"));
        history.push(location("parent"));
        history.go_back();
        assert_eq!(history.items.get(history.index), Some(&location("child")));
        history.push(location("parent"));
        assert_eq!(history.items.len(), 2);
        assert_eq!(history.index, 1);
        assert_eq!(history.go_back(), Some(location("child")));
    }

    #[test]
    fn a_fresh_window_already_counts_as_the_first_stop() {
        let state = State::new(&location("a"));
        assert!(!state.history.can_back());
        assert!(state.shows(&location("a")));
        assert!(!state.shows(&location("b")));
    }

    #[test]
    fn a_url_wins_over_the_saved_startup_folder() {
        let prefs = Preferences::default();
        assert_eq!(
            initial(&["/tmp/x".to_string()], &prefs),
            Location::file("/tmp/x")
        );
    }

    #[test]
    fn a_nonsense_url_falls_back_rather_than_failing() {
        let prefs = Preferences::default();
        assert_eq!(
            initial(&["not a location".to_string()], &prefs),
            Location::computer()
        );
    }

    #[test]
    fn a_saved_startup_folder_is_used_when_there_are_no_arguments() {
        let prefs = Preferences {
            startup_location: Some(Location::file("/srv/data")),
            ..Preferences::default()
        };
        assert_eq!(initial(&[], &prefs), Location::file("/srv/data"));
    }

    #[test]
    fn the_menu_names_every_mode_the_action_accepts() {
        for mode in [ViewMode::Grid, ViewMode::List, ViewMode::Columns] {
            assert_eq!(mode_named(mode_name(mode)), Some(mode));
        }
        assert_eq!(mode_named("tiles"), None);
    }

    #[test]
    fn an_empty_query_keeps_everything_in_order() {
        let entries = vec![entry("b.txt"), entry("a.txt")];
        let kept = filter(&entries, "");
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0].name, "b.txt");
    }

    #[test]
    fn a_query_matches_anywhere_in_the_name_and_ignores_case() {
        let entries = vec![entry("Report.pdf"), entry("notes.txt"), entry("image.png")];
        let hits = filter(&entries, "report");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].name, "Report.pdf");
    }

    #[test]
    fn a_query_that_matches_nothing_shows_an_empty_folder_not_an_error() {
        assert!(filter(&[entry("a.txt")], "zzz").is_empty());
    }

    #[test]
    fn filtering_does_not_reorder_what_it_keeps() {
        let entries = vec![entry("z1"), entry("a2"), entry("z3")];
        let kept = filter(&entries, "z");
        assert_eq!(
            kept.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
            vec!["z1", "z3"]
        );
    }

    #[test]
    fn a_known_folder_has_a_sidebar_row_and_an_unknown_one_does_not() {
        assert!(place_for(&[], &[], &Location::file(paths::home())).is_some());
        assert!(place_for(&[], &[], &Location::file("/definitely/not/a/place")).is_none());
    }

    #[test]
    fn a_bookmarked_folder_becomes_a_place_under_the_name_it_was_given() {
        let work = Location::file("/srv/work");
        let bookmarks = [Bookmark {
            location: work.clone(),
            label: Some("Work".to_string()),
            icon: None,
        }];
        let found = place_for(&bookmarks, &[], &work);
        assert_eq!(
            found.map(|place| place.label()),
            Some("Work".to_string()),
            "a bookmark lights its own row rather than leaving the sidebar blank"
        );
    }

    #[test]
    fn standing_in_a_share_lights_the_row_for_that_share() {
        // Keep the mount root stable across both location lookups.
        let _guard = env();
        // The row the panel was handed, built by the same helper that built the
        // list — a mount point compared against a row assembled differently would
        // not match, and the sidebar would go blank mid-share.
        let mount = Place::Mount {
            id: "smb-nas-filmy".to_string(),
            label: "filmy".to_string(),
            state: MountState::Mounted,
            can_reconnect: true,
            autostart: None,
        };
        let point = mount.location();
        let found = place_for(&[], &[mount], &point);
        assert_eq!(
            found.map(|place| place.label()),
            Some("filmy".to_string()),
            "a mount point is its share's row, not an unlisted folder"
        );
    }

    // The shared stores. These run with no display and with nothing registered in
    // `OPEN`, which is what makes them possible at all — `shared_state` reads two
    // files and builds no widget — and also what bounds what they can say. What is
    // checked here is that a change is applied to what the file says now, and that
    // the window which made it ends up looking at that. That the *other* window's
    // badges and sidebar follow is the broadcast's job, and needs a sidebar to look
    // at, which is what the UI harness does.
    use ufm_core::sort::SortField;
    use ufm_mount::Share;
    use ufm_mount::table::MountTable;

    /// Tests that change the process environment have to hold this, because
    /// `set_var` is unsafe in edition 2024 precisely because another thread may be
    /// reading the environment at the same time.
    fn env() -> std::sync::MutexGuard<'static, ()> {
        super::super::test_env()
    }

    #[allow(unsafe_code)]
    fn set_env(key: &str, value: &str) {
        // SAFETY: the guard means no other test in this binary is reading the
        // environment while this happens.
        unsafe { std::env::set_var(key, value) };
    }

    #[allow(unsafe_code)]
    fn unset_env(key: &str) {
        // SAFETY: as above.
        unsafe { std::env::remove_var(key) };
    }

    /// Two windows, both opened while the file was still empty.
    ///
    /// Each holds what the file said when it opened, which is exactly the state in
    /// which saving a whole copy back destroys the other window's work.
    fn two_windows() -> (Rc<Shared>, Rc<Shared>) {
        let window = |name: &str| {
            shared_state(
                Preferences::default(),
                Arc::new(Readers::local_only()),
                &location(name),
            )
        };
        (window("first"), window("second"))
    }

    /// Point the configuration directory at a throwaway for the length of a test.
    ///
    /// The stores name their own paths, so a test cannot hand them a file; it moves
    /// the directory underneath them instead, which is the hook `paths` provides
    /// for exactly this. Unsetting on the way out matters as much as setting: the
    /// other tests in this binary read the real paths, and a leaked variable would
    /// send their writes somewhere no one is looking.
    /// Holds the directory for its `Drop` alone: the value is never read, and
    /// naming the field is what keeps the name out of the `dead_code` list the
    /// module-level allowance is there to cover.
    struct ConfigDir {
        _dir: tempfile::TempDir,
    }

    impl ConfigDir {
        fn new() -> Self {
            let dir = tempfile::tempdir().expect("a throwaway configuration dir");
            set_env(
                "UFLINUX_FILES_CONFIG_DIR",
                &dir.path().display().to_string(),
            );
            Self { _dir: dir }
        }
    }

    impl Drop for ConfigDir {
        fn drop(&mut self) {
            unset_env("UFLINUX_FILES_CONFIG_DIR");
        }
    }

    /// Point the mount root at a throwaway too, so the paths a test's records name
    /// are inside it rather than inside the real `/run/user/$UID/ufm`. The table
    /// rebuilds every mount point from the root it was loaded with, so a test that
    /// leaves this alone compares paths against a live session's. Unsetting on the
    /// way out matters for the same reason as for [`ConfigDir`].
    struct MountRoot {
        _dir: tempfile::TempDir,
    }

    impl MountRoot {
        fn new() -> Self {
            let dir = tempfile::tempdir().expect("a throwaway mount root");
            set_env(
                "UFLINUX_FILES_MOUNT_ROOT",
                &dir.path().display().to_string(),
            );
            Self { _dir: dir }
        }
    }

    impl Drop for MountRoot {
        fn drop(&mut self) {
            unset_env("UFLINUX_FILES_MOUNT_ROOT");
        }
    }

    /// Write a table holding one share for `uri`, the way a window's runner leaves
    /// it. Going through the file rather than through a window's memory is the
    /// point: the file is the only thing another window can be told by.
    fn listed(uri: &str) -> MountRecord {
        let share = Share::parse(uri)
            .expect("an address the table can hold")
            .share;
        let mut table = MountTable::new(paths::config_dir(), paths::mount_root());
        let record = table.add(&share).clone();
        table.save().expect("the table is written");
        record
    }

    /// The same file with nothing in it, which is what letting go of the last share
    /// leaves behind.
    fn unlisted() {
        MountTable::new(paths::config_dir(), paths::mount_root())
            .save()
            .expect("an empty table is still a table");
    }

    /// Flip a record's flag through the file, with no window involved, as the
    /// sidebar row's action ends up doing.
    fn marked(id: &str) {
        let config = paths::config_dir();
        let root = paths::mount_root();
        let mut table = MountTable::try_load_at(&config, &root).expect("the table");
        assert!(
            table.set_autostart(id, true),
            "the fixture found the record it was asked to mark"
        );
        table.save().expect("the table is written");
    }

    /// Which shares a set of sidebar rows offers, in order.
    fn mount_ids(places: &[Place]) -> Vec<String> {
        places
            .iter()
            .filter_map(|place| match place {
                Place::Mount { id, .. } => Some(id.clone()),
                _ => None,
            })
            .collect()
    }

    /// Which shares a set of cards offers. The drives on this machine are always
    /// there, so only the mount cards say anything about the table.
    fn card_ids(cards: &[Card]) -> Vec<String> {
        cards
            .iter()
            .filter_map(|card| match &card.id {
                CardId::Mount(id) => Some(id.clone()),
                CardId::Local(_) | CardId::Device { .. } => None,
            })
            .collect()
    }

    fn stars_on_disk() -> Vec<String> {
        Starred::load(&Starred::path())
            .expect("the file a window wrote")
            .stars()
            .iter()
            .map(|star| star.location.to_string())
            .collect()
    }

    fn bookmarks_on_disk() -> Vec<String> {
        Bookmarks::load(&Bookmarks::path())
            .expect("the file a window wrote")
            .items
            .iter()
            .map(|bookmark| bookmark.location.to_string())
            .collect()
    }

    #[test]
    fn a_star_put_on_in_one_window_survives_a_star_put_on_in_another() {
        let _guard = env();
        let _dir = ConfigDir::new();
        let (first, second) = two_windows();
        let now = SystemTime::now();
        let _ = edit_stars(&first, |starred| {
            starred.star(location("one"), now).then_some(())
        });
        let _ = edit_stars(&second, |starred| {
            starred.star(location("two"), now).then_some(())
        });
        assert_eq!(
            stars_on_disk().len(),
            2,
            "the second star lands on top of the first rather than replacing it"
        );
        // The discriminating half. The second window's own copy was loaded before
        // the first window had written anything; holding the file's contents now
        // means the write was applied to the file and not to that copy. Saving the
        // copy whole — what this code used to do — leaves one row in the window and
        // one row in the file.
        assert_eq!(
            second.starred.borrow().len(),
            2,
            "and the window that wrote is looking at what the other one had written"
        );
    }

    #[test]
    fn a_star_taken_away_does_not_come_back_from_a_window_that_missed_it() {
        // The reason the fix is a re-read rather than a merge of the two copies: a
        // merge would put this star back, because the window that never saw its
        // removal still has it. Re-reading the file is what lets a removal stick.
        let _guard = env();
        let _dir = ConfigDir::new();
        let (first, second) = two_windows();
        let now = SystemTime::now();
        let _ = edit_stars(&first, |starred| {
            starred.star(location("one"), now).then_some(())
        });
        let _ = edit_stars(&second, |starred| {
            starred.star(location("two"), now).then_some(())
        });
        let _ = edit_stars(&first, |starred| {
            starred.unstar(&location("one")).then_some(())
        });
        assert_eq!(
            stars_on_disk(),
            vec![location("two").to_string()],
            "the star that was taken away stays taken away, and the other survives"
        );
    }

    #[test]
    fn two_windows_adding_a_bookmark_each_keep_theirs() {
        let _guard = env();
        let _dir = ConfigDir::new();
        let (first, second) = two_windows();
        let _ = edit_bookmarks(&first, |bookmarks| {
            bookmarks.add(location("docs"), None);
            Some(())
        });
        let _ = edit_bookmarks(&second, |bookmarks| {
            bookmarks.add(location("photos"), None);
            Some(())
        });
        assert_eq!(
            bookmarks_on_disk(),
            vec![location("docs").to_string(), location("photos").to_string()],
            "both rows are in the file, in the order they were asked for"
        );
        assert_eq!(
            second.bookmarks.borrow().items.len(),
            2,
            "and the sidebar the second window rebuilds holds both rows"
        );
    }

    #[test]
    fn a_bookmark_removed_stays_removed_after_another_window_writes() {
        let _guard = env();
        let _dir = ConfigDir::new();
        let (first, second) = two_windows();
        let _ = edit_bookmarks(&first, |bookmarks| {
            bookmarks.add(location("docs"), None);
            Some(())
        });
        let _ = edit_bookmarks(&second, |bookmarks| {
            bookmarks.add(location("photos"), None);
            Some(())
        });
        // The shape `remove_bookmark_action` makes: find the row, then take it out,
        // answering nothing when it is already gone.
        let _ = edit_bookmarks(&first, |bookmarks| {
            bookmarks.find(&location("docs"))?;
            bookmarks.remove(&location("docs"));
            Some(())
        });
        assert_eq!(
            bookmarks_on_disk(),
            vec![location("photos").to_string()],
            "the removed row is not resurrected, and the row added elsewhere survives"
        );
    }

    #[test]
    fn an_edit_that_finds_nothing_to_change_writes_no_file() {
        // The `None` answer, which the bookmark commands lean on: the row they were
        // asked about is already gone. Writing anyway would create a file
        // describing an empty list out of a command that changed nothing.
        let _guard = env();
        let _dir = ConfigDir::new();
        let (first, _second) = two_windows();
        let answered = edit_bookmarks(&first, |bookmarks| {
            bookmarks
                .find(&location("nowhere"))
                .map(|at| bookmarks.items[at].display())
        });
        assert_eq!(answered, None, "a missing row answers nothing");
        assert!(
            !Bookmarks::path().exists(),
            "and leaves the file it never needed unwritten"
        );
    }

    #[test]
    fn a_preference_written_by_one_window_keeps_one_another_wrote() {
        // The same mistake in a smaller file: the second window's copy predates the
        // first's sort key, and saving that copy whole drops the key while adding
        // the mode. Losing a folder's sort order is a smaller loss than losing a
        // bookmark, which is why this half gets no broadcast — but it is still a
        // loss, and still fixed the same way.
        let _guard = env();
        let _dir = ConfigDir::new();
        let (first, second) = two_windows();
        edit_prefs(&first, |prefs| {
            prefs.set_sort_for(
                &location("docs"),
                SortKey {
                    field: SortField::Size,
                    descending: false,
                    folders_first: true,
                },
            );
        });
        edit_prefs(&second, |prefs| {
            prefs.view_mode = ViewMode::Columns;
        });
        let on_disk = Preferences::load(&Preferences::path()).expect("the file");
        assert_eq!(
            on_disk.sort_for(&location("docs")).field,
            SortField::Size,
            "the sort key the first window chose is still there"
        );
        assert_eq!(
            on_disk.view_mode,
            ViewMode::Columns,
            "alongside the mode the second window chose"
        );
    }

    // The mount table: the third file every window reads and any of them may write.
    // It is the one that cannot be fixed by re-reading on edit rather than on
    // event, because a share appearing is not a change to the shape of the file, it
    // is a change to what the kernel has, and the answer to that is a row that has
    // to be built. So the fix here is a broadcast rather than a re-read, and what
    // these tests can reach with no display is the half that decides what a window
    // would show. Rows following that half from one window to another is the UI
    // harness.

    #[test]
    fn saved_share_appears_in_network_but_only_mounted_shares_in_sidebar() {
        let _guard = env();
        let _dir = ConfigDir::new();
        let _root = MountRoot::new();
        let (_first, second) = two_windows();
        let record = listed("nfs://srv/videos");
        let followed = follow_mounts(&second);
        assert!(
            mount_ids(&followed.places).is_empty(),
            "saved but disconnected shares stay out of the sidebar"
        );
        assert_eq!(
            card_ids(&followed.cards),
            vec![record.id.clone()],
            "as a card of its own, which is the other half of the same table"
        );
        assert!(
            followed.lost.is_empty(),
            "a window that had nothing has nothing to let go of"
        );
    }

    #[test]
    fn a_share_taken_off_disk_lets_the_row_go_and_names_the_mount_point_it_lost() {
        // The lost set is why the broadcast needs no parameters. It is one question
        // — what did this window think was mounted, and what does the file say now
        // — asked of a share that was let go, forgotten, or swept away with nobody
        // looking. The path is what the caller drops from the listing cache.
        let _guard = env();
        let _dir = ConfigDir::new();
        let _root = MountRoot::new();
        let (_first, second) = two_windows();
        let record = listed("smb://srv/videos");
        let _ = follow_mounts(&second);
        unlisted();
        let followed = follow_mounts(&second);
        assert!(
            mount_ids(&followed.places).is_empty(),
            "the row goes out with its share"
        );
        assert!(
            card_ids(&followed.cards).is_empty(),
            "and the card goes out with it"
        );
        assert_eq!(
            followed.lost,
            vec![record.mountpoint],
            "and the window knows which mount point to stop remembering a listing for"
        );
    }

    #[test]
    fn an_answer_flipped_on_disk_reaches_the_row_without_losing_the_share() {
        // Connect-at-login changes one boolean and unmounts nothing, so the row has
        // to arrive with its new answer and nothing may count as lost. The flag is
        // part of the row's identity, and a row left holding the old answer would
        // offer a menu saying the opposite of what the next press does.
        let _guard = env();
        let _dir = ConfigDir::new();
        let _root = MountRoot::new();
        let (_first, second) = two_windows();
        let record = listed("nfs://srv/videos");
        let _ = follow_mounts(&second);
        marked(&record.id);
        let followed = follow_mounts(&second);
        assert!(mount_ids(&followed.places).is_empty());
        assert_eq!(card_ids(&followed.cards), vec![record.id.clone()]);
        let state = second.state.borrow();
        let saved = state.runner.table().get(&record.id).unwrap();
        assert!(matches!(
            mount_place(&state.runner, saved),
            Place::Mount {
                autostart: Some(true),
                ..
            }
        ));
        assert!(
            followed.lost.is_empty(),
            "a share that only changed its answer is not a share that left"
        );
    }

    #[test]
    fn following_the_table_twice_lets_go_of_nothing_the_second_time() {
        // What makes the broadcast safe to hang off four different events and a
        // timer: a window that already agrees with the file has nothing to report,
        // so calling it twice costs a re-read rather than dropping a listing that
        // is still good.
        let _guard = env();
        let _dir = ConfigDir::new();
        let _root = MountRoot::new();
        let (_first, second) = two_windows();
        let record = listed("nfs://srv/videos");
        let first = follow_mounts(&second);
        assert!(mount_ids(&first.places).is_empty());
        assert_eq!(card_ids(&first.cards), vec![record.id.clone()]);
        let again = follow_mounts(&second);
        assert_eq!(
            card_ids(&again.cards),
            vec![record.id.clone()],
            "the share is still there the second time round"
        );
        assert!(
            again.lost.is_empty(),
            "and having just picked it up, the window has nothing to let go of"
        );
    }
}
fn expand_preview(ctx: &Ctx) {
    let Some(window) = ctx.window.upgrade() else {
        return;
    };
    if targets(ctx).len() != 1 || ctx.preview.expanded.replace(true) {
        return;
    }
    if !ctx.inspector_split.shows_sidebar() {
        sync_inspector(ctx)
    }
    let step = ctx.clone();
    let closed = ctx.clone();
    ctx.preview.expand(
        &window,
        true,
        move |next| step_preview(&step, next),
        move || {
            closed.preview.expanded.set(false);
            if !closed.inspector_split.shows_sidebar()
                && let Some(w) = closed.window.upgrade()
            {
                closed.preview.clear(&w);
            }
        },
    );
}
fn step_preview(ctx: &Ctx, next: bool) {
    if columns_on(ctx) {
        ctx.columns.step(next);
    } else if let Some(view) = ctx.view.upgrade() {
        view.step(next);
    }
}

pub(super) const fn mark(text: &str) -> &str {
    text
}
