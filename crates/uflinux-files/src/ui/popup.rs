//! The right-click menu, and the hit-testing needed to know where it belongs.
//!
//! The shared `ufm_menu` crate builds the rows for Files and desktop icons.
//! This module handles GTK input, positioning and rendering.
//!
//! A context menu has to know which row the
//! pointer was over, and neither `GtkListView` nor `GtkColumnView` says so in a
//! way this binding can call: `gtk_list_view_compute_item_for_point()` has no
//! binding in gtk4-rs 0.10, and the wrappers for a row (`GtkListItem`,
//! `GtkColumnViewCell`) are not widgets, so [`gtk::Widget::pick`] cannot report
//! one and walking up from a picked widget cannot reach one either. So the row
//! is identified from *inside* the row instead. Every cell the factories build
//! carries a right-click gesture ([`attach`]) which reads its own item's position
//! when it fires — at press time rather than setup time, because cells are
//! recycled and a position remembered at setup goes stale. Menus over empty space
//! come from a second gesture on the list widget itself ([`background`]), which
//! runs in the bubble phase once a cell has had the chance to claim the press.
//!
//! The menu itself is one [`Popup`] per window, reused: its model is swapped for
//! each opening, and because it is parented to the window its `win.` rows resolve
//! against the window's own actions, greying out exactly where the header menu
//! and the keyboard do.

use std::cell::RefCell;
use std::rc::Rc;

use gtk::prelude::*;
use gtk::{gio, glib};
#[cfg(test)]
use ufm_core::entry::Entry;

/// Where a context-menu press landed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// The pointer was over the row at this position in the list being clicked.
    ///
    /// `in_current` says whether that list is showing the folder the window is
    /// currently in. In the grid and the list view it always is; in a Miller
    /// column it is only the deepest pane, and the difference decides whether the
    /// folder-level rows may be offered at all.
    Row { position: u32, in_current: bool },
    /// The pointer was over the folder itself, below or beside the rows.
    Background { in_current: bool },
}

impl Target {
    /// The row position, when the press was on one.
    #[must_use]
    pub fn position(self) -> Option<u32> {
        match self {
            Self::Row { position, .. } => Some(position),
            Self::Background { .. } => None,
        }
    }

    /// Whether the press happened in the folder the window is in.
    #[must_use]
    pub fn in_current(self) -> bool {
        match self {
            Self::Row { in_current, .. } | Self::Background { in_current } => in_current,
        }
    }
}

/// What a presentation calls when a context-menu press happens: the widget that
/// was clicked, the row it landed on, and the coordinates of the press inside
/// that widget.
pub type ContextHandler = Rc<dyn Fn(&gtk::Widget, Target, f64, f64)>;

/// Every subscriber to one list's context presses. Each cell takes a cheap clone
/// of the same list, so adding a factory for another column costs nothing beyond
/// the closure it already needed.
#[derive(Clone, Default)]
pub struct Listeners(Rc<RefCell<Vec<ContextHandler>>>);

impl Listeners {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Subscribe to the next context presses. Handlers run in the order they were
    /// added; a handler added while a press is being dispatched waits for the
    /// next one, which is what makes it safe to subscribe from a handler.
    pub fn push<F>(&self, f: F)
    where
        F: Fn(&gtk::Widget, Target, f64, f64) + 'static,
    {
        self.0.borrow_mut().push(Rc::new(f));
    }

    /// The callback a cell gesture should carry: one allocation per cell, one
    /// shared list behind all of them.
    #[must_use]
    pub fn handler(&self) -> ContextHandler {
        let shared = Rc::clone(&self.0);
        Rc::new(move |widget, target, x, y| {
            // Cloned out first, so a handler may add or drop listeners without
            // tripping the borrow this iteration holds.
            let listeners = shared.borrow().clone();
            for listener in listeners {
                listener(widget, target, x, y);
            }
        })
    }
}

impl std::fmt::Debug for Listeners {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Listeners")
            .field("listeners", &self.0.borrow().len())
            .finish()
    }
}

/// Put the right-click gesture on one cell of a list. The row is read from the
/// item when the press happens, not when the cell was built.
///
/// `in_current` says whether this list is showing the folder the window is in —
/// see [`Target::Row`].
pub fn attach(
    cell: &impl IsA<gtk::Widget>,
    item: &gtk::ListItem,
    in_current: bool,
    on_press: &ContextHandler,
) {
    let gesture = gtk::GestureClick::new();
    gesture.set_button(3);
    let on_press = Rc::clone(on_press);
    gesture.set_propagation_phase(gtk::PropagationPhase::Capture);
    let weak = item.downgrade();
    gesture.connect_pressed(move |controller, n_press, x, y| {
        if n_press != 1 {
            return;
        }
        let (Some(item), Some(widget)) = (weak.upgrade(), controller.widget()) else {
            return;
        };
        controller.set_state(gtk::EventSequenceState::Claimed);
        let target = Target::Row {
            position: item.position(),
            in_current,
        };
        on_press(&widget, target, x, y);
    });
    cell.add_controller(gesture);
}

/// The gesture that catches a right-click on the folder itself, over the empty
/// space below or beside the rows. Added to the list widget, where it sees every
/// press; it reports only the ones no row claimed. See [`Target::Background`] for
/// `in_current`.
#[must_use]
pub fn background(on_press: &ContextHandler, in_current: bool) -> gtk::GestureClick {
    let gesture = gtk::GestureClick::new();
    gesture.set_button(3);
    let on_press = Rc::clone(on_press);
    gesture.connect_pressed(move |controller, n_press, x, y| {
        if n_press != 1 {
            return;
        }
        let Some(widget) = controller.widget() else {
            return;
        };
        // Row gestures claim their sequence before this bubble handler. Internal
        // list children also occupy blank space, including the empty status page.
        controller.set_state(gtk::EventSequenceState::Claimed);
        on_press(&widget, Target::Background { in_current }, x, y);
    });
    gesture
}

pub use ufm_menu::popup::*;

/// The labels of a menu model, grouped as drawn. For tests and for the
/// accessibility check: a flat list would pass even with the grouping lost.
/// Generic over the model so that a [`gio::Menu`] can be handed straight back.
#[must_use]
pub fn sections(model: &impl IsA<gio::MenuModel>) -> Vec<Vec<String>> {
    let model = model.upcast_ref();
    (0..model.n_items())
        .map(|index| match model.item_link(index, "section") {
            Some(section) => labels(&section),
            None => vec![label_of(model, index).unwrap_or_default()],
        })
        .collect()
}

/// Every row of a menu, flat, with the target each one carries. The sidebar's
/// menu is read back this way: a label alone would pass even if the URI that says
/// *which* bookmark to rename had been dropped on the way into the model.
#[must_use]
pub fn targets(model: &impl IsA<gio::MenuModel>) -> Vec<(String, Option<String>)> {
    let model = model.upcast_ref();
    (0..model.n_items())
        .flat_map(|index| match model.item_link(index, "section") {
            Some(section) => flat(&section),
            None => vec![(label_of(model, index).unwrap_or_default(), None)],
        })
        .collect()
}

fn flat(model: &impl IsA<gio::MenuModel>) -> Vec<(String, Option<String>)> {
    let model = model.upcast_ref();
    (0..model.n_items())
        .map(|index| {
            (
                label_of(model, index).unwrap_or_default(),
                model
                    .item_attribute_value(index, "target", Some(glib::VariantTy::STRING))
                    .and_then(|value| value.str().map(str::to_string)),
            )
        })
        .collect()
}

fn labels(model: &impl IsA<gio::MenuModel>) -> Vec<String> {
    let model = model.upcast_ref();
    (0..model.n_items())
        .filter_map(|index| label_of(model, index))
        .collect()
}

fn label_of(model: &gio::MenuModel, index: i32) -> Option<String> {
    model
        .item_attribute_value(index, "label", Some(glib::VariantTy::STRING))
        .and_then(|value| value.str().map(str::to_string))
}

/// The window's context menu. One per window, built once, reused: what changes
/// between openings is the model.
#[derive(Debug, Clone)]
pub struct Popup {
    menu: gtk::PopoverMenu,
    pending: Rc<RefCell<Option<glib::SourceId>>>,
}

impl Popup {
    /// Build the window's context menu. Parenting it to the window is what makes
    /// `win.` resolve against that window's actions, and it goes through
    /// [`gtk::Widget::set_parent`] because the binding has no setter for a
    /// popover's `parent` property.
    #[must_use]
    pub fn install(window: &gtk::ApplicationWindow) -> Rc<Self> {
        let menu =
            gtk::PopoverMenu::from_model_full(&gio::Menu::new(), gtk::PopoverMenuFlags::SLIDING);
        menu.add_css_class("ufm-context-menu");
        menu.set_parent(window);
        menu.set_has_arrow(false);
        let weak = menu.downgrade();
        window.connect_close_request(move |_| {
            if let Some(menu) = weak.upgrade()
                && menu.parent().is_some()
            {
                menu.popdown();
                menu.unparent();
            }
            glib::Propagation::Proceed
        });
        Rc::new(Self {
            menu,
            pending: Rc::default(),
        })
    }

    #[must_use]
    pub fn is_visible(&self) -> bool {
        self.menu.is_visible()
    }

    /// Close it. Opening a menu over another row closes the old one on its own;
    /// this is for the points where the menu would otherwise go stale — after
    /// navigation, or when a row activates.
    pub(super) fn detach(&self) {
        self.hide();
        if self.menu.parent().is_some() {
            self.menu.unparent();
        }
    }
    pub fn hide(&self) {
        if let Some(id) = self.pending.take() {
            id.remove();
        }
        self.menu.popdown();
    }

    /// The rows the menu is currently offering, grouped as drawn. Empty before
    /// the first opening.
    #[must_use]
    pub fn rows(&self) -> Vec<Vec<String>> {
        self.menu
            .menu_model()
            .map_or_else(Vec::new, |model| sections(&model))
    }

    /// The rows the menu is offering, with the target each one carries. For a menu
    /// built from [`MenuRow`], where the target is half the row: a label with no
    /// URI would rename some bookmark, and which one is the question the row
    /// exists to answer.
    #[must_use]
    pub fn targeted(&self) -> Vec<(String, Option<String>)> {
        self.menu
            .menu_model()
            .map_or_else(Vec::new, |model| targets(&model))
    }

    /// Open the menu with `rows`, pointing at `spot` — the widget the press
    /// landed on and the coordinates inside it — or at the focused widget when
    /// there is no pointer to follow.
    ///
    /// Swapping the model while a popover is open leaves the old geometry behind,
    /// so it is closed first even when it does not look open.
    #[cfg(test)]
    pub fn show(
        &self,
        window: &gtk::ApplicationWindow,
        rows: &[Command],
        spot: Option<(&gtk::Widget, f64, f64)>,
    ) {
        self.show_model(window, &model(rows), spot);
    }

    pub fn show_model(
        &self,
        window: &gtk::ApplicationWindow,
        model: &gio::Menu,
        spot: Option<(&gtk::Widget, f64, f64)>,
    ) {
        self.hide();
        if model.n_items() == 0 {
            return;
        }
        self.menu.set_menu_model(Some(model));
        self.menu.set_visible_submenu(Some("main"));
        // Anchor the leading corner to the pointer. GTK can flip or slide
        // the surface at a monitor edge. Finish all model changes before map.
        self.menu.set_position(gtk::PositionType::Bottom);
        self.menu.set_halign(if spot.is_some() {
            gtk::Align::Start
        } else {
            gtk::Align::Center
        });
        self.menu
            .set_pointing_to(pointing_to(window, spot).as_ref());
        // GTK adds the section separators in an idle callback. Map once,
        // after their height is known, so the last row fits on the first frame.
        let menu = self.menu.downgrade();
        let pending = self.pending.clone();
        let id = glib::idle_add_local_once(move || {
            pending.take();
            if let Some(menu) = menu.upgrade()
                && menu.parent().is_some_and(|p| p.is_mapped())
            {
                show_row_icons(menu.upcast_ref());
                menu.popup();
            }
        });
        self.pending.replace(Some(id));
    }

    /// Open the menu with rows that carry their own target. The same popover, for
    /// the same reasons — one menu per window means one menu to close, and
    /// `win.` still resolves against this window's actions.
    ///
    /// The sidebar's menu is the only caller: its rows name a bookmark rather than
    /// a selection, so they cannot be [`Command`]s.
    pub fn show_rows(
        &self,
        window: &gtk::ApplicationWindow,
        rows: &[MenuRow],
        spot: Option<(&gtk::Widget, f64, f64)>,
    ) {
        self.show_model(window, &model_for(rows), spot);
    }
}

/// Where to point the menu. With a press, that is the press, translated into
/// window coordinates. Without one — the keyboard — the focused widget's own
/// bounds, which `compute_bounds()` already reports in window coordinates, so no
/// pointer is needed at all.
fn pointing_to(
    window: &gtk::ApplicationWindow,
    spot: Option<(&gtk::Widget, f64, f64)>,
) -> Option<gtk::gdk::Rectangle> {
    let (x, y) = if let Some((widget, x, y)) = spot {
        let at = gtk::graphene::Point::new(x as f32, y as f32);
        let point = widget.compute_point(window, &at)?;
        (f64::from(point.x()), f64::from(point.y()))
    } else {
        // Qualified because an `ApplicationWindow` answers `focus` to both
        // `GtkWindowExt` and `RootExt`; the window's own answer is the one
        // that reports focus inside this window's own focusable tree.
        let focus = GtkWindowExt::focus(window)?;
        let bounds = focus.compute_bounds(window)?;
        let corners = bounds.vertices();
        let from = corners[0].to_float();
        let to = corners[2].to_float();
        (
            f64::from(from[0] + (to[0] - from[0]) / 2.0),
            f64::from(from[1] + (to[1] - from[1]) / 2.0),
        )
    };
    Some(gtk::gdk::Rectangle::new(
        x.round() as i32,
        y.round() as i32,
        1,
        1,
    ))
}

/// GTK hides the GMenu icon on labelled rows. Reveal only the existing
/// menu-item images before layout. GTK still owns activation and navigation.
pub(super) fn show_row_icons(widget: &gtk::Widget) {
    let row = widget.accessible_role() == gtk::AccessibleRole::MenuItem;
    let mut child = widget.first_child();
    while let Some(w) = child {
        child = w.next_sibling();
        if row
            && let Some(image) = w.downcast_ref::<gtk::Image>()
            && image.gicon().is_some()
        {
            image.set_margin_end(10);
            image.set_visible(true);
        } else {
            show_row_icons(&w);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::tk;
    use std::path::PathBuf;
    use ufm_core::Location;
    use ufm_core::entry::{EntryFlags, EntryKind};

    fn kinded(name: &str, kind: EntryKind) -> Entry {
        Entry {
            location: Location::file(PathBuf::from("/tmp/t/tree").join(name)),
            name: name.to_string(),
            kind,
            flags: EntryFlags::WRITABLE,
            size: 4,
            allocated: None,
            modified: None,
            accessed: None,
            created: None,
            mode: Some(0o644),
            uid: None,
            gid: None,
            mime: None,
            child_count: None,
            icon_key: kind.icon_name().to_string(),
        }
    }

    fn file(name: &str) -> Entry {
        kinded(name, EntryKind::File)
    }

    fn folder(name: &str) -> Entry {
        kinded(name, EntryKind::Directory)
    }

    fn archive(name: &str) -> Entry {
        kinded(name, EntryKind::Archive)
    }

    /// A press in the folder the window is showing, which is where a menu is
    /// usually opened. Nothing on the clipboard, and the row selected is a folder,
    /// which is entered rather than opened.
    const HERE: Scope = Scope {
        in_current: true,
        extracting: false,
        openable: false,
        pastable: false,
        starred: false,
        bookmarked: false,
    };

    /// A press in one of the older Miller columns.
    const THERE: Scope = Scope {
        in_current: false,
        extracting: false,
        openable: false,
        pastable: false,
        starred: false,
        bookmarked: false,
    };

    #[test]
    fn selection_menu_uses_vertical_sections_and_symbolic_icons() {
        fn check_icons(model: &gio::MenuModel) {
            assert!(model.n_items() > 0);
            for i in 0..model.n_items() {
                assert!(
                    model
                        .item_attribute_value(i, "display-hint", None)
                        .is_none()
                );
                if let Some(section) = model.item_link(i, "section") {
                    check_icons(&section);
                    continue;
                }
                let icon = model
                    .item_attribute_value(i, "icon", None)
                    .expect("row icon");
                assert!(icon.to_string().contains("-symbolic"));
                if let Some(submenu) = model.item_link(i, "submenu") {
                    check_icons(&submenu);
                }
            }
        }
        let menu = compact(&[folder("Documents")], HERE, false, true);
        assert_eq!(
            sections(&menu),
            vec![
                vec![
                    "Open",
                    "Open in Terminal",
                    "Open in New Tab",
                    "Open in Other Pane"
                ],
                vec!["Cut", "Copy", "Star"],
                vec!["Rename", "Move to Trash", "More Actions"],
                vec!["Properties"],
            ]
        );
        let starred = Scope {
            starred: true,
            ..HERE
        };
        let multiple = compact(&[file("one"), file("two")], starred, false, true);
        assert_eq!(sections(&multiple)[0], ["Cut", "Copy", "Unstar"]);
        for model in [
            menu,
            multiple,
            compact(
                &[],
                Scope {
                    pastable: true,
                    ..HERE
                },
                false,
                false,
            ),
            compact(&[], HERE, true, false),
            compact(&[file("one")], HERE, true, false),
            compact(
                &[archive("example.zip")],
                Scope {
                    extracting: true,
                    openable: true,
                    ..HERE
                },
                false,
                true,
            ),
        ] {
            check_icons(model.upcast_ref());
        }
    }

    /// Fire a gesture's `pressed` by hand. The harness has no pointer, so a
    /// synthetic emit is the only way to test what a press does without one.
    fn press(gesture: &gtk::GestureClick, n_press: i32, x: f64, y: f64) {
        gesture.emit_by_name::<()>("pressed", &[&n_press, &x, &y]);
    }

    /// The one controller a widget carries, as a click gesture.
    fn only_gesture(widget: &impl IsA<gtk::Widget>) -> gtk::GestureClick {
        let gestures: Vec<_> = widget
            .observe_controllers()
            .snapshot()
            .into_iter()
            .filter_map(|object| object.downcast::<gtk::GestureClick>().ok())
            .filter(|gesture| gesture.button() == 3)
            .collect();
        assert_eq!(gestures.len(), 1, "expected one context-menu gesture");
        gestures[0].clone()
    }

    fn window(id: &str) -> gtk::ApplicationWindow {
        let app = gtk::Application::builder()
            .application_id(id)
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(None::<&gio::Cancellable>)
            .expect("test application");
        gtk::ApplicationWindow::new(&app)
    }

    #[test]
    fn every_row_has_a_label_and_points_at_a_window_action() {
        for row in Command::ALL {
            assert!(!row.label().is_empty(), "{row:?} has no label");
            assert!(
                row.action().starts_with("win."),
                "{row:?} does not activate a window action"
            );
        }
    }

    #[test]
    fn terminal_target_is_one_local_directory_uri() {
        let path = std::path::Path::new("/tmp/a b#1");
        let row = terminal_row(&ufm_core::Location::file(path)).unwrap();
        assert_eq!(row.target.as_deref(), Some("file:///tmp/a%20b%231"));
        assert!(terminal_row(&ufm_core::Location::computer()).is_none());
        assert!(terminal_row(&ufm_core::Location::file("relative")).is_none());
    }

    #[test]
    fn nothing_selected_is_the_folder_menu() {
        assert_eq!(
            rows_for(&[], HERE),
            vec![Command::NewFolder, Command::Bookmark]
        );
    }

    #[test]
    fn one_row_offers_what_applies_to_one_row() {
        assert_eq!(
            rows_for(&[folder("one")], HERE),
            vec![
                Command::Open,
                Command::NewFolder,
                Command::Star,
                Command::Bookmark,
                Command::Rename,
                Command::Trash,
                Command::Delete,
                Command::Copy,
                Command::Cut,
                Command::Properties,
            ]
        );
    }

    #[test]
    fn a_bookmarked_folder_is_offered_the_row_that_takes_the_bookmark_off() {
        // The star's shape, and for the star's reasons: one row either way, and a
        // label rather than a "toggle" that hides which way it goes.
        let marked = Scope {
            bookmarked: true,
            ..HERE
        };
        for picked in [
            vec![folder("one")],
            vec![folder("one"), file("note.txt")],
            vec![],
        ] {
            let rows = rows_for(&picked, marked);
            assert!(
                rows.contains(&Command::Unbookmark),
                "a folder already in the sidebar should say so"
            );
            assert!(
                !rows.contains(&Command::Bookmark),
                "and should not offer to put it there twice"
            );
            assert_eq!(
                rows.iter()
                    .filter(|row| **row == Command::Unbookmark)
                    .count(),
                1,
                "the bookmark should be offered once"
            );
        }
        // In an older column the row would name one folder and bookmark another.
        let elsewhere = Scope {
            bookmarked: true,
            ..THERE
        };
        assert!(
            !rows_for(&[folder("one")], elsewhere).contains(&Command::Unbookmark),
            "a menu in another column cannot say which folder it would bookmark"
        );
        // Several rows selected bookmark the folder they all live in, which needs
        // no agreement between them the way unstarring several does.
        let many = rows_for(&[folder("one"), file("note.txt")], HERE);
        assert!(many.contains(&Command::Bookmark));
    }

    #[test]
    fn a_starred_row_is_offered_the_row_that_takes_the_star_back() {
        // One row either way, so the menu never holds both. The label is the only
        // difference, which is also why the row cannot be a single "Toggle star"
        // — a menu row that does not say what it will do is a coin toss.
        let starred = Scope {
            starred: true,
            ..HERE
        };
        let rows = rows_for(&[folder("one")], starred);
        assert!(rows.contains(&Command::Unstar));
        assert!(!rows.contains(&Command::Star));
        assert_eq!(
            rows.iter().filter(|row| **row == Command::Unstar).count(),
            1,
            "the star should be offered once"
        );
        // Several rows that are all starred unstar together, and a mix does not
        // get an Unstar that would leave some of them alone.
        let many = rows_for(&[folder("one"), file("note.txt")], starred);
        assert!(many.contains(&Command::Unstar));
        assert!(!rows_for(&[folder("one"), file("note.txt")], HERE).contains(&Command::Unstar));
        assert!(
            !rows_for(&[], HERE)
                .iter()
                .any(|row| matches!(row, Command::Star | Command::Unstar)),
            "over the background there is no row to star"
        );
    }

    #[test]
    fn a_plain_file_is_not_offered_up_as_something_to_open() {
        let rows = rows_for(&[file("note.txt")], HERE);
        assert!(
            !rows.contains(&Command::Open),
            "the default handler may not exist, and a row that cannot be entered \
             should not promise it will"
        );
    }

    #[test]
    fn a_file_that_a_program_could_take_is_offered_to_one() {
        // The other half of the row above: a file cannot be entered, and this is
        // where it stops being something the user can only hope has a handler.
        let chooser = Scope {
            openable: true,
            ..HERE
        };
        let rows = rows_for(&[file("note.txt")], chooser);
        assert!(
            rows.contains(&Command::OpenWith),
            "a file with bytes to hand over should say which programs will take them"
        );
        assert!(
            !rows.contains(&Command::Open),
            "and it should still not promise a folder to enter"
        );
        assert!(
            !rows_for(&[folder("one")], HERE).contains(&Command::OpenWith),
            "a folder is entered, not opened"
        );
    }

    #[test]
    fn an_archive_offers_extraction_and_an_ordinary_folder_does_not() {
        let unpacking = Scope {
            extracting: true,
            ..HERE
        };
        assert!(
            rows_for(&[archive("bundle.tar")], unpacking).contains(&Command::Extract),
            "an archive should offer extraction"
        );
        assert!(
            !rows_for(&[folder("one")], HERE).contains(&Command::Extract),
            "a plain folder has nothing to extract"
        );
    }

    #[test]
    fn several_rows_lose_the_commands_that_have_no_answer() {
        let rows = rows_for(&[folder("one"), file("note.txt")], HERE);
        assert!(!rows.contains(&Command::Open), "which row would it open?");
        assert!(
            !rows.contains(&Command::Rename),
            "which row would it rename?"
        );
        assert!(
            !rows.contains(&Command::Properties),
            "one dialog cannot describe two entries"
        );
        assert!(rows.contains(&Command::Trash), "trashing several is fine");
        assert!(rows.contains(&Command::Delete), "deleting several is fine");
        assert!(rows.contains(&Command::Copy), "copying several is fine");
        assert!(rows.contains(&Command::Cut), "cutting several is fine");
    }

    #[test]
    fn a_press_in_another_column_keeps_the_folder_rows_out() {
        // "New Folder" and "Paste" act on the folder the window is in, not the
        // one under the pointer, so in an older column they would say one folder
        // and do another. Everything that acts on the row itself stays.
        let rows = rows_for(&[folder("one")], THERE);
        assert!(
            !rows.contains(&Command::NewFolder),
            "a new folder would appear in the folder being looked at, not this one"
        );
        assert!(!rows.contains(&Command::Paste), "for the same reason");
        assert!(rows.contains(&Command::Rename));
        assert!(rows.contains(&Command::Copy));
        assert!(rows.contains(&Command::Properties));
        assert!(
            rows_for(&[], THERE).is_empty(),
            "over the background of another column there is nothing left to offer"
        );
    }

    #[test]
    fn a_press_reports_where_it_landed() {
        let row = Target::Row {
            position: 7,
            in_current: false,
        };
        assert_eq!(row.position(), Some(7));
        assert!(!row.in_current());
        assert_eq!(Target::Background { in_current: true }.position(), None);
        assert!(Target::Background { in_current: true }.in_current());
    }

    #[test]
    fn paste_is_offered_wherever_the_command_would_work() {
        let ready = Scope {
            pastable: true,
            ..HERE
        };
        let cases = [
            (
                "over the background",
                rows_for(&[], HERE),
                rows_for(&[], ready),
            ),
            (
                "over one row",
                rows_for(&[folder("one")], HERE),
                rows_for(&[folder("one")], ready),
            ),
            (
                "over several rows",
                rows_for(&[folder("one"), file("note.txt")], HERE),
                rows_for(&[folder("one"), file("note.txt")], ready),
            ),
        ];
        for (where_, empty, ready) in cases {
            assert!(
                !empty.contains(&Command::Paste),
                "{where_}: nothing on the clipboard, nothing to offer"
            );
            assert!(
                ready.contains(&Command::Paste),
                "{where_}: the folder is a perfectly good target"
            );
            assert_eq!(
                ready.iter().filter(|row| **row == Command::Paste).count(),
                1,
                "{where_}: Paste should be offered once"
            );
        }
    }

    #[test]
    fn a_menu_is_drawn_in_sections_of_related_rows() {
        let menu = model(&rows_for(
            &[folder("one")],
            Scope {
                in_current: true,
                extracting: true,
                openable: false,
                pastable: true,
                starred: false,
                bookmarked: false,
            },
        ));
        assert_eq!(
            sections(&menu),
            vec![
                vec!["Open".to_string()],
                vec!["New Folder".to_string(), "Paste".to_string()],
                vec![
                    "Star".to_string(),
                    "Bookmark This Folder".to_string(),
                    "Rename".to_string(),
                    "Move to Trash".to_string(),
                    "Delete Permanently".to_string()
                ],
                vec!["Copy".to_string(), "Cut".to_string()],
                vec!["Extract to Folder".to_string(), "Properties".to_string()],
            ]
        );
    }

    #[test]
    fn a_targeted_menu_keeps_the_thing_each_row_means() {
        // The sidebar's menu: four rows about one bookmark. The labels are the easy
        // half — a menu that lost every target would still print four correct rows
        // and then rename the wrong bookmark, so the readback has to look at the
        // parameter too.
        let rows = [
            MenuRow {
                label: "Rename\u{2026}",
                action: "win.rename-bookmark",
                target: Some("file:///srv/work".into()),
            },
            MenuRow {
                label: "Remove",
                action: "win.remove-bookmark",
                target: Some("file:///srv/work".into()),
            },
            MenuRow {
                label: "Say Nothing",
                action: "win.nothing",
                target: None,
            },
        ];
        let menu = model_for(&rows);
        assert_eq!(
            sections(&menu),
            vec![vec![
                "Rename\u{2026}".to_string(),
                "Remove".to_string(),
                "Say Nothing".to_string()
            ]],
            "one section: these are three answers about one thing, not three kinds of command"
        );
        assert_eq!(
            targets(&menu),
            vec![
                (
                    "Rename\u{2026}".to_string(),
                    Some("file:///srv/work".to_string())
                ),
                ("Remove".to_string(), Some("file:///srv/work".to_string())),
                ("Say Nothing".to_string(), None),
            ],
            "the URI has to survive the trip into the model"
        );
    }

    #[test]
    fn a_menu_over_the_background_is_divided_the_same_way_as_any_other() {
        // Two groups rather than one, which is what the bookmark row changed. The
        // rows are not related to each other: one pair puts something into the
        // folder, the other says something about the folder, and the sections are
        // what draws the line between those two kinds of answer. A menu that
        // dumped all three together would read as three ways to add a file.
        assert_eq!(
            sections(&model(&rows_for(
                &[],
                Scope {
                    in_current: true,
                    extracting: false,
                    openable: false,
                    pastable: true,
                    starred: false,
                    bookmarked: false
                }
            ))),
            vec![
                vec!["New Folder".to_string(), "Paste".to_string()],
                vec!["Bookmark This Folder".to_string()]
            ]
        );
    }

    #[test]
    fn a_section_with_nothing_in_it_is_left_out() {
        let menu = model(&[Command::Copy, Command::Cut]);
        assert_eq!(menu.n_items(), 1, "an empty group should not be drawn");
        assert_eq!(
            sections(&menu),
            vec![vec!["Copy".to_string(), "Cut".to_string()]]
        );
    }

    #[test]
    fn a_menu_shows_the_rows_it_was_given_and_nothing_otherwise() {
        tk::ui(|| {
            let window = window("org.uflinux.FileManager.popup.test");
            let popup = Popup::install(&window);
            assert!(popup.rows().is_empty(), "a fresh menu holds nothing");
            popup.show(&window, &[], None);
            assert!(
                popup.rows().is_empty(),
                "no rows means no menu, not an empty box"
            );
            popup.show(&window, &rows_for(&[], HERE), None);
            assert_eq!(
                popup.rows(),
                vec![
                    vec!["New Folder".to_string()],
                    vec!["Bookmark This Folder".to_string()]
                ]
            );
            popup.hide();
            assert!(!popup.is_visible(), "hide should close it");
        });
    }

    #[test]
    fn compact_menu_maps_at_the_pointer_with_all_sections_already_measured() {
        tk::ui(|| {
            let window = window("org.uflinux.FileManager.popup.geometry");
            window.set_default_size(850, 600);
            let area = gtk::Box::new(gtk::Orientation::Horizontal, 0);
            window.set_child(Some(&area));
            let popup = Popup::install(&window);
            window.present();
            let settle = || {
                let loop_ = glib::MainLoop::new(None, false);
                let quit = loop_.clone();
                glib::timeout_add_local_once(std::time::Duration::from_millis(100), move || {
                    quit.quit();
                });
                loop_.run();
            };
            settle();
            let model = compact(&[folder("folder")], HERE, false, true);
            let show = || popup.show_model(&window, &model, Some((area.upcast_ref(), 80., 60.)));
            show();
            popup.hide();
            settle();
            assert!(!popup.is_visible());
            show();
            settle();
            assert!(popup.is_visible());
            assert_eq!(popup.menu.halign(), gtk::Align::Start);
            // Icon metadata alone is insufficient. GTK can hide the image
            // beside a label even when the menu model includes an icon.
            fn mapped_icon(widget: &gtk::Widget) -> bool {
                if let Some(image) = widget.downcast_ref::<gtk::Image>() {
                    return image.is_mapped() && image.gicon().is_some();
                }
                let mut child = widget.first_child();
                while let Some(w) = child {
                    if mapped_icon(&w) {
                        return true;
                    }
                    child = w.next_sibling();
                }
                false
            }
            assert!(mapped_icon(popup.menu.upcast_ref()));
            let height = popup.menu.height();
            let scroll = popup
                .menu
                .child()
                .and_downcast::<gtk::ScrolledWindow>()
                .unwrap();
            let adjustment = scroll.vadjustment();
            assert!(adjustment.upper() <= adjustment.page_size() + 1.);
            settle();
            assert_eq!(popup.menu.height(), height);
            for _ in 0..2 {
                popup.menu.set_visible_submenu(Some("More Actions"));
                settle();
                assert_eq!(
                    popup.menu.visible_submenu().as_deref(),
                    Some("More Actions")
                );
                assert!(mapped_icon(popup.menu.upcast_ref()));
                popup.menu.set_visible_submenu(Some("Compress"));
                settle();
                assert_eq!(popup.menu.visible_submenu().as_deref(), Some("Compress"));
                show();
                settle();
                assert!(popup.is_visible());
                assert_eq!(popup.menu.visible_submenu().as_deref(), Some("main"));
            }
            popup.detach();
            window.close();
        });
    }

    #[test]
    fn a_cell_carries_the_gesture_that_will_open_the_menu() {
        tk::ui(|| {
            let cell = gtk::Box::new(gtk::Orientation::Horizontal, 0);
            let item = glib::Object::new::<gtk::ListItem>();
            item.set_child(Some(&cell));
            assert_eq!(
                cell.observe_controllers().n_items(),
                0,
                "a fresh cell has no controllers"
            );
            attach(&cell, &item, true, &Listeners::new().handler());
            let gesture = only_gesture(&cell);
            assert_eq!(
                gesture.button().cast_signed(),
                3,
                "the right button, so a left-click still selects and activates"
            );
        });
    }

    #[test]
    fn a_press_on_a_cell_reports_the_row_it_landed_on() {
        tk::ui(|| {
            let cell = gtk::Box::new(gtk::Orientation::Horizontal, 0);
            let item = glib::Object::new::<gtk::ListItem>();
            item.set_child(Some(&cell));
            let seen = Rc::new(RefCell::new(Vec::new()));
            let watch = Rc::clone(&seen);
            let listeners = Listeners::new();
            listeners.push(move |_widget, target, x, y| {
                watch.borrow_mut().push((target, x, y));
            });
            attach(&cell, &item, true, &listeners.handler());
            press(&only_gesture(&cell), 1, 12.0, 34.0);
            assert_eq!(
                *seen.borrow(),
                vec![(
                    Target::Row {
                        position: item.position(),
                        in_current: true
                    },
                    12.0,
                    34.0
                )],
                "the press should reach the listener with its coordinates"
            );
            press(&only_gesture(&cell), 2, 12.0, 34.0);
            assert_eq!(
                seen.borrow().len(),
                1,
                "a second click in a row is not a second menu"
            );
        });
    }

    #[test]
    fn a_press_on_an_empty_list_is_the_folder_menu() {
        tk::ui(|| {
            let list = gtk::ListView::new(
                None::<gtk::SingleSelection>,
                None::<gtk::SignalListItemFactory>,
            );
            let seen = Rc::new(RefCell::new(Vec::new()));
            let watch = Rc::clone(&seen);
            let listeners = Listeners::new();
            listeners.push(move |_widget, target, _x, _y| watch.borrow_mut().push(target));
            list.add_controller(background(&listeners.handler(), true));
            press(&only_gesture(&list), 1, 50.0, 50.0);
            assert_eq!(
                *seen.borrow(),
                vec![Target::Background { in_current: true }],
                "an unrealized list picks nothing under the press, which is the \
                 folder showing through"
            );
        });
    }

    #[test]
    fn a_press_reaches_every_handler_in_the_order_they_were_added() {
        tk::ui(|| {
            let cell = gtk::Box::new(gtk::Orientation::Horizontal, 0);
            let item = glib::Object::new::<gtk::ListItem>();
            item.set_child(Some(&cell));
            let seen = Rc::new(RefCell::new(Vec::new()));
            let listeners = Listeners::new();
            for index in 0..3 {
                let watch = Rc::clone(&seen);
                listeners.push(move |_widget, _target, _x, _y| watch.borrow_mut().push(index));
            }
            attach(&cell, &item, true, &listeners.handler());
            press(&only_gesture(&cell), 1, 1.0, 1.0);
            assert_eq!(*seen.borrow(), vec![0, 1, 2]);
        });
    }

    #[test]
    fn a_handler_added_during_a_press_waits_for_the_next_one() {
        tk::ui(|| {
            let cell = gtk::Box::new(gtk::Orientation::Horizontal, 0);
            let item = glib::Object::new::<gtk::ListItem>();
            item.set_child(Some(&cell));
            let seen = Rc::new(RefCell::new(Vec::new()));
            let listeners = Listeners::new();
            let late = listeners.clone();
            let watch = Rc::clone(&seen);
            listeners.push(move |_widget, _target, _x, _y| {
                watch.borrow_mut().push("first");
                let watch = Rc::clone(&watch);
                late.push(move |_widget, _target, _x, _y| watch.borrow_mut().push("late"));
            });
            attach(&cell, &item, true, &listeners.handler());
            press(&only_gesture(&cell), 1, 1.0, 1.0);
            assert_eq!(
                *seen.borrow(),
                vec!["first"],
                "subscribing mid-dispatch must not re-run the press"
            );
            press(&only_gesture(&cell), 1, 1.0, 1.0);
            assert_eq!(
                *seen.borrow(),
                vec!["first", "first", "late"],
                "and the new handler should see the next press"
            );
        });
    }

    #[test]
    fn installing_a_listener_is_not_a_press() {
        tk::ui(|| {
            let cell = gtk::Box::new(gtk::Orientation::Horizontal, 0);
            let item = glib::Object::new::<gtk::ListItem>();
            item.set_child(Some(&cell));
            let seen = Rc::new(RefCell::new(0u32));
            let watch = Rc::clone(&seen);
            let listeners = Listeners::new();
            listeners.push(move |_widget, _target, _x, _y| {
                *watch.borrow_mut() += 1;
            });
            attach(&cell, &item, true, &listeners.handler());
            assert_eq!(*seen.borrow(), 0, "installing listens hears nothing");
        });
    }
}
