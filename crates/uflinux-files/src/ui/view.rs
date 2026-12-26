//! The view modes, over one model.
//!
//! Grid and list are two widgets stacked in a [`gtk::Stack`] and pointed at the
//! same [`gio::ListStore`] of [`Row`]s, so switching modes is a stack transition
//! and not a re-read: a folder is listed once per navigation however often the
//! user presses <kbd>Ctrl</kbd>+1. Columns mode reuses this widget for each pane
//! (see [`super::columns`]).
//!
//! The store is always in display order. [`ufm_core::sort::sort_entries`] runs
//! once, on the thread that read the directory, which is cheaper than a live
//! `GtkSortListModel` over twenty thousand rows and keeps the model a plain
//! array. The list view is deliberately given no sorter, because a second order
//! on top of ours would disagree with the grid and with the column panes, and a
//! model position would stop being a view position. The headers are ours instead
//! (see [`View::install_headers`]), which is also where the sort arrow comes
//! from.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::StatusPage;
// `adw::prelude::*` is `gtk::prelude::*` again plus the adw traits, and the
// traits we need (`StatusPageExt`) are already reachable through the inherent
// methods of the returned types, so the gtk prelude stays the only glob here.
use gtk::prelude::*;
use gtk::{gio, pango};

use ufm_core::config::ViewMode;
use ufm_core::entry::{Entry, EntryFlags};
use ufm_core::sort::{SortField, SortKey, sort_entries};

use super::popup::{self, ContextHandler, Listeners};
use super::row::{Row, format_items};
use super::thumb::Pipeline;

/// Icon size in grid and columns mode. Small enough that a 512 px pane fits
/// three icons, which is what keeps a Miller-column view usable.
pub const GRID_ICON: i32 = 64;
/// Icon size in list mode, where a row is one line tall.
pub const LIST_ICON: i32 = 16;

/// Resolve regular theme artwork at a color-capable size, then scale to the row.
/// Some themes intentionally supply monochrome artwork for their 16px names.
pub(super) fn regular_icon(image: &gtk::Image, name: &str, size: i32) {
    if let Some(icon) = super::folders::icon(name).or_else(|| super::filetypes::icon(name)) {
        image.set_from_gicon(&icon);
        image.set_pixel_size(size);
        return;
    }
    let theme = gtk::IconTheme::for_display(&image.display());
    let paintable = theme.lookup_icon(
        name,
        &["text-x-generic"],
        size.max(32),
        image.scale_factor(),
        image.direction(),
        gtk::IconLookupFlags::FORCE_REGULAR,
    );
    image.set_paintable(Some(&paintable));
    image.set_pixel_size(size);
}

/// Which column of the list view a factory renders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Column {
    Name,
    Size,
    Kind,
    Modified,
}

impl Column {
    const ALL: [Self; 4] = [Self::Name, Self::Size, Self::Kind, Self::Modified];

    fn title(self) -> &'static str {
        match self {
            Self::Name => "Name",
            Self::Size => "Size",
            Self::Kind => "Type",
            Self::Modified => "Modified",
        }
    }

    /// The only column that carries the icon, and the one that expands.
    fn is_name(self) -> bool {
        self == Self::Name
    }

    fn field(self) -> SortField {
        match self {
            Self::Name => SortField::Name,
            Self::Size => SortField::Size,
            Self::Kind => SortField::Kind,
            Self::Modified => SortField::Modified,
        }
    }
}

/// What the status bar says: how much is shown, and how much of it is picked.
struct Status {
    labels: RefCell<Vec<gtk::Label>>,
    shown: Cell<usize>,
    selected: Cell<usize>,
    /// A line to say instead of the count, for the presentation beside this one
    /// that has no rows of its own. See [`View::set_status`].
    said: RefCell<Option<String>>,
    /// The presentation shown over the rows when there are none, and the one
    /// button it may carry. The page's title is the same text the status bar
    /// carries, so `report` writes it to both.
    empty: RefCell<Option<(StatusPage, gtk::Button)>>,
}

impl Status {
    fn new() -> Self {
        Self {
            labels: RefCell::new(Vec::new()),
            shown: Cell::new(0),
            selected: Cell::new(0),
            said: RefCell::new(None),
            empty: RefCell::new(None),
        }
    }

    fn report(&self) {
        let text = self.said.borrow().clone().unwrap_or_else(|| {
            let shown = self.shown.get();
            let selected = self.selected.get();
            if selected > 0 {
                crate::trn(
                    "{count} item selected out of {shown}",
                    "{count} items selected out of {shown}",
                    selected,
                )
                .replace("{shown}", &ufm_core::regional::number(shown as f64, 0))
            } else if shown == 0 {
                crate::tr("Empty folder")
            } else {
                format_items(u64::try_from(shown).unwrap_or(u64::MAX))
            }
        });
        if let Some((page, button)) = self.empty.borrow().as_ref() {
            page.set_visible(self.shown.get() == 0);
            // The page's title is the whole message, so it is the same string the
            // status bar gets. StatusPage wraps and centres it for us.
            page.set_title(&text);
            // The empty illustration passes pointer events to the underlying
            // folder. Actionable error/search pages still handle button clicks.
            // Which button the page carries is decided by what the line says, and the
            // comparison has to be in the language the line was written in: a
            // translated status text never starts with the English words, and a search
            // page that lost its way out is worse in every language but this one.
            let action = if text == crate::tr("No matches. Clear the search to show all items.") {
                Some((crate::tr("Clear Search"), "win.clear-search"))
            } else if text == crate::tr("Could not load this location. Press F5 to retry.") {
                Some((crate::tr("Retry"), "win.refresh"))
            } else {
                None
            };
            page.set_can_target(action.is_some());
            button.set_visible(action.is_some());
            if let Some((label, action)) = action {
                button.set_label(label.as_str());
                button.set_action_name(Some(action));
            }
        }
        for label in self.labels.borrow().iter() {
            label.set_text(&text);
        }
    }
}

type Activators = Rc<RefCell<Vec<Rc<dyn Fn(&Row)>>>>;
type Headers = Rc<RefCell<Vec<(Column, gtk::Button)>>>;
type Selections = Rc<RefCell<Vec<Rc<dyn Fn()>>>>;

/// The widget that shows one folder, in whichever mode is active.
pub struct View {
    root: gtk::Overlay,
    stack: gtk::Stack,
    store: gio::ListStore,
    selection: gtk::SelectionModel,
    grid: gtk::GridView,
    list: gtk::ColumnView,
    icon_size: Rc<IconCells>,
    mode: Cell<ViewMode>,
    suspended: Cell<Option<f64>>,
    compact: Cell<bool>,
    key: RefCell<SortKey>,
    activators: Activators,
    status: Rc<Status>,
    headers: Headers,
    selections: Selections,
    contexts: Listeners,
    thumbs: Pipeline,
}

impl View {
    #[must_use]
    pub fn new(key: SortKey, thumbs: Pipeline) -> Self {
        Self::with_selection(key, thumbs, true)
    }

    pub(super) fn with_selection(key: SortKey, thumbs: Pipeline, multiple: bool) -> Self {
        let store = gio::ListStore::new::<Row>();
        let selection: gtk::SelectionModel = if multiple {
            gtk::MultiSelection::new(Some(store.clone())).upcast()
        } else {
            gtk::SingleSelection::builder()
                .model(&store)
                .autoselect(false)
                .can_unselect(true)
                .build()
                .upcast()
        };
        let icon_size = Rc::new(IconCells::new(GRID_ICON));
        let contexts = Listeners::new();
        // A right-click on a row that is not the selected one selects it first, so
        // that the menu is built from the row under the pointer. A row already in a
        // multi-selection is left alone: collapsing three selected rows to the one
        // the pointer happened to be over would quietly change what Trash does.
        let on_press: ContextHandler = {
            let report = contexts.handler();
            let store = store.clone();
            let selection = selection.clone();
            Rc::new(move |widget, target, x, y| {
                if let popup::Target::Row { position, .. } = target
                    && position < store.n_items()
                    && !selection.is_selected(position)
                {
                    selection.select_item(position, true);
                }
                report(widget, target, x, y);
            })
        };

        let grid = gtk::GridView::new(
            Some(selection.clone()),
            Some(grid_factory(
                Rc::clone(&icon_size),
                thumbs.clone(),
                &on_press,
            )),
        );
        grid.set_single_click_activate(false);
        grid.set_enable_rubberband(multiple);
        // GTK preallocates rows based on this bound even in narrow panes.
        grid.set_max_columns(6);
        grid.add_css_class("ufm-grid");

        let list = gtk::ColumnView::new(None::<gtk::MultiSelection>);
        list.set_enable_rubberband(multiple);
        list.set_show_row_separators(false);
        list.set_show_column_separators(false);
        list.set_reorderable(false);
        list.add_css_class("ufm-list");
        for column in Column::ALL {
            let widget = gtk::ColumnViewColumn::new(
                Some(column.title()),
                Some(list_factory(
                    column,
                    Rc::clone(&icon_size),
                    thumbs.clone(),
                    &on_press,
                )),
            );
            widget.set_expand(column.is_name());
            widget.set_resizable(true);
            if !column.is_name() {
                widget.set_fixed_width(110);
            }
            list.append_column(&widget);
        }

        let stack = gtk::Stack::new();
        let grid_scroll = gtk::ScrolledWindow::new();
        grid_scroll.set_child(Some(&grid));
        let list_scroll = gtk::ScrolledWindow::new();
        list_scroll.set_child(Some(&list));
        let adaptive = adw::BreakpointBin::new();
        use adw::prelude::BreakpointBinExt;
        adaptive.set_child(Some(&list_scroll));
        adaptive.set_size_request(160, 100);
        for (limit, hidden) in [(620, vec![2]), (490, vec![2, 3]), (340, vec![1, 2, 3])] {
            let bp = adw::Breakpoint::new(
                adw::BreakpointCondition::parse(&format!("max-width: {limit}sp")).unwrap(),
            );
            for index in hidden {
                if let Some(col) = list.columns().item(index) {
                    bp.add_setter(&col, "visible", Some(&false.to_value()));
                }
            }
            adaptive.add_breakpoint(bp);
        }
        // GridView sizes its recycling pool from max-columns. Reserve only
        // enough cells for the viewport, including before the first allocation.
        let grid_bin = adw::BreakpointBin::new();
        grid_bin.set_size_request(160, 100);
        grid_bin.set_child(Some(&grid_scroll));
        for (limit, cap) in [(636, 8u32), (848, 10), (1060, 12), (1272, 16), (1696, 24)] {
            let breakpoint = adw::Breakpoint::new(
                adw::BreakpointCondition::parse(&format!("min-width: {limit}px")).unwrap(),
            );
            breakpoint.add_setter(&grid, "max-columns", Some(&cap.to_value()));
            grid_bin.add_breakpoint(breakpoint);
        }
        stack.add_named(&grid_bin, Some("grid"));
        stack.add_named(&adaptive, Some("list"));
        stack.set_hexpand(true);
        stack.set_vexpand(true);

        let root = gtk::Overlay::new();
        root.set_child(Some(&stack));
        // The empty/error presentation is an overlay rather than a third page of
        // the stack because `set_mode` owns the stack's visible child: a status
        // page added as a sibling of "grid" and "list" would be switched away by
        // the next mode change, and the rule for showing it ("nothing is shown")
        // has nothing to do with which presentation is in use.
        let empty_button = gtk::Button::new();
        empty_button.set_visible(false);
        empty_button.set_halign(gtk::Align::Center);
        let empty = StatusPage::builder()
            .icon_name("folder-symbolic")
            .title(crate::tr("Loading…"))
            .child(&empty_button)
            .build();
        empty.add_controller(popup::background(&on_press, true));
        root.add_overlay(&empty);
        let status = Rc::new(Status::new());
        *status.empty.borrow_mut() = Some((empty, empty_button));
        let view = Self {
            root,
            stack,
            store,
            selection,
            grid,
            list,
            icon_size,
            mode: Cell::new(ViewMode::Grid),
            suspended: Cell::new(None),
            compact: Cell::new(false),
            key: RefCell::new(key),
            activators: Rc::new(RefCell::new(Vec::new())),
            status,
            headers: Rc::new(RefCell::new(Vec::new())),
            selections: Rc::new(RefCell::new(Vec::new())),
            contexts,
            thumbs,
        };
        // Right-click below the last row is a click on the folder, and both
        // presentations need it: a grid has empty space beside its columns as
        // well as below them. Either one is showing the folder the window is in,
        // which is what makes the folder-level rows safe to offer.
        view.grid.add_controller(popup::background(&on_press, true));
        view.list.add_controller(popup::background(&on_press, true));
        view.wire_activate();
        view.wire_selection();
        view
    }

    /// The widget to put in the window's content area.
    #[must_use]
    pub fn widget(&self) -> &gtk::Overlay {
        &self.root
    }

    /// React to the user opening a folder or activating a file.
    pub fn on_activate<F: Fn(&Row) + 'static>(&self, f: F) {
        self.activators.borrow_mut().push(Rc::new(f));
    }

    /// React to the selection changing, or to the rows it points into being
    /// replaced. The window uses this for the one command whose availability
    /// depends on what the selected row *is* rather than merely on there being
    /// one, which no amount of clipboard bookkeeping can predict.
    pub fn on_selection<F: Fn() + 'static>(&self, f: F) {
        self.selections.borrow_mut().push(Rc::new(f));
    }

    /// React to a right-click, on a row or on the folder behind the rows. See
    /// [`super::popup`] for how a row is identified.
    pub fn on_context<F>(&self, f: F)
    where
        F: Fn(&gtk::Widget, popup::Target, f64, f64) + 'static,
    {
        self.contexts.push(f);
    }

    /// Replace the whole listing. Called once per navigation, and again when a
    /// watch event says the folder changed. The entries arrive sorted; sorting
    /// here as well would be a second pass over a list that can be large.
    /// Hidden tabs already retain the full sorted listing in the window state.
    /// Keep only the overview sample until presentation, unless a selection
    /// would be lost. Other callers, including the picker, keep their model.
    pub(super) fn set_listing(&self, entries: Vec<Entry>) {
        let count = entries.len();
        if self.suspended.get().is_some() && self.selected_count() == 0 && count > 128 {
            self.set_entries(entries.into_iter().take(32).collect());
            self.compact.set(true);
            self.status.shown.set(count);
            self.status.report();
        } else {
            self.set_entries(entries);
        }
    }

    pub(super) fn compact_hidden(&self) {
        if self.suspended.get().is_some() && self.selected_count() == 0 && self.len() > 128 {
            self.store
                .splice(32, self.store.n_items() - 32, &[] as &[Row]);
            self.compact.set(true);
        }
    }

    pub(super) fn restore_listing(&self, listing: impl FnOnce() -> Vec<Entry>) {
        if self.compact.replace(false) {
            let mut entries = listing();
            sort_entries(&mut entries, *self.key.borrow());
            self.set_entries(entries);
        }
    }

    pub fn set_entries(&self, entries: Vec<Entry>) {
        self.compact.set(false);
        let selected = self.selected();
        let rows = Row::rows(entries);
        self.status.shown.set(rows.len());
        self.status.selected.set(0);
        // Rows the view is itself showing, so the count describes them again. An
        // override belongs to a presentation with no rows, and lasts exactly as
        // long as that presentation is on screen.
        *self.status.said.borrow_mut() = None;
        self.store.splice(0, self.store.n_items(), &rows);
        self.restore_selection(&selected);
        self.status.report();
        // Replacing the rows can change what the selection means without any
        // signal saying so: a splice that leaves a selected position in place
        // points it at a different row, or at no row at all.
        fire_selection(&self.selections);
    }

    /// Append one batch of a streaming read, so a large folder paints its first
    /// screenful before the read finishes.
    pub fn push_batch(&self, entries: &[Entry]) {
        if self.suspended.get().is_some() {
            return;
        }
        let rows = Row::rows(entries.to_vec());
        self.status.shown.set(self.len() + rows.len());
        *self.status.said.borrow_mut() = None;
        self.store.extend_from_slice(&rows);
        self.status.report();
    }

    /// Say `line` in the status bar instead of a row count, until the view is
    /// given rows of its own.
    ///
    /// The My Computer cards are not rows, and a view holding six of them while
    /// the bar reads "Empty folder" is a bar that contradicts the window. Passing
    /// `None` asks for the count back, which is what any folder read does by
    /// itself through [`View::set_entries`].
    pub fn set_status(&self, line: Option<&str>) {
        *self.status.said.borrow_mut() = line.map(str::to_string);
        self.status.report();
    }

    pub(super) fn set_sort_key(&self, key: SortKey) {
        *self.key.borrow_mut() = key;
        self.paint_headers();
    }

    /// Re-order the rows already on screen without touching the disk.
    pub fn resort(&self, key: SortKey) {
        let selected = self.selected();
        *self.key.borrow_mut() = key;
        let mut entries: Vec<Entry> = self
            .store
            .iter::<Row>()
            .filter_map(Result::ok)
            .map(|row| row.entry())
            .collect();
        sort_entries(&mut entries, key);
        let rows = Row::rows(entries);
        self.store.splice(0, self.store.n_items(), &rows);
        self.restore_selection(&selected);
        self.paint_headers();
    }

    pub(super) fn restore_selection(&self, entries: &[Entry]) {
        let selected: std::collections::HashSet<_> =
            entries.iter().map(|entry| &entry.location).collect();
        self.selection.unselect_all();
        if selected.is_empty() {
            return;
        }
        for position in 0..self.store.n_items() {
            if self
                .row_at(position)
                .is_some_and(|row| row.with(|entry| selected.contains(&entry.location)))
            {
                self.selection.select_item(position, false);
            }
        }
    }

    #[must_use]
    pub fn sort_key(&self) -> SortKey {
        *self.key.borrow()
    }

    /// Show one of the three modes. Columns mode is a different widget, owned by
    /// the window and built from views like this one; it shows the list
    /// presentation here so a view used as a pane is consistent with itself.
    pub fn set_mode(&self, mode: ViewMode) {
        self.set_mode_at(
            mode,
            if mode == ViewMode::Grid {
                GRID_ICON
            } else {
                LIST_ICON
            },
        );
    }

    pub fn set_mode_at(&self, mode: ViewMode, size: i32) {
        self.mode.set(mode);
        self.sync_models();
        match mode {
            ViewMode::Grid => self.stack.set_visible_child_name("grid"),
            ViewMode::List | ViewMode::Columns => self.stack.set_visible_child_name("list"),
        }
        self.set_icon_size(size);
    }

    // Keep selection and rows in the model. Only visible presentations need
    // GTK's pool of cell widgets, event controllers and thumbnail bindings.
    fn sync_models(&self) {
        let selection = &self.selection;
        let visible = self.suspended.get().is_none();
        let grid = (visible && self.mode.get() == ViewMode::Grid).then_some(selection);
        let list = (visible && self.mode.get() == ViewMode::List).then_some(selection);
        if self.grid.model().as_ref() != grid {
            self.grid.set_model(grid);
        }
        if self.list.model().as_ref() != list {
            self.list.set_model(list);
        }
    }

    pub(super) fn scroll_adjustment(&self) -> Option<gtk::Adjustment> {
        if self.mode.get() == ViewMode::Grid {
            self.grid.vadjustment()
        } else {
            self.list.vadjustment()
        }
    }

    pub fn set_presented(&self, visible: bool) -> bool {
        if visible == self.suspended.get().is_none() {
            return false;
        }
        let adjustment = self.scroll_adjustment();
        if !visible {
            self.suspended
                .set(Some(adjustment.map_or(0., |a| a.value())));
            self.sync_models();
            return false;
        }
        let offset = self.suspended.take().unwrap_or_default();
        self.sync_models();
        if offset > 0.
            && let Some(adj) = adjustment
        {
            self.root.add_tick_callback(move |_, _| {
                adj.set_value(offset);
                gtk::glib::ControlFlow::Break
            });
        }
        true
    }

    pub fn overview_thumbnail(&self, open: bool) {
        if self.suspended.get().is_none() {
            return;
        }
        if !open {
            self.sync_models();
            return;
        }
        // The overview only needs a small sample of a background listing.
        let slice = gtk::SliceListModel::new(Some(self.store.clone()), 0, 32);
        let sample = gtk::NoSelection::new(Some(slice));
        match self.mode.get() {
            ViewMode::Grid => self.grid.set_model(Some(&sample)),
            ViewMode::List => self.list.set_model(Some(&sample)),
            ViewMode::Columns => {}
        }
    }

    #[must_use]
    pub fn mode(&self) -> ViewMode {
        self.mode.get()
    }

    pub fn set_icon_size(&self, size: i32) {
        if self.icon_size.size.replace(size.clamp(16, 256)) == size.clamp(16, 256) {
            return;
        }
        self.rebind();
    }

    /// Ask the factories to bind the rows already in the model again, without
    /// reading the folder a second time. Used when something a factory reads has
    /// changed — a thumbnail setting, an icon size — and the rows themselves have
    /// not.
    pub fn rebind(&self) {
        self.icon_size.refresh(&self.thumbs);
    }

    /// Re-apply the star list to the rows already on screen and draw them again.
    ///
    /// A star is not a fact the filesystem holds, so re-reading the folder cannot
    /// settle it and the rows have to be updated where they stand. The listings
    /// the window keeps are stamped by the caller, which owns them; this covers
    /// the model, whose rows are the ones actually drawn.
    pub fn restamp(&self, starred: &ufm_core::Starred) {
        for row in self.store.iter::<Row>().filter_map(Result::ok) {
            row.restamp(starred);
        }
        self.rebind();
    }

    #[must_use]
    pub fn selected(&self) -> Vec<Entry> {
        self.selected_rows().iter().map(Row::entry).collect()
    }

    #[must_use]
    pub fn selected_rows(&self) -> Vec<Row> {
        let bits = self.selection.selection();
        (0..bits.size() as u32)
            .filter_map(|i| self.row_at(bits.nth(i)))
            .collect()
    }
    pub fn selected_count(&self) -> usize {
        self.selection.selection().size() as usize
    }
    pub fn step(&self, next: bool) {
        let bits = self.selection.selection();
        if bits.is_empty() {
            return;
        }
        let pos = if next {
            bits.minimum().saturating_add(1)
        } else {
            bits.minimum().saturating_sub(1)
        };
        if pos < self.store.n_items() {
            self.select_position(pos);
        }
    }

    #[must_use]
    pub(super) fn rows(&self) -> Vec<Row> {
        self.store.iter::<Row>().filter_map(Result::ok).collect()
    }

    pub fn row_at(&self, position: u32) -> Option<Row> {
        self.store
            .item(position)
            .and_then(|object| object.downcast::<Row>().ok())
    }

    pub fn focus_listing(&self) {
        if self.mode.get() == ViewMode::Grid {
            self.grid.grab_focus();
        } else {
            self.list.grab_focus();
        }
    }

    pub fn select_first(&self) {
        if self.store.n_items() > 0 {
            self.selection.select_item(0, true);
        }
    }

    pub(super) fn clear_selection(&self) {
        if let Some(single) = self.selection.downcast_ref::<gtk::SingleSelection>() {
            single.set_selected(gtk::INVALID_LIST_POSITION);
        } else {
            self.selection.unselect_all();
        }
    }

    pub fn select_position(&self, position: u32) {
        self.selection.select_item(position, true);
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.store.n_items() == 0
    }

    #[must_use]
    pub fn len(&self) -> usize {
        usize::try_from(self.store.n_items()).unwrap_or(usize::MAX)
    }

    /// A label that shows "N items" or "M of N selected", for the status bar.
    /// The view owns the text so header and status bar cannot disagree.
    #[must_use]
    pub fn status_label(&self) -> gtk::Label {
        let label = gtk::Label::new(None);
        label.add_css_class("ufm-status");
        label.set_accessible_role(gtk::AccessibleRole::Status);
        self.status.labels.borrow_mut().push(label.clone());
        self.status.report();
        label
    }

    /// Draw our own column headers. GTK's defaults would show a sort indicator
    /// for a sorter the view does not have, so the headers are buttons that
    /// report the column the user clicked and the arrow is drawn from the key
    /// the view actually sorted by.
    pub fn install_headers(&self, on_sort: impl Fn(SortKey) + 'static) {
        let factory = gtk::SignalListItemFactory::new();
        let headers = Rc::clone(&self.headers);
        let key = self.key.clone();
        // One `Rc` per header: the factory runs once per column, and a plain
        // closure would be moved into the first one and missed by the rest.
        let on_sort = Rc::new(on_sort);
        factory.connect_setup(move |_factory, object| {
            let Some(item) = object.downcast_ref::<gtk::ListItem>() else {
                return;
            };
            let Some(column) = item
                .item()
                .and_then(|o| o.downcast::<gtk::ColumnViewColumn>().ok())
            else {
                return;
            };
            let Some(column) = Column::ALL
                .into_iter()
                .find(|c| column.title().as_deref() == Some(c.title()))
            else {
                return;
            };
            let button = gtk::Button::with_label(column.title());
            button.add_css_class("ufm-header");
            button.set_can_focus(true);
            let headers = Rc::clone(&headers);
            let key = key.clone();
            let on_sort = Rc::clone(&on_sort);
            button.connect_clicked(move |_button| {
                let mut key = key.borrow_mut();
                key.descending = if key.field == column.field() {
                    !key.descending
                } else {
                    false
                };
                key.field = column.field();
                let value = *key;
                drop(key);
                on_sort(value);
            });
            headers.borrow_mut().push((column, button.clone()));
            item.set_child(Some(&button));
        });
        self.list.set_header_factory(Some(&factory));
        self.paint_headers();
    }

    fn paint_headers(&self) {
        let key = *self.key.borrow();
        for (column, button) in self.headers.borrow().iter() {
            let active = column.field() == key.field;
            button.set_label(&format!(
                "{}{}",
                column.title(),
                if active {
                    if key.descending {
                        " \u{25bc}"
                    } else {
                        " \u{25b2}"
                    }
                } else {
                    ""
                }
            ));
            button.add_css_class("ufm-header-active");
            if !active {
                button.remove_css_class("ufm-header-active");
            }
        }
    }

    fn wire_activate(&self) {
        let handlers = Rc::clone(&self.activators);
        let store = self.store.clone();
        self.grid.connect_activate(move |_view, position| {
            if let Some(row) = store
                .item(position)
                .and_then(|object| object.downcast::<Row>().ok())
            {
                fire(&handlers, &row);
            }
        });

        let handlers = Rc::clone(&self.activators);
        let store = self.store.clone();
        self.list.connect_activate(move |_view, position| {
            // A model position, not a view position. That holds only because
            // the view has no sorter of its own, which is the point of sorting
            // here instead.
            if let Some(row) = store
                .item(position)
                .and_then(|object| object.downcast::<Row>().ok())
            {
                fire(&handlers, &row);
            }
        });
    }

    fn wire_selection(&self) {
        let status = Rc::clone(&self.status);
        let selections = Rc::clone(&self.selections);
        self.selection
            .connect_selection_changed(move |selection, _, _| {
                status.selected.set(selection.selection().size() as usize);
                status.report();
                fire_selection(&selections);
            });
    }
}

/// Run the activate handlers against one row. The list is cloned out first: a
/// handler that navigates replaces the listing, and it must not be called while
/// the list of handlers is borrowed.
fn fire(handlers: &Activators, row: &Row) {
    let cloned: Vec<_> = handlers.borrow().iter().map(Rc::clone).collect();
    for handler in cloned {
        handler(row);
    }
}

/// Run the selection handlers. Same clone-before-calling rule as [`fire`]: a
/// handler that changes a button's sensitivity runs while the model is still
/// being repainted, and one that replaced the listing would replace it through a
/// borrowed handler list.
fn fire_selection(handlers: &Selections) {
    let cloned: Vec<_> = handlers.borrow().iter().map(Rc::clone).collect();
    for handler in cloned {
        handler();
    }
}

/// GTK can retain an identical row through a model splice. Refresh bound
/// name cells directly so zooming never invalidates selection or scroll state.
pub(super) struct IconCells {
    pub(super) size: Cell<i32>,
    items: RefCell<Vec<glib::WeakRef<gtk::ListItem>>>,
}

impl IconCells {
    pub(super) fn new(size: i32) -> Self {
        Self {
            size: Cell::new(size),
            items: RefCell::default(),
        }
    }

    fn get(&self) -> i32 {
        self.size.get()
    }

    fn track(&self, item: &gtk::ListItem) {
        let mut items = self.items.borrow_mut();
        if items.len() == items.capacity() {
            items.retain(|weak| weak.upgrade().is_some());
        }
        items.push(item.downgrade());
    }

    pub(super) fn refresh(&self, thumbs: &Pipeline) {
        self.items.borrow_mut().retain(|weak| {
            let Some(item) = weak.upgrade() else {
                return false;
            };
            if let Some(row) = item.item().and_downcast::<Row>() {
                self.paint(&item, &row, thumbs);
            }
            true
        });
    }

    fn watch(self: &Rc<Self>, item: &gtk::ListItem, image: &gtk::Image, thumbs: &Pipeline) {
        let weak = item.downgrade();
        let size = Rc::clone(self);
        let pipeline = thumbs.clone();
        image.connect_map(move |_| {
            if let Some(item) = weak.upgrade()
                && let Some(row) = item.item().and_downcast::<Row>()
            {
                size.paint(&item, &row, &pipeline);
            }
        });
        let pipeline = thumbs.clone();
        image.connect_unmap(move |image| {
            pipeline.cancel(image);
            image.clear();
        });
    }

    fn paint(&self, item: &gtk::ListItem, row: &Row, thumbs: &Pipeline) {
        let Some(cell) = item.child() else { return };
        let found = parts(Some(&cell));
        let size = self.get();
        if cell.has_css_class("ufm-cell") {
            cell.set_width_request(106.max(size + 16));
        }
        if let Some(image) = found.icon {
            if let Some(icon) = row.with(|e| {
                e.flags
                    .contains(EntryFlags::APPLICATION)
                    .then(|| e.icon_key.clone())
            }) {
                thumbs.cancel(&image);
                super::applications::icon(&image, &icon, size);
            } else {
                regular_icon(&image, &row.icon_name(), size);
                if image.is_mapped() {
                    thumbs.request(&image, row, size);
                } else {
                    thumbs.cancel(&image);
                }
            }
        }
        if let Some(label) = found.label {
            label.set_text(&row.display_name());
            label.set_tooltip_text(Some(&row.name()));
        }
        paint_badge(found.star.as_ref(), row, size);
        if row.with(|e| super::clipboard::is_cut(&e.location)) {
            cell.add_css_class("ufm-cut");
        } else {
            cell.remove_css_class("ufm-cut");
        }
    }
}

fn cancel_on_unbind(factory: &gtk::SignalListItemFactory, thumbs: &Pipeline) {
    let pending = thumbs.clone();
    factory.connect_unbind(move |_, object| {
        if let Some(item) = object.downcast_ref::<gtk::ListItem>()
            && let Some(cell) = item.child()
            && let Some(image) = parts(Some(&cell)).icon
        {
            pending.cancel(&image);
            image.clear();
        }
    });
}

/// Grid and columns mode: icon above a wrapped name, centred.
///
/// Shared with the column panes so that a folder looks the same in the grid and
/// in a Miller column, and so there is one factory to keep correct.
pub(super) fn grid_factory(
    icon_size: Rc<IconCells>,
    thumbs: Pipeline,
    on_press: &ContextHandler,
) -> gtk::SignalListItemFactory {
    let factory = gtk::SignalListItemFactory::new();
    let size = Rc::clone(&icon_size);
    let on_press = Rc::clone(on_press);
    let watch = thumbs.clone();
    cancel_on_unbind(&factory, &thumbs);
    factory.connect_setup(move |_factory, object| {
        let Some(item) = object.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let cell = gtk::Box::new(gtk::Orientation::Vertical, 4);
        size.track(item);
        cell.add_css_class("ufm-cell");
        cell.set_width_request(106);
        let image = gtk::Image::new();
        image.set_pixel_size(size.get());
        size.watch(item, &image, &watch);
        image.set_halign(gtk::Align::Center);
        let icon = star_overlay(&image, size.get());
        let label = name_label();
        label.set_justify(gtk::Justification::Center);
        label.set_xalign(0.5);
        // The overlay rather than the image is what sits in the cell, so the
        // centring has to stay on the image: an overlay sizes itself to its
        // child and passes the child's alignment on.
        icon.set_halign(gtk::Align::Center);
        cell.append(&icon);
        cell.append(&label);
        item.set_child(Some(&cell));
        popup::attach(&cell, item, true, &on_press);
        super::dnd::cell(&cell, item);
    });
    factory.connect_bind(move |_factory, object| {
        let Some(item) = object.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let Some(row) = item.item().and_then(|object| object.downcast::<Row>().ok()) else {
            return;
        };
        icon_size.paint(item, &row, &thumbs);
    });
    factory
}

/// Compact horizontal rows for the Miller presentation.
pub(super) fn column_factory(
    size: Rc<IconCells>,
    thumbs: Pipeline,
    on_press: &ContextHandler,
) -> gtk::SignalListItemFactory {
    let factory = list_factory(Column::Name, size, thumbs, on_press);
    factory.connect_bind(|_, object| {
        let Some(item) = object.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let Some(row) = item.item().and_then(|o| o.downcast::<Row>().ok()) else {
            return;
        };
        if let Some(cell) = item.child().and_then(|w| w.downcast::<gtk::Box>().ok()) {
            if let Some(old) = cell.last_child().filter(|w| w.has_css_class("ufm-chevron")) {
                cell.remove(&old);
            }
            let arrow = gtk::Image::from_icon_name("go-next-symbolic");
            arrow.add_css_class("ufm-chevron");
            arrow.set_visible(row.with(|e| e.kind.is_dir()));
            cell.append(&arrow);
        }
    });
    factory
}

/// The icon of a row, with a star laid over its corner.
///
/// An overlay rather than a box because the star belongs to the icon and not
/// beside it: a row's height is set by the icon, and a sibling in a box would
/// make a starred cell taller than its neighbours in the same grid.
fn star_overlay(image: &gtk::Image, size: i32) -> gtk::Overlay {
    let icon = gtk::Overlay::new();
    icon.set_child(Some(image));
    icon.add_overlay(&star_badge(size));
    icon
}

/// The star drawn over the corner of a row's icon, hidden until the row turns
/// out to be starred.
///
/// Decorative, so it is kept out of the accessibility tree: the row's name is
/// what a screen reader should say, and a second node in front of every name
/// would be noise. The `ufm-starred` class is what tells [`parts`] which image
/// is the badge and which is the icon.
fn star_badge(icon_size: i32) -> gtk::Image {
    let badge = gtk::Image::from_icon_name("starred-symbolic");
    badge.add_css_class("ufm-starred");
    badge.set_halign(gtk::Align::End);
    badge.set_valign(gtk::Align::Start);
    badge.set_pixel_size(badge_size(icon_size));
    badge.set_visible(false);
    badge.set_accessible_role(gtk::AccessibleRole::Presentation);
    badge.update_state(&[gtk::accessible::State::Hidden(true)]);
    badge
}

/// How big the star is next to an icon of a given size. A third of the icon,
/// with a floor: at the list mode's 16 px the badge would otherwise be a few
/// pixels of noise, and a star nobody can read is worse than no star at all.
fn badge_size(icon_size: i32) -> i32 {
    icon_size.saturating_div(3).clamp(12, 20)
}

/// Show the badge on a starred row and hide it again on every other row, so a
/// recycled cell cannot keep a star that belongs to a row it no longer shows.
fn paint_badge(badge: Option<&gtk::Image>, row: &Row, icon_size: i32) {
    let Some(badge) = badge else { return };
    let starred = row.with(|entry| entry.flags.contains(EntryFlags::STARRED));
    if let Some(overlay) = badge.parent().and_downcast::<gtk::Overlay>() {
        let linked = row.with(|entry| {
            !entry.flags.contains(EntryFlags::APPLICATION)
                && entry
                    .flags
                    .intersects(EntryFlags::SYMLINK | EntryFlags::SHORTCUT)
        });
        let emblem = badge.next_sibling().and_downcast::<gtk::Image>();
        if linked || emblem.is_some() {
            let emblem = emblem.unwrap_or_else(|| {
                let image = gtk::Image::from_icon_name("emblem-symbolic-link");
                image.add_css_class("ufm-link");
                image.set_halign(gtk::Align::Start);
                image.set_valign(gtk::Align::End);
                image.set_accessible_role(gtk::AccessibleRole::Presentation);
                overlay.add_overlay(&image);
                image
            });
            emblem.set_pixel_size(badge_size(icon_size));
            emblem.set_visible(linked);
        }
    }
    badge.set_pixel_size(badge_size(icon_size));
    badge.set_visible(starred);
    // The state travels with the visibility. A widget that is drawn and calls
    // itself hidden is a worse answer than one that says nothing, and the state
    // set at construction would otherwise be a claim about a row from before
    // this cell was recycled onto the one it now shows.
    badge.update_state(&[gtk::accessible::State::Hidden(!starred)]);
}

/// List mode: one column of the table.
fn list_factory(
    column: Column,
    icon_size: Rc<IconCells>,
    thumbs: Pipeline,
    on_press: &ContextHandler,
) -> gtk::SignalListItemFactory {
    let factory = gtk::SignalListItemFactory::new();
    let size = Rc::clone(&icon_size);
    let on_press = Rc::clone(on_press);
    let watch = thumbs.clone();
    cancel_on_unbind(&factory, &thumbs);
    factory.connect_setup(move |_factory, object| {
        let Some(item) = object.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let label = name_label();
        label.remove_css_class("ufm-name");
        label.add_css_class(if column.is_name() {
            "ufm-name"
        } else {
            "ufm-meta"
        });
        label.set_xalign(if column == Column::Size { 1.0 } else { 0.0 });
        label.set_lines(1);
        label.set_wrap(false);
        label.set_max_width_chars(if column.is_name() { 80 } else { 18 });
        label.set_hexpand(column.is_name());
        // Every column carries the gesture, not just the name: a right-click on
        // a size or a date is still a right-click on that row.
        let cell: gtk::Widget = if column.is_name() {
            size.track(item);
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            row.add_css_class("ufm-row");
            let image = gtk::Image::new();
            image.set_pixel_size(size.get());
            size.watch(item, &image, &watch);
            row.append(&star_overlay(&image, size.get()));
            row.append(&label);
            row.upcast()
        } else {
            label.upcast()
        };
        item.set_child(Some(&cell));
        popup::attach(&cell, item, true, &on_press);
        super::dnd::cell(&cell, item);
    });
    factory.connect_bind(move |_factory, object| {
        let Some(item) = object.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let Some(row) = item.item().and_then(|object| object.downcast::<Row>().ok()) else {
            return;
        };
        let text = match column {
            Column::Name => return icon_size.paint(item, &row, &thumbs),
            Column::Size => row.size_label(),
            Column::Kind => row.kind_label(),
            Column::Modified => row.modified_label(),
        };
        if let Some(label) = item.child().and_downcast::<gtk::Label>() {
            label.set_text(&text);
        }
    });
    factory
}

/// A two-line, ellipsised, wrapping name label.
pub(super) fn name_label() -> gtk::Label {
    let label = gtk::Label::new(None);
    label.set_wrap(true);
    label.set_lines(2);
    label.set_wrap_mode(pango::WrapMode::WordChar);
    label.set_ellipsize(pango::EllipsizeMode::End);
    label.set_max_width_chars(24);
    label.add_css_class("ufm-name");
    label.set_has_tooltip(true);
    label.connect_query_tooltip(|label, _, _, _, tooltip| {
        if label.layout().is_ellipsized() {
            tooltip.set_text(Some(&label.text()));
            true
        } else {
            false
        }
    });
    label
}

/// The widgets a bind handler needs inside the widget a setup handler built.
///
/// Three of them rather than two because a cell now holds two images, and
/// picking the wrong one would draw a star over a folder icon or a folder icon
/// over a star.
pub(super) struct Parts {
    pub(super) icon: Option<gtk::Image>,
    label: Option<gtk::Label>,
    star: Option<gtk::Image>,
}

/// Find the icon, the name and the star inside the widget a setup handler built,
/// by looking at its children. Cheaper than per-row object data, and it keeps
/// the factories free of `unsafe`, which the object-data API needs.
///
/// The badge is told apart from the icon by its css class rather than by order:
/// an overlay's children are the icon and then the badge, but a handler that
/// relies on that breaks the moment either of the two is wrapped in something
/// else.
pub(super) fn parts(child: Option<&gtk::Widget>) -> Parts {
    let mut found = Parts {
        icon: None,
        label: None,
        star: None,
    };
    let mut candidates: Vec<gtk::Widget> = child.into_iter().cloned().collect();
    while let Some(widget) = candidates.pop() {
        if let Some(picture) = widget.downcast_ref::<gtk::Image>() {
            if widget.has_css_class("ufm-chevron") || widget.has_css_class("ufm-link") {
                continue;
            } else if widget.has_css_class("ufm-starred") {
                found.star = Some(picture.clone());
            } else {
                found.icon = Some(picture.clone());
            }
        } else if let Some(text) = widget.downcast_ref::<gtk::Label>() {
            found.label = Some(text.clone());
        } else {
            // The children model says its items are plain `GObject`s, so they
            // have to be downcast one by one rather than iterated as widgets.
            candidates.extend(
                widget
                    .observe_children()
                    .snapshot()
                    .into_iter()
                    .filter_map(|object| object.downcast::<gtk::Widget>().ok()),
            );
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::tk;
    use std::path::PathBuf;
    use ufm_core::entry::{EntryFlags, EntryKind};

    fn entry(name: &str, kind: EntryKind) -> Entry {
        Entry {
            location: ufm_core::Location::file(PathBuf::from("/tmp").join(name)),
            name: name.to_string(),
            kind,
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
            icon_key: kind.icon_name().to_string(),
        }
    }

    #[test]
    fn both_presentations_allow_area_selection() {
        tk::ui(|| {
            let view = View::new(SortKey::default(), Pipeline::new());
            assert!(view.grid.enables_rubberband());
            assert!(view.list.enables_rubberband());
        });
    }

    #[test]
    fn every_column_has_a_title_and_a_distinct_sort_field() {
        let mut fields: Vec<_> = Vec::new();
        for column in Column::ALL {
            assert!(!column.title().is_empty());
            assert_eq!(column.is_name(), column.field() == SortField::Name);
            fields.push(column.field());
        }
        for (index, field) in fields.iter().enumerate() {
            assert!(
                !fields[..index].contains(field),
                "column {} sorts like an earlier one",
                Column::ALL[index].title()
            );
        }
        assert_eq!(fields.len(), Column::ALL.len());
    }

    #[test]
    fn a_view_starts_empty() {
        tk::ui(|| {
            let view = View::new(SortKey::default(), Pipeline::new());
            assert!(view.is_empty());
            assert_eq!(view.len(), 0);
            assert_eq!(view.selected_count(), 0);
            assert!(!view.sort_key().descending);
        });
    }

    #[test]
    fn a_listing_is_shown_in_the_order_it_arrived() {
        tk::ui(|| {
            let view = View::new(SortKey::default(), Pipeline::new());
            view.set_entries(vec![
                entry("zebra", EntryKind::File),
                entry("Docs", EntryKind::Directory),
            ]);
            assert_eq!(view.len(), 2);
            assert_eq!(view.row_at(0).expect("row").name(), "zebra");
        });
    }

    #[test]
    fn hidden_tabs_restore_large_listings_without_losing_a_selection() {
        tk::ui(|| {
            let view = View::new(SortKey::default(), Pipeline::new());
            let listing = || {
                (0..150)
                    .map(|n| entry(&format!("item{n:03}"), EntryKind::File))
                    .collect::<Vec<_>>()
            };
            view.set_listing(listing());
            view.set_presented(false);
            view.compact_hidden();
            assert!(view.len() < 150);
            view.set_listing(listing());
            assert_eq!(view.status.shown.get(), 150);
            view.restore_listing(listing);
            view.set_presented(true);
            assert_eq!(view.len(), 150);
            view.select_position(149);
            view.set_presented(false);
            view.compact_hidden();
            view.set_listing(listing());
            view.restore_listing(|| panic!("selected rows must stay loaded"));
            assert_eq!(view.selected()[0].name, "item149");
        });
    }

    #[test]
    fn selection_tracks_identity_after_refresh_sort_and_removal() {
        tk::ui(|| {
            let view = View::new(SortKey::default(), Pipeline::new());
            view.set_entries(vec![
                entry("a", EntryKind::File),
                entry("b", EntryKind::File),
            ]);
            view.selection.select_item(1, true);
            view.set_entries(vec![
                entry("new", EntryKind::File),
                entry("a", EntryKind::File),
                entry("b", EntryKind::File),
            ]);
            assert_eq!(view.selected()[0].name, "b");
            view.resort(SortKey {
                descending: true,
                ..SortKey::default()
            });
            assert_eq!(view.selected()[0].name, "b");
            view.set_entries(vec![entry("a", EntryKind::File)]);
            assert!(view.selected().is_empty());
        });
    }

    #[test]
    fn resorting_reorders_the_rows_it_already_holds() {
        tk::ui(|| {
            let view = View::new(SortKey::default(), Pipeline::new());
            view.set_entries(vec![
                entry("a", EntryKind::File),
                entry("bb", EntryKind::File),
                entry("ccc", EntryKind::File),
            ]);
            view.resort(SortKey {
                field: SortField::Name,
                descending: true,
                folders_first: false,
            });
            assert_eq!(view.row_at(0).expect("row").name(), "ccc");
            assert!(view.sort_key().descending);
        });
    }

    #[test]
    fn a_batch_appends_without_replacing() {
        tk::ui(|| {
            let view = View::new(SortKey::default(), Pipeline::new());
            view.push_batch(&[entry("one", EntryKind::File)]);
            view.push_batch(&[entry("two", EntryKind::File)]);
            assert_eq!(view.len(), 2);
        });
    }

    #[test]
    fn selection_is_reported_as_entries() {
        tk::ui(|| {
            let view = View::new(SortKey::default(), Pipeline::new());
            view.set_entries(vec![
                entry("a", EntryKind::File),
                entry("b", EntryKind::File),
            ]);
            view.select_first();
            assert_eq!(view.selected_count(), 1);
            assert_eq!(view.selected()[0].name, "a");
        });
    }

    #[test]
    fn replacing_a_listing_clears_the_selection() {
        tk::ui(|| {
            let view = View::new(SortKey::default(), Pipeline::new());
            view.set_entries(vec![entry("a", EntryKind::File)]);
            view.select_first();
            assert_eq!(view.selected_count(), 1);
            view.set_entries(vec![entry("b", EntryKind::File)]);
            assert_eq!(view.selected_count(), 0);
        });
    }

    #[test]
    fn the_status_label_counts_and_reports_selection() {
        tk::ui(|| {
            let view = View::new(SortKey::default(), Pipeline::new());
            let label = view.status_label();
            view.set_entries(vec![
                entry("a", EntryKind::File),
                entry("b", EntryKind::File),
            ]);
            assert_eq!(label.text(), "2 items");
            view.select_first();
            assert_eq!(label.text(), "1 item selected out of 2");
            view.set_entries(vec![]);
            assert_eq!(label.text(), "Empty folder");
        });
    }

    #[test]
    fn one_item_is_one_item_not_one_items() {
        tk::ui(|| {
            let view = View::new(SortKey::default(), Pipeline::new());
            let label = view.status_label();
            view.set_entries(vec![entry("a", EntryKind::File)]);
            assert_eq!(label.text(), "1 item");
        });
    }

    #[test]
    fn parts_finds_the_widgets_a_factory_built() {
        tk::ui(|| {
            let cell = gtk::Box::new(gtk::Orientation::Vertical, 0);
            let image = gtk::Image::new();
            let label = name_label();
            cell.append(&image);
            cell.append(&label);
            let found = parts(Some(&cell.upcast::<gtk::Widget>()));
            assert!(found.icon.is_some_and(|i| i == image));
            assert!(found.label.is_some_and(|l| l == label));
            assert!(found.star.is_none());
        });
    }

    #[test]
    fn parts_keeps_the_star_from_being_taken_for_the_icon() {
        tk::ui(|| {
            // The shape the factories actually build: an overlay holding the icon
            // and the badge, inside the cell beside the name.
            let cell = gtk::Box::new(gtk::Orientation::Vertical, 0);
            let image = gtk::Image::new();
            let badge = star_badge(64);
            let icon = gtk::Overlay::new();
            icon.set_child(Some(&image));
            icon.add_overlay(&badge);
            let label = name_label();
            cell.append(&icon);
            cell.append(&label);
            let found = parts(Some(&cell.upcast::<gtk::Widget>()));
            assert!(found.icon.is_some_and(|i| i == image));
            assert!(found.star.is_some_and(|s| s == badge));
            assert!(found.label.is_some_and(|l| l == label));
        });
    }

    #[test]
    fn parts_tolerates_a_row_with_no_child() {
        tk::ui(|| {
            let found = parts(None);
            assert!(found.icon.is_none());
            assert!(found.label.is_none());
            assert!(found.star.is_none());
        });
    }

    #[test]
    fn switching_modes_shows_the_matching_child_and_icon_size() {
        tk::ui(|| {
            let view = View::new(SortKey::default(), Pipeline::new());
            view.set_mode(ViewMode::List);
            assert_eq!(view.mode(), ViewMode::List);
            assert_eq!(view.icon_size.get(), LIST_ICON);
            view.set_mode(ViewMode::Grid);
            assert_eq!(view.icon_size.get(), GRID_ICON);
        });
    }
}
