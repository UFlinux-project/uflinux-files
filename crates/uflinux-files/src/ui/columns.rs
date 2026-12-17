//! Miller columns: one pane per folder in the path, each showing the next.
//!
//! The widget renders a *chain*: for `/home/u/projects/src` it draws four panes,
//! `/`, `/home`, `/home/u` and `projects`, the last one selected on `src`. The
//! chain is derived from the location the window navigated to rather than kept
//! as state of its own, which is what keeps the two modes honest: the history,
//! the path label and the columns can never disagree, because there is one
//! source of truth and it is the window's current location.
//!
//! Two consequences of that shape run through this file.
//!
//! Panes are cached and reused. Rebuilding a chain keeps every pane that is
//! still in it, with its rows, so moving deeper or back up costs a read of the
//! one folder that was not already on screen. This matters more here than in the
//! other modes: a chain is up to [`MAX_PANES`] folders deep, and a pane that threw
//! its listing away would walk its directory again on every arrow key. The
//! reader underneath caches listings too, so a pane that *has* been rebuilt is
//! repainted from memory rather than off the disk — see [`ufm_vfs::DirCache`].
//!
//! The deepest pane is filled by the window rather than by this widget. The
//! window already reads the folder it navigated to for the grid and list views,
//! and a second read of the same directory would double the cost of every
//! navigation for the one folder the user is about to look at. So the last pane
//! is left marked as waiting, and its listing arrives through [`Columns::apply`]
//! like any other.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::thread;

use gio::prelude::*;
use glib::Propagation;
use gtk::prelude::*;

use ufm_core::Location;
use ufm_core::entry::Entry;
use ufm_core::sort::{SortKey, sort_entries};
use ufm_vfs::{Readers, read_all};

use super::job::{Event, Handle, ReadId};
use super::popup::{self, ContextHandler, Listeners};
use super::row::Row;
use super::thumb::Pipeline;
use super::view::column_factory;

/// How many panes may be on screen. Deep paths lose their topmost components
/// rather than their leaf: the folder being read is the one being worked in,
/// and `/` and `/home` are the least interesting columns to spend a pane on.
const MAX_PANES: usize = 6;

/// Pane width in pixels. Wide enough for an icon and a two-line name, narrow
/// enough that a laptop shows four columns without scrolling.
const PANE_WIDTH: i32 = 240;

/// A callback into the window: what to do with a row the user opened. Named
/// because the field type it ends up in is hard to read otherwise.
type OpenHandler = Rc<dyn Fn(&Entry)>;

/// A callback into the window: what to do when the keyboard asks for the parent
/// folder, which is the window's business because the window owns the history.
type UpHandler = Rc<dyn Fn()>;

/// A callback into the window: the row the keyboard is on has changed, so a
/// command whose availability depends on what that row *is* has to be asked
/// again. The reason a window needs to hear about this at all is
/// [`super::view::View::on_selection`].
type SelectionHandler = Rc<dyn Fn()>;

/// One column: a folder, the rows inside it, and the read that was asked for.
///
/// Always held behind an `Rc`. The widgets are shared anyway, and the two
/// `RefCell`s below have to be the ones the window writes to: a pane handed out
/// by value would cache its listing in a copy that nobody ever reads again.
struct Pane {
    location: Location,
    scroll: gtk::ScrolledWindow,
    list: gtk::ListView,
    store: gio::ListStore,
    selection: gtk::MultiSelection,
    pointer_down: Cell<bool>,
    pointer_origin: Cell<(f64, f64)>,
    pointer_moved: Cell<bool>,
    /// The listing as read, before re-sorting. Kept so that changing the sort
    /// order costs no disk access.
    entries: RefCell<Vec<Row>>,
    /// The request this pane expects. Path equality alone cannot distinguish an
    /// old read from a later visit to the same folder.
    waiting: RefCell<Option<ReadId>>,
}

/// The widget's state, behind an `Rc` because every signal handler needs it and
/// a handler cannot borrow the widget it is attached to.
struct Inner {
    scroll: gtk::ScrolledWindow,
    track: gtk::Box,
    panes: RefCell<Vec<Rc<Pane>>>,
    readers: Arc<Readers>,
    key: RefCell<SortKey>,
    show_hidden: Cell<bool>,
    /// Every pane draws its icons at the same size, so the cell the factories
    /// read is shared rather than built per pane: a size that only one column
    /// knew about could not be changed by anything that changes the others.
    icon_size: Rc<super::view::IconCells>,
    /// Previews for the rows of every pane. Shared with the view, which is the
    /// same rows in a different presentation.
    thumbs: Pipeline,
    /// Filled in once the window's listing queue exists.
    handle: RefCell<Option<Handle>>,
    /// Which pane the keyboard is in, so a new column can be scrolled into view
    /// and so the arrow keys know where they were pressed from.
    active: Cell<usize>,
    widths: RefCell<Vec<u32>>,
    on_resize: RefCell<Option<Rc<dyn Fn(Vec<u32>)>>>,
    on_open: RefCell<Option<OpenHandler>>,
    on_up: RefCell<Option<UpHandler>>,
    on_selection: RefCell<Option<SelectionHandler>>,
    /// Right-clicks, reported to whoever shows the menu. Shared by every pane so
    /// that one subscription covers the whole widget, and so the columns and the
    /// grid answer a right-click with the same menu.
    contexts: Listeners,
}

/// The columns view. Cheap to hand out; the state is shared with the handlers.
pub struct Columns {
    inner: Rc<Inner>,
}

impl Columns {
    #[must_use]
    pub fn new(readers: Arc<Readers>, key: SortKey, show_hidden: bool, thumbs: Pipeline) -> Self {
        let scroll = gtk::ScrolledWindow::new();
        scroll.set_hscrollbar_policy(gtk::PolicyType::Automatic);
        scroll.set_vscrollbar_policy(gtk::PolicyType::Never);
        scroll.set_overlay_scrolling(false);
        scroll.add_css_class("ufm-columns");

        let track = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        scroll.set_child(Some(&track));

        let inner = Rc::new(Inner {
            scroll,
            track,
            panes: RefCell::new(Vec::new()),
            readers,
            key: RefCell::new(key),
            show_hidden: Cell::new(show_hidden),
            icon_size: Rc::new(super::view::IconCells::new(20)),
            thumbs,
            handle: RefCell::new(None),
            active: Cell::new(0),
            widths: RefCell::new(Vec::new()),
            on_resize: RefCell::new(None),
            on_open: RefCell::new(None),
            on_up: RefCell::new(None),
            on_selection: RefCell::new(None),
            contexts: Listeners::new(),
        });
        install_keys(&Rc::clone(&inner));
        Self { inner }
    }

    /// The widget to put in the window's content area.
    #[must_use]
    pub fn widget(&self) -> &gtk::ScrolledWindow {
        &self.inner.scroll
    }

    /// The queue listings are delivered through. Until this is set no pane can
    /// be read, which is the state during construction.
    pub fn set_widths(&self, widths: Vec<u32>) {
        *self.inner.widths.borrow_mut() = widths;
    }
    pub fn on_resize(&self, f: impl Fn(Vec<u32>) + 'static) {
        *self.inner.on_resize.borrow_mut() = Some(Rc::new(f));
    }

    pub fn set_handle(&self, handle: Handle) {
        *self.inner.handle.borrow_mut() = Some(handle);
    }

    /// React to the user opening a row, navigable or not. The window decides
    /// what that means, because the window owns the history.
    pub fn on_open<F: Fn(&Entry) + 'static>(&self, f: F) {
        *self.inner.on_open.borrow_mut() = Some(Rc::new(f));
    }

    /// React to the user asking for the parent folder with the keyboard.
    pub fn on_up<F: Fn() + 'static>(&self, f: F) {
        *self.inner.on_up.borrow_mut() = Some(Rc::new(f));
    }

    /// React to the row under the column keyboard changing, or to the panes
    /// themselves being rebuilt.
    pub fn on_selection<F: Fn() + 'static>(&self, f: F) {
        *self.inner.on_selection.borrow_mut() = Some(Rc::new(f));
    }

    /// React to a right-click, on a row or on the empty part of a pane. The
    /// target says which row and which folder; see [`super::popup`] for how a row
    /// is identified, and for what [`popup::Target::in_current`] means here.
    pub fn on_context<F>(&self, f: F)
    where
        F: Fn(&gtk::Widget, popup::Target, f64, f64) + 'static,
    {
        self.inner.contexts.push(f);
    }

    /// Show the chain that ends at `target`, reading every folder that is not
    /// already on screen. The listing for `target` itself is expected from the
    /// window, which is reading it for the other modes anyway.
    pub fn show_chain(&self, target: &Location) {
        let focused = self
            .inner
            .panes
            .borrow()
            .get(self.inner.active.get())
            .filter(|p| {
                entry_at(&p.store, p.selection.selection().minimum())
                    .is_some_and(|e| &e.location == target)
            })
            .map(|p| p.location.clone());
        let chain = chain(target);
        let mut left = std::mem::take(&mut *self.inner.panes.borrow_mut());
        let mut next: Vec<Rc<Pane>> = Vec::with_capacity(chain.len());
        for (depth, location) in chain.iter().enumerate() {
            let leaf = depth + 1 == chain.len();
            match position_of(&left, location) {
                Some(at) => next.push(left.remove(at)),
                None => next.push(build(&self.inner, location, !leaf)),
            }
        }
        // Whatever is left over is a pane no longer on the path. Its read may
        // still be running; the event simply finds no pane and is dropped.
        rebuild_track(&self.inner, &next);
        self.inner.active.set(
            focused
                .as_ref()
                .and_then(|location| next.iter().position(|p| &p.location == location))
                .unwrap_or(next.len().saturating_sub(1)),
        );
        self.inner.panes.replace(next);
        self.reveal_active();
        // A new chain means a new row under the keyboard even when its position
        // number did not change, so the window has to be told rather than left
        // to a signal that may not come.
        fire_selection(&self.inner);
    }

    /// Re-read every pane but the deepest, including the ones already on
    /// screen. Bound to F5: a cached column that is quietly wrong is worse than
    /// a slow one. The leaf is left alone because the window re-reads the folder
    /// in its title bar anyway, and two reads of one directory would race.
    pub fn reload(&self) {
        let panes = self.inner.panes.borrow();
        for pane in panes.iter().take(panes.len().saturating_sub(1)) {
            *pane.waiting.borrow_mut() = Some(ReadId::new());
            start(&self.inner, pane);
        }
    }

    /// Re-read one pane, found by the folder it shows.
    ///
    /// For a change reported by the watcher in a parent column: the folders next
    /// to it on screen are not implicated, and re-reading a chain of five small
    /// folders because one of them moved is five directory walks where one would
    /// do. The deepest pane is fair game here, unlike in [`Columns::reload`],
    /// because the caller is the one that decided this folder changed and the
    /// window's own read is not in flight for it.
    pub fn reload_one(&self, location: &Location) {
        let Some(pane) = self.pane_for(location) else {
            return;
        };
        *pane.waiting.borrow_mut() = Some(ReadId::new());
        start(&self.inner, &pane);
    }

    /// Mark the deepest pane as waiting for the folder in the title bar, so that
    /// the next listing the window reads paints it as well.
    ///
    /// For a change made outside this program in the folder on screen: the window
    /// re-reads that folder for its own rows, and without this the pane holding
    /// the same rows keeps painting the listing that just went stale.
    /// [`Columns::reload`] skips this pane for the opposite reason — on a reload
    /// the window is re-reading the folder anyway, and starting a second read of
    /// one directory would race the first. This asks for no read at all.
    pub fn expect_leaf(&self, read: ReadId) {
        let panes = self.inner.panes.borrow();
        if let Some(pane) = panes.last() {
            *pane.waiting.borrow_mut() = Some(read);
        }
    }

    /// Paint the deepest pane from a listing the window already has, and
    /// remember it as that pane's own.
    ///
    /// For arriving at columns mode from grid or list. [`Columns::show_chain`]
    /// leaves the leaf pane to the window on the grounds that the window is
    /// reading that folder anyway — true while navigating, and false when the
    /// user merely changes how the folder they are already looking at is drawn.
    /// Without this the column for the folder in the title bar appears empty
    /// until something else happens to re-read it, which reads as a broken view
    /// rather than as a view that is waiting for a read nobody was going to make.
    ///
    /// The pane is left waiting, as [`Columns::expect_leaf`] leaves it: these
    /// rows are provisional in the sense that a read started before the mode
    /// changed still outranks them, and it is the fresh listing that should
    /// replace them rather than nothing. The listing goes into the pane's cache
    /// as well, so that re-sorting or narrowing the column afterwards does not
    /// lose the rows.
    pub fn fill_leaf(&self, location: &Location, entries: &[Entry]) {
        let Some(pane) = self.pane_for(location) else {
            return;
        };
        cache_rows(&pane, Row::rows(entries.to_vec()));
    }

    /// The grid and columns have independent selections, but can share
    /// immutable rows when switching modes in the same folder.
    pub(super) fn share_leaf(&self, location: &Location, view: &super::view::View) {
        if let Some(pane) = self.pane_for(location) {
            cache_rows(&pane, view.rows());
        }
    }

    /// Re-order the rows already on screen, from the cached listing. The cache
    /// is rewritten too: a pane that painted a new order and kept the old one
    /// would jump back the next time its rows were replaced, which is what
    /// narrowing a folder with the search box does.
    pub fn resort(&self, key: SortKey) {
        *self.inner.key.borrow_mut() = key;
        for pane in self.inner.panes.borrow().iter() {
            let mut entries: Vec<_> = pane.entries.borrow().iter().map(Row::entry).collect();
            sort_entries(&mut entries, key);
            cache_rows(pane, Row::rows(entries));
        }
        // The selected position survives a re-sort, so the row under the keyboard
        // is usually a different file afterwards.
        fire_selection(&self.inner);
    }

    pub(super) fn set_icon_size(&self, size: i32) {
        if self.inner.icon_size.size.replace(size) != size {
            self.rebind();
        }
    }

    /// Changing dotfile visibility invalidates every cached listing.
    pub fn set_show_hidden(&self, show: bool) {
        if self.inner.show_hidden.replace(show) != show {
            self.forget();
        }
    }

    /// Drop every pane and the listing cached in it. The next
    /// [`Columns::show_chain`] walks the whole path again.
    pub fn forget(&self) {
        rebuild_track(&self.inner, &[]);
        self.inner.panes.borrow_mut().clear();
    }

    /// Ask every pane to bind the rows it already holds again, without reading a
    /// folder a second time. The columns mode keeps its own listings, so a change
    /// to something a factory reads has to reach them here rather than through
    /// the view.
    pub fn rebind(&self) {
        self.inner.icon_size.refresh(&self.inner.thumbs);
    }

    /// Re-apply the star list to every pane's rows and draw them again. The
    /// columns keep their own cached listings, so a star changed elsewhere has to
    /// reach the badges here — a badge in a parent column is the only way to see
    /// which folders further up the path hold a starred row.
    pub fn restamp(&self, starred: &ufm_core::Starred) {
        for pane in self.inner.panes.borrow().iter() {
            for row in pane.store.iter::<Row>().filter_map(Result::ok) {
                row.restamp(starred);
            }
        }
        self.rebind();
    }

    /// Put one delivered listing in the pane that asked for it. Events for
    /// folders that are not on screen are ignored rather than queued: a pane
    /// the user has scrolled past will ask again if it becomes relevant.
    pub fn apply(&self, event: &Event) {
        match event {
            // Columns paint a folder in one go, so a partial listing would show a
            // column half full and then jump when the read finished. A share that
            // finished connecting is the window's call — it owns the history and
            // the current location — so the columns repaint when it navigates. A
            // file operation is the same: the window knows which pane it touched
            // and either patches it or re-reads it.
            // A picture is the same kind of no-op: a pane asks for one through
            // the shared pipeline, which the window answers, and the panes have
            // nothing to match a token against. A folder's total is the same
            // again — it belongs to a dialog, not to a pane. So does a member
            // written out of an archive, which belongs to the chooser that asked.
            // So does a text head, which belongs to the preview popover and is
            // looked up there by its token. So does a progress report and a
            // job's ending, both of which belong to the strip rather than to a
            // pane — and a pane that re-read itself on every report would spend
            // a copy re-reading the folder it is copying into.
            Event::Devices { .. }
            | Event::DeviceAction { .. }
            | Event::Batch { .. }
            | Event::Mounted { .. }
            | Event::Unmounted { .. }
            | Event::Operation { .. }
            | Event::Thumb { .. }
            | Event::Sized { .. }
            | Event::Materialised { .. }
            | Event::Preview { .. }
            | Event::Progress { .. }
            | Event::JobFinished { .. }
            // A transfer's beginning and end belong to the process's transfer table
            // and to the dialog it grows; a pane has no word to say about either.

            | Event::Ended { .. } => {}
            Event::Finished {
                read,
                location,
                entries,
                ..
            } => {
                let Some(pane) = self.pane_for(location) else {
                    return;
                };
                if !pane.waiting.borrow().as_ref().is_some_and(|w| w == read) {
                    return;
                }
                pane.waiting.borrow_mut().take();
                cache_rows(&pane, Row::rows(entries.clone()));
                fire_selection(&self.inner);
                // Back to the top of a column that was replaced. Guarded,
                // because `scroll_to` asserts on a position in an empty model
                // and an empty folder is a folder that exists.
                if !entries.is_empty() {
                    pane.list.scroll_to(0, gtk::ListScrollFlags::NONE, None);
                }
            }
            Event::Failed {
                read,
                location,
                message,
            } => {
                if let Some(pane) = self.pane_for(location) {
                    if pane.waiting.borrow().as_ref() != Some(read) {
                        return;
                    }
                    pane.waiting.borrow_mut().take();
                    pane.entries.borrow_mut().clear();
                    paint(&pane, &[]);
                    pane.scroll.set_tooltip_text(Some(message));
                    fire_selection(&self.inner);
                }
            }
        }
    }

    /// Replace one pane's rows without touching its cached listing, used when
    /// the window narrows the current folder with the search box.
    pub fn set_filter(&self, location: &Location, entries: &[Entry]) {
        if let Some(pane) = self.pane_for(location) {
            paint(&pane, entries);
            fire_selection(&self.inner);
        }
    }

    /// The row the column keyboard is on, as one entry. The window asks for this
    /// when a file operation is invoked with the columns on screen: the grid
    /// selection is a different widget's state, and acting on rows the user
    /// cannot see would be worse than acting on none.
    #[must_use]
    pub fn selected(&self) -> Vec<Entry> {
        let panes = self.inner.panes.borrow();
        let Some(pane) = panes.get(self.inner.active.get()) else {
            return Vec::new();
        };
        let bits = pane.selection.selection();
        (0..bits.size() as u32)
            .map(|i| bits.nth(i))
            .filter_map(|i| pane.store.item(i).and_then(|o| o.downcast::<Row>().ok()))
            .map(|row| row.entry())
            .collect()
    }

    /// The folders currently shown, outermost first.
    #[must_use]
    pub fn active_location(&self) -> Option<Location> {
        self.inner
            .panes
            .borrow()
            .get(self.inner.active.get())
            .map(|p| p.location.clone())
    }

    pub fn step(&self, next: bool) {
        let Some((sel, len)) = self
            .inner
            .panes
            .borrow()
            .get(self.inner.active.get())
            .map(|p| (p.selection.clone(), p.store.n_items()))
        else {
            return;
        };
        let bits = sel.selection();
        if bits.is_empty() {
            return;
        }
        let pos = if next {
            bits.minimum().saturating_add(1)
        } else {
            bits.minimum().saturating_sub(1)
        };
        if pos < len {
            sel.select_item(pos, true);
        }
    }

    pub fn pane_locations(&self) -> Vec<Location> {
        self.inner
            .panes
            .borrow()
            .iter()
            .map(|pane| pane.location.clone())
            .collect()
    }

    /// How many rows one pane is showing.
    #[must_use]
    pub fn pane_len(&self, index: usize) -> usize {
        self.inner
            .panes
            .borrow()
            .get(index)
            .map_or(0, |pane| usize::try_from(pane.store.n_items()).unwrap_or(0))
    }

    #[must_use]
    pub fn pane_widgets(&self) -> Vec<gtk::ScrolledWindow> {
        self.inner
            .panes
            .borrow()
            .iter()
            .map(|pane| pane.scroll.clone())
            .collect()
    }

    fn pane_for(&self, location: &Location) -> Option<Rc<Pane>> {
        let panes = self.inner.panes.borrow();
        position_of(&panes, location).map(|at| Rc::clone(&panes[at]))
    }

    /// Scroll the active pane fully into view. A new column appears off the
    /// right edge otherwise, and the user has to notice it exists at all.
    fn reveal_active(&self) {
        let panes = self.inner.panes.borrow();
        let Some(pane) = panes.get(self.inner.active.get()) else {
            return;
        };
        let Some(bounds) = self.inner.scroll.compute_bounds(&pane.scroll) else {
            return;
        };
        let adjustment = self.inner.scroll.hadjustment();
        let x = f64::from(bounds.x());
        let right = x + f64::from(bounds.width());
        if x < 0.0 {
            adjustment.set_value(adjustment.value() + x);
        } else if right > adjustment.page_size() {
            adjustment.set_value(adjustment.value() + right - adjustment.page_size());
        }
    }
}

/// The panes to show for `target`, outermost first, capped at [`MAX_PANES`].
fn chain(target: &Location) -> Vec<Location> {
    let mut out = vec![target.clone()];
    let mut cursor = target.clone();
    while let Some(parent) = cursor.parent() {
        if parent.is_virtual() || out.contains(&parent) {
            break;
        }
        out.push(parent.clone());
        cursor = parent;
    }
    out.reverse();
    let skip = out.len().saturating_sub(MAX_PANES);
    out.split_off(skip)
}

/// The right-click handler for one pane.
///
/// Two things happen before the press is passed on. The row is selected first: a
/// menu over a row that is not the row the keyboard is on would otherwise act on
/// a different file than the one under the pointer, and the window builds its
/// rows from the selection rather than from the position. Then the press is
/// reported with the answer to "is this the folder the window is in?", which for a
/// column is whether this pane is the deepest one — the pane holding the folder in
/// the title bar. That is asked at press time rather than at build time, because
/// the chain is rebuilt under a pane that stays on screen.
fn pane_press(
    inner: Rc<Inner>,
    location: Location,
    store: &gio::ListStore,
    selection: &gtk::MultiSelection,
) -> ContextHandler {
    let on_press = inner.contexts.handler();
    let weak = Rc::downgrade(&inner);
    let store = store.clone();
    let selection = selection.clone();
    Rc::new(move |widget, mut target, x, y| {
        let Some(inner) = weak.upgrade() else { return };
        if let Some(idx) = inner
            .panes
            .borrow()
            .iter()
            .position(|pane| pane.location == location)
        {
            inner.active.set(idx);
        }
        let in_current = inner
            .panes
            .borrow()
            .last()
            .is_some_and(|pane| pane.location == location);
        target = match target {
            popup::Target::Row { position, .. } => {
                // A recycled cell can report a position past the end of a
                // listing that was replaced since it was bound.
                if entry_at(&store, position).is_some() {
                    if !selection.is_selected(position) {
                        selection.select_item(position, true);
                    }
                }
                popup::Target::Row {
                    position,
                    in_current,
                }
            }
            popup::Target::Background { .. } => popup::Target::Background { in_current },
        };
        on_press(widget, target, x, y);
    })
}

/// A new pane for one folder. `read` says whether the pane fills itself; the
/// leaf is left to the window, which is reading that folder already.
fn build(inner: &Rc<Inner>, location: &Location, read: bool) -> Rc<Pane> {
    let store = gio::ListStore::new::<Row>();
    let selection = gtk::MultiSelection::new(Some(store.clone()));
    let on_press = pane_press(Rc::clone(inner), location.clone(), &store, &selection);
    let list = gtk::ListView::new(
        Some(selection.clone()),
        Some(column_factory(
            Rc::clone(&inner.icon_size),
            inner.thumbs.clone(),
            &on_press,
        )),
    );
    list.set_enable_rubberband(true);
    list.set_show_separators(false);
    list.set_single_click_activate(false);
    list.add_controller(popup::background(&on_press, false));

    let scroll = gtk::ScrolledWindow::new();
    scroll.set_child(Some(&list));
    scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    scroll.set_size_request(PANE_WIDTH, -1);
    scroll.set_vexpand(true);
    scroll.add_css_class("ufm-pane");
    super::dnd::pane(&scroll, location);
    scroll.set_tooltip_text(Some(&location.display()));

    let pane = Rc::new(Pane {
        location: location.clone(),
        scroll,
        list,
        store,
        selection,
        pointer_down: Cell::new(false),
        pointer_origin: Cell::new((0.0, 0.0)),
        pointer_moved: Cell::new(false),
        entries: RefCell::new(Vec::new()),
        waiting: RefCell::new(Some(ReadId::new())),
    });
    wire(&pane, inner);
    let events = gtk::EventControllerLegacy::new();
    events.set_propagation_phase(gtk::PropagationPhase::Capture);
    let weak_pane = Rc::downgrade(&pane);
    let weak_inner = Rc::downgrade(inner);
    events.connect_event(move |_, event| {
        let (Some(pane), Some(inner)) = (weak_pane.upgrade(), weak_inner.upgrade()) else {
            return Propagation::Proceed;
        };
        match event.event_type() {
            gtk::gdk::EventType::ButtonPress => {
                pane.pointer_down.set(true);
                pane.pointer_moved.set(false);
                pane.pointer_origin
                    .set(event.position().unwrap_or_default());
            }
            gtk::gdk::EventType::MotionNotify if pane.pointer_down.get() => {
                let (x, y) = event.position().unwrap_or_default();
                let (sx, sy) = pane.pointer_origin.get();
                if (x - sx).abs() + (y - sy).abs() > 8.0 {
                    pane.pointer_moved.set(true);
                }
            }
            gtk::gdk::EventType::ButtonRelease => {
                pane.pointer_down.set(false);
                let primary = event
                    .downcast_ref::<gtk::gdk::ButtonEvent>()
                    .is_some_and(|e| e.button() == 1);
                if primary
                    && !pane.pointer_moved.get()
                    && !event.modifier_state().intersects(
                        gtk::gdk::ModifierType::CONTROL_MASK | gtk::gdk::ModifierType::SHIFT_MASK,
                    )
                {
                    let selected = pane.selection.selection();
                    if selected.size() == 1 && navigable_at(&pane.store, selected.minimum()) {
                        let store = pane.store.clone();
                        glib::idle_add_local_once(move || open(&inner, &store, selected.minimum()));
                    }
                }
            }
            _ => {}
        }
        Propagation::Proceed
    });
    pane.list.add_controller(events);
    if read {
        start(inner, &pane);
    }
    pane
}

/// Ask for a listing, unless the queue is not there yet.
///
/// [`read_all`] rather than the streaming path: a column is one folder, it is
/// painted in one go anyway, and the chunked path exists to make a folder of
/// twenty thousand rows feel alive. A read that outlives its pane is not
/// cancelled — `read_all` makes its own flag — it is dropped in
/// [`Columns::apply`] for want of a pane to paint, which is cheaper than
/// threading a second cancellation flag through here as well.
fn start(inner: &Rc<Inner>, pane: &Pane) {
    let Some(handle) = inner.handle.borrow().clone() else {
        return;
    };
    let read = *pane.waiting.borrow().as_ref().expect("a pending read");
    let readers = Arc::clone(&inner.readers);
    let location = pane.location.clone();
    let key = *inner.key.borrow();
    let show_hidden = inner.show_hidden.get();
    let spawned = thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(move || {
            let reader = readers.for_location(&location);
            match read_all(reader, &location, key, show_hidden, None) {
                Ok(entries) => handle.send(Event::Finished {
                    read,
                    location,
                    entries,
                    hints: None,
                }),
                Err(error) => handle.send(Event::Failed {
                    read,
                    location,
                    message: error.to_string(),
                }),
            }
        });
    if spawned.is_err() {
        // Out of threads. The pane says so rather than staying empty quietly.
        pane.waiting.borrow_mut().take();
        pane.scroll
            .set_tooltip_text(Some(&crate::tr("Cannot start a reader.")));
    }
}

/// Replace a pane's rows. The store is spliced whole rather than patched, which
/// is one model change for GTK to react to instead of one per row.
fn paint(pane: &Pane, entries: &[Entry]) {
    paint_rows(pane, &Row::rows(entries.to_vec()));
}

fn cache_rows(pane: &Pane, rows: Vec<Row>) {
    paint_rows(pane, &rows);
    pane.entries.replace(rows);
}

fn paint_rows(pane: &Pane, rows: &[Row]) {
    let selected: std::collections::HashSet<_> = (0..pane.store.n_items())
        .filter(|position| pane.selection.is_selected(*position))
        .filter_map(|position| pane.store.item(position).and_downcast::<Row>())
        .map(|row| row.entry().location)
        .collect();
    pane.store.splice(0, pane.store.n_items(), rows);
    pane.selection.unselect_all();
    if selected.is_empty() {
        return;
    }
    for (position, row) in (0_u32..).zip(rows) {
        if row.with(|entry| selected.contains(&entry.location)) {
            pane.selection.select_item(position, false);
        }
    }
}

fn position_of(panes: &[Rc<Pane>], location: &Location) -> Option<usize> {
    panes.iter().position(|pane| pane.location == *location)
}

/// Put the panes back in the track in chain order. Detaching everything and
/// re-appending is a handful of widget moves, and `GtkBox` has no API for
/// moving a child to a position, so there is nothing cheaper that is correct.
fn rebuild_track(inner: &Rc<Inner>, next: &[Rc<Pane>]) {
    while let Some(child) = inner.track.first_child() {
        inner.track.remove(&child);
    }
    for (index, pane) in next.iter().enumerate() {
        pane.scroll.set_width_request(
            inner
                .widths
                .borrow()
                .get(index)
                .copied()
                .unwrap_or(PANE_WIDTH as u32)
                .clamp(160, 600) as i32,
        );
        inner.track.append(&pane.scroll);
        let handle = gtk::Separator::new(gtk::Orientation::Vertical);
        handle.set_width_request(6);
        handle.set_cursor_from_name(Some("col-resize"));
        let drag = gtk::GestureDrag::new();
        let width = Rc::new(Cell::new(PANE_WIDTH));
        let scroll = pane.scroll.clone();
        let initial = width.clone();
        drag.connect_drag_begin(move |_, _, _| initial.set(scroll.width()));
        let scroll = pane.scroll.clone();
        drag.connect_drag_update(move |_, x, _| {
            scroll.set_width_request((width.get() + x as i32).clamp(160, 600))
        });
        let weak = Rc::downgrade(inner);
        let scroll = pane.scroll.clone();
        drag.connect_drag_end(move |_, _, _| {
            let Some(tracked) = weak.upgrade() else {
                return;
            };
            let widths = {
                let mut widths = tracked.widths.borrow_mut();
                if widths.len() <= index {
                    widths.resize(index + 1, PANE_WIDTH as u32);
                }
                widths[index] = scroll.width_request() as u32;
                widths.clone()
            };
            let callback = tracked.on_resize.borrow().clone();
            if let Some(callback) = callback {
                callback(widths);
            }
        });
        handle.add_controller(drag);
        inner.track.append(&handle);
    }
}

/// Where a click or Enter goes: the row's entry, handed to the window. The
/// handler is cloned out first, because opening a folder rebuilds the chain and
/// must not run while the list of handlers is borrowed.
fn open(inner: &Rc<Inner>, store: &gio::ListStore, position: u32) {
    let Some(entry) = entry_at(store, position) else {
        return;
    };
    let handler = inner.on_open.borrow().clone();
    if let Some(handler) = handler {
        handler(&entry);
    }
}

fn fire_up(inner: &Rc<Inner>) {
    let handler = inner.on_up.borrow().clone();
    if let Some(handler) = handler {
        handler();
    }
}

/// Run the selection handler. Cloned out first, like the other two: a handler
/// that greys a button out runs in the middle of a repaint, and one that
/// replaced the listing would do it through a borrowed handler list.
fn fire_selection(inner: &Rc<Inner>) {
    let handler = inner.on_selection.borrow().clone();
    if let Some(handler) = handler {
        handler();
    }
}

/// Focusing a pane makes it the keyboard's, so a column appearing on the right
/// does not steal the arrow keys from a pane the user is reading.
fn wire(pane: &Pane, inner: &Rc<Inner>) {
    let store = pane.store.clone();
    let handlers = Rc::downgrade(inner);
    pane.list.connect_activate(move |_list, position| {
        if let Some(inner) = handlers.upgrade() {
            open(&inner, &store, position);
        }
    });

    let focus = gtk::EventControllerFocus::new();
    let weak = Rc::downgrade(inner);
    let location = pane.location.clone();
    focus.connect_enter(move |_focus| {
        let Some(tracked) = weak.upgrade() else {
            return;
        };
        tracked.active.set(
            tracked
                .panes
                .borrow()
                .iter()
                .position(|pane| pane.location == location)
                .unwrap_or(0),
        );
        // Moving the keyboard into a different pane changes the row a command
        // would act on without changing any selection.
        fire_selection(&tracked);
    });
    pane.list.add_controller(focus);

    // Track the pane whose selection changed before notifying window actions.
    let weak = Rc::downgrade(inner);
    pane.selection
        .connect_selection_changed(move |selection, _, _| {
            let Some(tracked) = weak.upgrade() else {
                return;
            };
            if !selection.selection().is_empty() {
                let at = tracked
                    .panes
                    .borrow()
                    .iter()
                    .position(|p| p.selection == *selection);
                if let Some(at) = at {
                    tracked.active.set(at);
                }
            }
            fire_selection(&tracked);
            let pane = tracked
                .panes
                .borrow()
                .iter()
                .find(|p| p.selection == *selection)
                .cloned();
            if let Some(pane) = pane {
                if selection.selection().size() == 1
                    && !pane.pointer_down.get()
                    && pane.list.has_focus()
                    && navigable_at(&pane.store, selection.selection().minimum())
                {
                    let tracked = tracked.clone();
                    let store = pane.store.clone();
                    let selected = selection.selection().minimum();
                    glib::idle_add_local_once(move || open(&tracked, &store, selected));
                }
            }
        });
}

/// The keyboard. Captured before the focused list sees it, because the arrows
/// mean "move between columns" here and "move between rows" inside a pane, and
/// only the outer widget knows which of the two was pressed.
fn install_keys(inner: &Rc<Inner>) {
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let weak = Rc::downgrade(inner);
    keys.connect_key_pressed(move |_controller, key, _code, _modifiers| {
        let Some(tracked) = weak.upgrade() else {
            return Propagation::Proceed;
        };
        let active = tracked.panes.borrow().get(tracked.active.get()).cloned();
        let Some(pane) = active else {
            return Propagation::Proceed;
        };
        let selected = pane.selection.selection().minimum();
        match key {
            // Right means "go deeper" only for a folder; on a file it has to
            // stay free, or a file could never be passed over with the keyboard.
            gtk::gdk::Key::Right if navigable_at(&pane.store, selected) => {
                open(&tracked, &pane.store, selected);
                Propagation::Stop
            }
            gtk::gdk::Key::Return if entry_at(&pane.store, selected).is_some() => {
                open(&tracked, &pane.store, selected);
                Propagation::Stop
            }
            gtk::gdk::Key::Left | gtk::gdk::Key::BackSpace => {
                fire_up(&tracked);
                Propagation::Stop
            }
            gtk::gdk::Key::Down | gtk::gdk::Key::Up => {
                if pane.store.n_items() == 0 {
                    return Propagation::Proceed;
                }
                if selected == gtk::INVALID_LIST_POSITION {
                    pane.selection.select_item(0, true);
                }
                // The list moves within itself; this only made sure it has the
                // focus and has a row to move from.
                let _ = pane.list.grab_focus();
                Propagation::Proceed
            }
            _ => Propagation::Proceed,
        }
    });
    inner.scroll.add_controller(keys);
}

fn entry_at(store: &gio::ListStore, position: u32) -> Option<Entry> {
    if position == gtk::INVALID_LIST_POSITION {
        return None;
    }
    store
        .item(position)
        .and_then(|object| object.downcast::<Row>().ok())
        .map(|row| row.entry())
}

fn navigable_at(store: &gio::ListStore, position: u32) -> bool {
    entry_at(store, position).is_some_and(|entry| entry.navigable())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::tk;
    use std::path::PathBuf;
    use ufm_core::entry::{EntryFlags, EntryKind};

    fn location(name: &str) -> Location {
        Location::file(PathBuf::from(name))
    }

    fn entry(name: &str, kind: EntryKind) -> Entry {
        Entry {
            location: location(&format!("/home/u/{name}")),
            name: name.to_string(),
            kind,
            flags: EntryFlags::empty(),
            size: 4,
            allocated: None,
            modified: None,
            accessed: None,
            created: None,
            mode: None,
            uid: None,
            gid: None,
            mime: None,
            child_count: None,
            icon_key: kind.icon_name().to_string(),
        }
    }

    fn file(name: &str) -> Entry {
        entry(name, EntryKind::File)
    }

    fn columns() -> Columns {
        Columns::new(
            Arc::new(Readers::local_only()),
            SortKey::default(),
            false,
            Pipeline::new(),
        )
    }

    fn pending(columns: &Columns, path: &str) -> ReadId {
        columns
            .pane_for(&location(path))
            .and_then(|pane| *pane.waiting.borrow())
            .unwrap_or_else(ReadId::new)
    }

    fn done(columns: &Columns, path: &str, entries: Vec<Entry>) -> Event {
        Event::Finished {
            read: pending(columns, path),
            location: location(path),
            entries,
            hints: None,
        }
    }

    fn pane_at(index: usize, columns: &Columns) -> Rc<Pane> {
        columns
            .inner
            .panes
            .borrow()
            .get(index)
            .cloned()
            .expect("the pane")
    }

    #[test]
    fn multiple_selected_entries_remain_targets_after_a_context_click() {
        tk::ui(|| {
            let columns = columns();
            columns.show_chain(&location("/"));
            let pane = pane_at(0, &columns);
            paint(&pane, &[file("a"), file("b")]);
            pane.selection.select_item(0, false);
            pane.selection.select_item(1, false);
            let press = pane_press(
                columns.inner.clone(),
                location("/"),
                &pane.store,
                &pane.selection,
            );
            press(
                pane.list.upcast_ref(),
                popup::Target::Row {
                    position: 0,
                    in_current: true,
                },
                0.0,
                0.0,
            );
            assert_eq!(columns.selected().len(), 2);
        });
    }

    #[test]
    fn old_successes_and_failures_cannot_answer_a_new_column_read() {
        tk::ui(|| {
            let columns = columns();
            columns.show_chain(&location("/home/u"));
            let old = done(&columns, "/home/u", vec![file("old")]);
            let old_read = pending(&columns, "/home/u");
            columns.reload_one(&location("/home/u"));
            columns.apply(&old);
            columns.apply(&Event::Failed {
                read: old_read,
                location: location("/home/u"),
                message: "old failure".into(),
            });
            assert!(waiting(&columns, 2));
            assert_eq!(columns.pane_len(2), 0);
            columns.apply(&done(&columns, "/home/u", vec![file("current")]));
            assert_eq!(columns.pane_len(2), 1);
            assert!(!waiting(&columns, 2));
            columns.forget();
            columns.show_chain(&location("/home/u"));
            columns.apply(&old);
            assert_eq!(columns.pane_len(2), 0);
        });
    }

    #[test]
    fn a_chain_has_one_pane_per_component() {
        tk::ui(|| {
            let columns = columns();
            columns.show_chain(&location("/home/u/projects"));
            assert_eq!(
                columns.pane_locations(),
                vec![
                    location("/"),
                    location("/home"),
                    location("/home/u"),
                    location("/home/u/projects"),
                ]
            );
        });
    }

    #[test]
    fn a_deep_path_keeps_the_leaf_and_drops_the_root() {
        tk::ui(|| {
            let columns = columns();
            columns.show_chain(&location("/a/b/c/d/e/f/g"));
            let panes = columns.pane_locations();
            assert_eq!(panes.len(), MAX_PANES);
            assert_eq!(panes.last(), Some(&location("/a/b/c/d/e/f/g")));
            assert!(!panes.contains(&location("/")));
        });
    }

    #[test]
    fn a_virtual_location_is_one_pane() {
        tk::ui(|| {
            let columns = columns();
            columns.show_chain(&Location::computer());
            assert_eq!(columns.pane_locations(), vec![Location::computer()]);
        });
    }

    #[test]
    fn going_deeper_reuses_the_panes_already_shown() {
        tk::ui(|| {
            let columns = columns();
            columns.show_chain(&location("/home/u"));
            let before = columns.pane_widgets();
            columns.show_chain(&location("/home/u/projects"));
            let after = columns.pane_widgets();
            assert_eq!(after.len(), before.len() + 1);
            // The same widgets, not merely the same folders: a pane that was
            // rebuilt would have thrown its listing away.
            assert_eq!(after[..before.len()], before);
        });
    }

    #[test]
    fn going_up_drops_the_pane_we_came_from() {
        tk::ui(|| {
            let columns = columns();
            columns.show_chain(&location("/home/u/projects"));
            columns.show_chain(&location("/home/u"));
            assert_eq!(
                columns.pane_locations(),
                vec![location("/"), location("/home"), location("/home/u")]
            );
        });
    }

    #[test]
    fn a_listing_lands_in_the_pane_that_asked_for_it() {
        tk::ui(|| {
            let columns = columns();
            columns.show_chain(&location("/home/u"));
            assert_eq!(columns.pane_len(2), 0);
            columns.apply(&done(&columns, "/home/u", vec![file("a"), file("b")]));
            assert_eq!(columns.pane_len(2), 2);
            // A second delivery for the same folder is a stale read, and a
            // stale read must not replace what is on screen.
            columns.apply(&done(&columns, "/home/u", Vec::new()));
            assert_eq!(columns.pane_len(2), 2);
        });
    }

    #[test]
    fn the_deepest_column_can_be_filled_without_a_read() {
        tk::ui(|| {
            let columns = columns();
            columns.show_chain(&location("/home/u"));
            // Arriving at columns mode from another view: the window is not
            // reading the folder, so no event would ever arrive for the leaf.
            columns.fill_leaf(&location("/home/u"), &[file("a"), file("b"), file("c")]);
            assert_eq!(columns.pane_len(2), 3);
            // The rows are painted but the pane is still waiting, so a read
            // that was already running when the mode changed still gets to
            // replace them. That answer is fresher than the rows on screen.
            columns.apply(&done(&columns, "/home/u", vec![file("a"), file("b")]));
            assert_eq!(columns.pane_len(2), 2);
        });
    }

    #[test]
    fn filling_a_column_that_is_not_on_screen_changes_nothing() {
        tk::ui(|| {
            let columns = columns();
            columns.show_chain(&location("/home/u"));
            columns.fill_leaf(&location("/somewhere/else"), &[file("a")]);
            assert_eq!(columns.pane_len(2), 0);
        });
    }

    #[test]
    fn a_partial_listing_is_ignored() {
        tk::ui(|| {
            let columns = columns();
            columns.show_chain(&location("/home/u"));
            columns.apply(&Event::Batch {
                read: ReadId::new(),
                location: location("/home/u"),
                entries: vec![file("a")],
            });
            assert_eq!(columns.pane_len(2), 0);
        });
    }

    #[test]
    fn a_listing_for_a_folder_not_on_screen_changes_nothing() {
        tk::ui(|| {
            let columns = columns();
            columns.show_chain(&location("/home/u"));
            columns.apply(&done(&columns, "/elsewhere", vec![file("a")]));
            columns.apply(&Event::Failed {
                read: ReadId::new(),
                location: location("/elsewhere"),
                message: "gone".to_string(),
            });
            for index in 0..columns.pane_locations().len() {
                assert_eq!(columns.pane_len(index), 0);
            }
        });
    }

    #[test]
    fn re_sorting_uses_the_cached_listing() {
        tk::ui(|| {
            let columns = columns();
            columns.show_chain(&location("/home/u"));
            columns.apply(&done(&columns, "/home/u", vec![file("a"), file("b")]));
            columns.resort(SortKey {
                descending: true,
                ..SortKey::default()
            });
            // Reordered in place rather than emptied waiting for a re-read.
            assert_eq!(columns.pane_len(2), 2);
            let names: Vec<String> = pane_at(2, &columns)
                .entries
                .borrow()
                .iter()
                .map(Row::name)
                .collect();
            assert_eq!(names, vec!["b", "a"]);
        });
    }

    #[test]
    fn the_folder_filter_only_touches_the_pane_it_names() {
        tk::ui(|| {
            let columns = columns();
            columns.show_chain(&location("/home/u"));
            for index in 0..columns.pane_locations().len() {
                *pane_at(index, &columns).entries.borrow_mut() =
                    Row::rows(vec![file("a"), file("b")]);
            }
            columns.set_filter(&location("/home/u"), &[file("a")]);
            assert_eq!(columns.pane_len(2), 1);
            assert_eq!(columns.pane_len(1), 0);
            // Filtering painted one row but left the listing it was applied to,
            // so clearing the filter puts both rows back without a re-read.
            assert_eq!(pane_at(2, &columns).entries.borrow().len(), 2);
        });
    }

    #[test]
    fn a_failure_names_itself_on_the_pane() {
        tk::ui(|| {
            let columns = columns();
            columns.show_chain(&location("/home/u"));
            columns.apply(&Event::Failed {
                read: pending(&columns, "/home/u"),
                location: location("/home/u"),
                message: "Permission denied".to_string(),
            });
            let widget = columns.pane_widgets().pop().expect("the leaf pane");
            assert_eq!(widget.tooltip_text().as_deref(), Some("Permission denied"));
        });
    }

    /// Every pane of a settled chain: each one has been given a listing, so none
    /// of them is waiting. Returns the panes' folders, which is what `done` needs.
    fn settle(columns: &Columns) -> Vec<Location> {
        let locations = columns.pane_locations();
        for location in &locations {
            columns.apply(&done(
                columns,
                &location.as_path().expect("a folder").display().to_string(),
                vec![file("a"), file("b")],
            ));
        }
        locations
    }

    fn waiting(columns: &Columns, index: usize) -> bool {
        pane_at(index, columns).waiting.borrow().is_some()
    }

    #[test]
    fn the_leaf_waits_for_a_listing_the_window_is_reading() {
        tk::ui(|| {
            let columns = columns();
            columns.show_chain(&location("/home/u"));
            settle(&columns);
            assert!(!waiting(&columns, 2));
            // The window re-reads the folder in its title bar for its own rows; the
            // leaf holds those same rows and has to be told to expect them.
            columns.expect_leaf(ReadId::new());
            assert!(waiting(&columns, 2));
            // Marking is not reading: the pane keeps painting what it had, so the
            // column does not blink empty while the window's read is on its way.
            assert_eq!(columns.pane_len(2), 2);
            columns.apply(&done(&columns, "/home/u", vec![file("a")]));
            assert_eq!(columns.pane_len(2), 1);
            assert!(!waiting(&columns, 2));
        });
    }

    #[test]
    fn one_pane_can_be_re_read_without_the_others() {
        tk::ui(|| {
            let columns = columns();
            columns.show_chain(&location("/home/u"));
            settle(&columns);
            // A change reported for one parent column must not implicate its
            // neighbours: only the pane showing that folder is marked.
            columns.reload_one(&location("/home"));
            assert!(waiting(&columns, 1));
            assert!(!waiting(&columns, 0));
            assert!(!waiting(&columns, 2));
            // A folder that is not a pane here is not this chain's business, and
            // must not leave a pane waiting for a listing that will never come.
            columns.reload_one(&location("/tmp"));
            assert!(!waiting(&columns, 0));
            assert!(!waiting(&columns, 2));
        });
    }

    #[test]
    fn opening_a_row_reports_the_entry_it_names() {
        tk::ui(|| {
            let columns = columns();
            let seen = Rc::new(RefCell::new(Vec::new()));
            let tracker = Rc::clone(&seen);
            columns.on_open(move |entry| tracker.borrow_mut().push(entry.name.clone()));
            let store = gio::ListStore::new::<Row>();
            store.extend_from_slice(&Row::rows(vec![file("notes")]));
            open(&columns.inner, &store, 0);
            assert_eq!(*seen.borrow(), vec!["notes".to_string()]);
            // A position past the end is not an error, just nothing pressed.
            open(&columns.inner, &store, 9);
            assert_eq!(seen.borrow().len(), 1);
        });
    }

    #[test]
    fn only_a_folder_opens_to_the_right() {
        tk::ui(|| {
            let _columns = columns();
            let store = gio::ListStore::new::<Row>();
            store.extend_from_slice(&Row::rows(vec![
                file("notes"),
                entry("src", EntryKind::Directory),
            ]));
            assert!(!navigable_at(&store, 0));
            assert!(navigable_at(&store, 1));
            assert!(!navigable_at(&store, gtk::INVALID_LIST_POSITION));
        });
    }

    #[test]
    fn without_a_handle_no_pane_is_read_but_the_chain_still_shows() {
        tk::ui(|| {
            let columns = columns();
            columns.show_chain(&location("/home/u/projects"));
            assert_eq!(columns.pane_locations().len(), 4);
            assert!(columns.inner.handle.borrow().is_none());
        });
    }
}
