//! One source and target per view. Recycled cells carry only a weak reference
//! to their list item. Resolve the row at pickup/drop, never at factory setup.
use super::{app_drag, file_drag, row::Row, window::drops};
use gtk::{
    gdk::{self, DragAction as Action},
    prelude::*,
};
use std::{cell::RefCell, rc::Rc};
use ufm_core::{Location, entry::Entry, location::VirtualDir};

pub fn types() -> [glib::Type; 2] {
    [gdk::FileList::static_type(), app_drag::app_type()]
}
pub fn allowed(loc: &Location) -> bool {
    loc.is_real() || loc.virtual_dir() == Some(VirtualDir::Trash)
}

const CELL: &str = "ufm-drag-list-item";
const PANE: &str = "ufm-drag-column";
pub fn cell(widget: &impl IsA<gtk::Widget>, item: &gtk::ListItem) {
    // SAFETY: private keys with one writer each. The readers below clone
    // the value immediately while the widget is alive on the GTK thread.
    unsafe { widget.set_data(CELL, item.downgrade()) }
}
pub fn pane(widget: &gtk::ScrolledWindow, location: &Location) {
    unsafe { widget.set_data(PANE, location.clone()) }
}

struct Hit {
    row: Option<(gtk::Widget, Row)>,
    pane: Option<(gtk::Widget, Location)>,
}
fn pick(widget: &gtk::Widget, x: f64, y: f64) -> Hit {
    let mut node = widget.pick(x, y, gtk::PickFlags::DEFAULT);
    let mut hit = Hit {
        row: None,
        pane: None,
    };
    while let Some(w) = node.filter(|w| w != widget) {
        // SAFETY: see cell() and pane(). Neither key changes after setup.
        if hit.row.is_none()
            && let Some(item) = unsafe {
                w.data::<glib::WeakRef<gtk::ListItem>>(CELL)
                    .and_then(|p| p.as_ref().upgrade())
            }
            && let Some(row) = item.item().and_downcast::<Row>()
        {
            hit.row = Some((w.clone(), row));
        }
        if let Some(loc) = unsafe { w.data::<Location>(PANE).map(|p| p.as_ref().clone()) } {
            hit.pane = Some((w, loc));
            break;
        }
        node = w.parent();
    }
    hit
}

thread_local! {
    static ACTIVE:glib::WeakRef<gtk::DragSource>=glib::WeakRef::new();
}
pub fn cancel() -> bool {
    ACTIVE.with(|active| {
        if let Some(source) = active.upgrade().filter(|s| s.drag().is_some()) {
            source.drag_cancel();
            return true;
        }
        false
    })
}

pub fn source(widget: &gtk::Widget, selected: impl Fn() -> Option<Vec<Entry>> + 'static) {
    // GTK's rubber band claims motion over an unselected cell before
    // GtkDragSource reaches its threshold. Reserve it for empty space.
    let press = gtk::GestureClick::new();
    press.set_button(1);
    press.set_propagation_phase(gtk::PropagationPhase::Capture);
    press.connect_pressed(|gesture, _, x, y| {
        let Some(w) = gesture.widget() else { return };
        let empty = pick(&w, x, y).row.is_none();
        let mut node = w.pick(x, y, gtk::PickFlags::DEFAULT);
        while let Some(n) = node.filter(|n| n != &w) {
            if let Some(grid) = n.downcast_ref::<gtk::GridView>() {
                grid.set_enable_rubberband(empty);
                break;
            }
            if let Some(list) = n.downcast_ref::<gtk::ListView>() {
                list.set_enable_rubberband(empty);
                break;
            }
            if let Some(list) = n.downcast_ref::<gtk::ColumnView>() {
                list.set_enable_rubberband(empty);
                break;
            }
            node = n.parent();
        }
    });
    widget.add_controller(press);
    let source = gtk::DragSource::new();
    source.set_actions(file_drag::actions());
    source.set_propagation_phase(gtk::PropagationPhase::Capture);
    let badge = Rc::new(RefCell::new(None));
    let preview = badge.clone();
    source.connect_prepare(move |s, x, y| {
        let (cell, row) = pick(&s.widget()?, x, y).row?;
        let head = row.entry();
        if !head.location.is_real() {
            return None;
        }
        let mut entries = selected()?;
        if !entries.iter().any(|e| e.location == head.location) {
            entries = vec![head.clone()]
        }
        let files = entries
            .iter()
            .map(|e| match &e.location {
                Location::File { path } => Some(gio::File::for_path(path)),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?;
        let tile = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        tile.add_css_class("ufm-drag");
        let image = if let Some(icon) = super::view::parts(Some(&cell)).icon {
            gtk::Image::from_paintable(Some(
                &gtk::WidgetPaintable::new(Some(&icon)).current_image(),
            ))
        } else {
            gtk::Image::from_icon_name(&head.icon_key)
        };
        image.set_pixel_size(40);
        tile.append(&image);
        let label = gtk::Label::new(Some(&head.name));
        label.set_max_width_chars(24);
        label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        tile.append(&label);
        if files.len() > 1 {
            let count = gtk::Label::new(Some(&files.len().to_string()));
            count.add_css_class("heading");
            count.add_css_class("accent");
            tile.append(&count);
        }
        preview.replace(Some(tile));
        Some(file_drag::provider(&files, s.current_event_state()))
    });
    source.connect_drag_begin(move |s, drag| {
        ACTIVE.with(|active| active.set(Some(s)));
        gtk::DragIcon::for_drag(drag).set_child(badge.take().as_ref());
        drag.set_hotspot(22, 22);
    });
    source.connect_drag_end(|_, _, _| ACTIVE.with(|active| active.set(None)));
    widget.add_controller(source);
}

pub use drops::{feedback, receive};
pub fn target(
    widget: &gtk::Widget,
    background: impl Fn() -> Option<Location> + 'static,
    hover: impl Fn(Location) + 'static,
) {
    let target = gtk::DropTarget::new(gdk::FileList::static_type(), file_drag::actions());
    target.set_types(&types());
    target.set_preload(true);
    target.connect_value_notify(drops::loaded);
    let hover = Rc::new(hover);
    let resolve = move |w: &gtk::Widget, x, y| {
        let mut loc = background()?;
        let hit = pick(w, x, y);
        let mut tile = w.clone();
        let mut open = false;
        if let Some((pane, dir)) = hit.pane {
            loc = dir;
            tile = pane;
        }
        if loc.virtual_dir() != Some(VirtualDir::Trash)
            && let Some((cell, row)) = hit.row
        {
            if let Some(dir) =
                row.with(|e| (e.kind.is_dir() && e.location.is_real()).then(|| e.location.clone()))
            {
                loc = dir;
                tile = cell;
                open = true;
            }
        }
        allowed(&loc).then_some((loc, tile, open))
    };
    let resolve = Rc::new(resolve);
    let highlight = Rc::new(Highlight::default());
    let state = highlight.clone();
    let at = resolve.clone();
    let motion = move |t: &gtk::DropTarget, x: f64, y: f64| {
        let Some(w) = t.widget() else {
            return Action::empty();
        };
        let Some((loc, tile, open)) = at(&w, x, y) else {
            state.clear();
            return Action::empty();
        };
        let action = feedback(&w, &loc);
        if action.is_empty() {
            state.clear();
            return action;
        }
        state.show(&tile, loc, open, hover.clone());
        action
    };
    target.connect_enter(motion.clone());
    target.connect_motion(motion);
    let state = highlight.clone();
    target.connect_leave(move |_| state.clear());
    target.connect_drop(move |t, value, x, y| {
        highlight.clear();
        let Some(w) = t.widget() else { return false };
        resolve(&w, x, y).is_some_and(|(loc, _, _)| receive(&w, &loc, value))
    });
    widget.add_controller(target);
}

#[derive(Default)]
struct Highlight {
    widget: glib::WeakRef<gtk::Widget>,
    location: RefCell<Option<Location>>,
    timer: std::cell::Cell<Option<glib::SourceId>>,
}
impl Highlight {
    fn clear(&self) {
        if let Some(timer) = self.timer.take() {
            timer.remove()
        }
        if let Some(w) = self.widget.upgrade() {
            w.remove_css_class("ufm-drop")
        }
        self.widget.set(None);
        self.location.take();
    }
    fn show(
        self: &Rc<Self>,
        tile: &gtk::Widget,
        loc: Location,
        open: bool,
        hover: Rc<impl Fn(Location) + 'static>,
    ) {
        if self.widget.upgrade().as_ref() == Some(tile)
            && self.location.borrow().as_ref() == Some(&loc)
        {
            return;
        }
        self.clear();
        tile.add_css_class("ufm-drop");
        self.widget.set(Some(tile));
        self.location.replace(Some(loc.clone()));
        if open {
            let weak = Rc::downgrade(self);
            self.timer.set(Some(glib::timeout_add_local_once(
                std::time::Duration::from_millis(650),
                move || {
                    if let Some(state) = weak.upgrade() {
                        state.timer.take();
                        state.clear();
                        hover(loc)
                    }
                },
            )));
        }
    }
}

pub fn place(widget: &impl IsA<gtk::Widget>, location: Location) {
    if allowed(&location) {
        target(widget.as_ref(), move || Some(location.clone()), |_| {});
    }
}
