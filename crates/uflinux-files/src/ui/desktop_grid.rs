//! Grid input for the shell and the Files fallback. Keep the two package
//! copies identical. One set of controllers and one drawing layer per output.
use super::{
    app_drag::{self, AppId},
    desktop_menu, file_drag,
};
use gtk::{gdk, prelude::*};
use serde::Serialize;
use serde_json::json;
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    rc::Rc,
};

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Default)]
pub struct Pos {
    pub monitor: u8,
    pub col: u16,
    pub row: u16,
}
#[derive(Clone, Copy, Default)]
pub struct Shape {
    pub monitor: u8,
    pub columns: u16,
    pub rows: u16,
    pub width: i32,
    pub height: i32,
    pub inset: i32,
}
impl Shape {
    fn point(self, x: f64, y: f64) -> Option<Pos> {
        if self.columns == 0 || self.rows == 0 {
            return None;
        }
        let at = |v: f64, step: i32, n: u16| {
            ((v as i32 - self.inset) / step.max(1)).clamp(0, i32::from(n) - 1) as u16
        };
        Some(Pos {
            monitor: self.monitor,
            col: at(x, self.width, self.columns),
            row: at(y, self.height, self.rows),
        })
    }
    fn rect(self, p: Pos) -> (f64, f64, f64, f64) {
        (
            (self.inset + i32::from(p.col) * self.width) as f64,
            (self.inset + i32::from(p.row) * self.height) as f64,
            self.width as f64,
            self.height as f64,
        )
    }
}
pub struct Tile {
    pub id: String,
    pub app: Option<String>,
    pub folder: bool,
    pub pos: Pos,
    pub widget: gtk::Widget,
}
#[derive(Clone, glib::Boxed)]
#[boxed_type(name = "UflinuxDesktopMove")]
pub struct Movement(pub Rc<Batch>);
pub struct Batch {
    pub id: String,
    pub app: Option<String>,
    generation: u64,
    from: Vec<Pos>,
    files: Vec<gio::File>,
}
struct Destination {
    batch: Rc<Batch>,
    valid: Vec<u64>,
    pointer: Option<Pos>,
    target: Option<Pos>,
}
// A row is at most 64 columns. Intersect the free rows shifted by each
// offset once on entry, then find the closest legal anchor on cell changes.
fn anchors(shape: Shape, from: &[Pos], occupied: impl Iterator<Item = Pos>) -> Vec<u64> {
    let rows = usize::from(shape.rows);
    let columns = usize::from(shape.columns);
    if columns == 0 || columns > 64 || from.is_empty() {
        return Vec::new();
    }
    let all = u64::MAX >> (64 - columns);
    let mut free = vec![all; rows];
    let moving: HashSet<_> = from.iter().copied().collect();
    for p in occupied {
        if !moving.contains(&p)
            && p.monitor == shape.monitor
            && p.col < shape.columns
            && p.row < shape.rows
        {
            free[p.row as usize] &= !(1u64 << p.col);
        }
    }
    let origin = from[0];
    (0..rows)
        .map(|row| {
            let mut valid = all;
            for pos in from {
                let y = row as i32 + i32::from(pos.row) - i32::from(origin.row);
                let Some(mask) = free.get(y as usize) else {
                    return 0;
                };
                let dx = i32::from(pos.col) - i32::from(origin.col);
                valid &= if dx >= 0 { mask >> dx } else { mask << (-dx) };
                if valid == 0 {
                    break;
                }
            }
            valid
        })
        .collect()
}
fn nearest(rows: &[u64], point: Pos) -> Option<Pos> {
    let mut best = None;
    let mut distance = u32::MAX;
    for (row, &mask) in rows.iter().enumerate() {
        let dy = u32::from((row as u16).abs_diff(point.row)).pow(2);
        if dy >= distance || mask == 0 {
            continue;
        }
        let left = mask & (u64::MAX >> (63 - point.col));
        let right = mask & (u64::MAX << point.col);
        for col in [
            63_u32.wrapping_sub(left.leading_zeros()),
            right.trailing_zeros(),
        ] {
            if col >= 64 {
                continue;
            }
            let d = dy + col.abs_diff(point.col.into()).pow(2);
            if d < distance {
                best = Some(Pos {
                    monitor: point.monitor,
                    row: row as u16,
                    col: col as u16,
                });
                distance = d;
                if d == 0 {
                    return best;
                }
            }
        }
    }
    best
}
pub(super) type SendRequest = dyn Fn(&'static str, serde_json::Value);
type Rect = (f64, f64, f64, f64);
struct Marquee {
    base: HashSet<String>,
    rect: Rect,
    bounds: Option<(Pos, Pos)>,
}
#[derive(Default)]
pub struct Grid {
    generation: Cell<u64>,
    writable: Cell<bool>,
    shape: Cell<Shape>,
    tiles: RefCell<HashMap<String, Tile>>,
    selected: RefCell<HashSet<String>>,
    area: glib::WeakRef<gtk::DrawingArea>,
    marquee: RefCell<Option<Marquee>>,
    hover: RefCell<Option<Destination>>,
    folders: RefCell<HashMap<Pos, String>>,
    highlighted: glib::WeakRef<gtk::Widget>,
    send: std::cell::OnceCell<Rc<SendRequest>>,
    menu: Rc<desktop_menu::Menu>,
    desktop: RefCell<String>,
}
thread_local! {static ACTIVE:RefCell<std::rc::Weak<Grid>>=Default::default();}
impl Grid {
    pub fn update(
        &self,
        generation: u64,
        desktop: &str,
        writable: bool,
        shape: Shape,
        tiles: impl Iterator<Item = Tile>,
    ) {
        if generation != self.generation.replace(generation) {
            self.clear_drop();
            self.menu.close();
            self.marquee.take();
        }
        self.desktop.replace(desktop.into());
        self.writable.set(writable);
        self.shape.set(shape);
        let mut map = self.tiles.borrow_mut();
        map.clear();
        let mut folders = self.folders.borrow_mut();
        folders.clear();
        let mut selected = self.selected.borrow_mut();
        for tile in tiles {
            let on = selected.contains(&tile.id);
            if tile.widget.has_css_class("selected") != on {
                Self::mark(&tile, on)
            }
            if tile.folder {
                folders.insert(tile.pos, tile.id.clone());
            }
            map.insert(tile.id.clone(), tile);
        }
        selected.retain(|id| map.contains_key(id));
    }
    fn mark(tile: &Tile, on: bool) {
        if on {
            tile.widget.add_css_class("selected")
        } else {
            tile.widget.remove_css_class("selected")
        }
        tile.widget
            .update_state(&[gtk::accessible::State::Selected(Some(on))]);
    }
    fn select(&self, ids: HashSet<String>) {
        let map = self.tiles.borrow();
        let mut selected = self.selected.borrow_mut();
        for id in ids.symmetric_difference(&selected) {
            if let Some(tile) = map.get(id) {
                Self::mark(tile, ids.contains(id))
            }
        }
        *selected = ids;
    }
    fn activate(self: &Rc<Self>) {
        let old = ACTIVE
            .with_borrow_mut(|s| std::mem::replace(s, Rc::downgrade(self)))
            .upgrade();
        if let Some(old) = old.filter(|o| !Rc::ptr_eq(o, self)) {
            old.select(HashSet::new());
            old.menu.close()
        }
    }
    fn hit(&self, w: &gtk::Widget, x: f64, y: f64) -> Option<String> {
        let picked = w.pick(x, y, gtk::PickFlags::DEFAULT)?;
        self.tiles
            .borrow()
            .values()
            .find(|t| t.widget == picked || picked.is_ancestor(&t.widget))
            .map(|t| t.id.clone())
    }
    fn repaint(&self) {
        if let Some(area) = self.area.upgrade() {
            area.queue_draw()
        }
    }
    fn folder_at(
        &self,
        t: &gtk::DropTarget,
        x: f64,
        y: f64,
        batch: Option<&Batch>,
    ) -> Option<String> {
        let pos = self.shape.get().point(x, y)?;
        let folders = self.folders.borrow();
        let id = folders.get(&pos)?;
        let map = self.tiles.borrow();
        let tile = map.get(id)?;
        let picked = t.widget()?.pick(x, y, gtk::PickFlags::DEFAULT)?;
        if (picked == tile.widget || picked.is_ancestor(&tile.widget))
            && batch.is_none_or(|b| !b.from.contains(&pos))
        {
            return Some(id.clone());
        }
        None
    }
    fn highlight(&self, id: Option<&str>) {
        let map = self.tiles.borrow();
        let widget = id.and_then(|id| map.get(id)).map(|t| &t.widget);
        let old = self.highlighted.upgrade();
        if old.as_ref() == widget {
            return;
        }
        if let Some(old) = old {
            old.remove_css_class("desktop-drop")
        }
        if let Some(w) = widget {
            w.add_css_class("desktop-drop")
        }
        self.highlighted.set(widget);
        if self.hover.take().is_some() {
            self.repaint()
        }
    }
    fn clear_drop(&self) {
        self.highlight(None);
        if self.hover.take().is_some() {
            self.repaint()
        }
    }
    fn destination(&self, batch: Rc<Batch>, x: f64, y: f64) -> Option<Pos> {
        let shape = self.shape.get();
        if !self.writable.get() || self.generation.get() != batch.generation {
            return None;
        }
        let point = shape.point(x, y)?;
        let mut slot = self.hover.borrow_mut();
        if slot.as_ref().is_some_and(|d| !Rc::ptr_eq(&d.batch, &batch)) {
            slot.take();
        }
        let d = slot.get_or_insert_with(|| Destination {
            valid: if batch.from.len() > 1 {
                anchors(
                    shape,
                    &batch.from,
                    self.tiles.borrow().values().map(|t| t.pos),
                )
            } else {
                vec![]
            },
            batch,
            pointer: None,
            target: None,
        });
        if d.pointer != Some(point) {
            d.pointer = Some(point);
            d.target = if d.batch.from.len() == 1 {
                Some(point)
            } else {
                nearest(&d.valid, point)
            };
            self.repaint();
        }
        d.target
    }
    fn draw(&self, ctx: &gtk::cairo::Context, area: &gtk::DrawingArea) {
        let accent = area.color();
        let stroke = |(x, y, w, h): Rect| {
            ctx.rectangle(x + 2., y + 2., (w - 4.).max(1.), (h - 4.).max(1.));
            ctx.set_source_rgba(
                accent.red().into(),
                accent.green().into(),
                accent.blue().into(),
                0.28,
            );
            let _ = ctx.fill_preserve();
            ctx.set_line_width(3.);
            ctx.set_source_rgba(0., 0., 0., 0.76);
            let _ = ctx.stroke_preserve();
            ctx.set_line_width(1.5);
            ctx.set_source_rgb(1., 1., 1.);
            let _ = ctx.stroke();
        };
        if let Some(m) = self.marquee.borrow().as_ref() {
            stroke(m.rect)
        }
        if let Some(d) = self.hover.borrow().as_ref()
            && let Some(p) = d.target
        {
            let shape = self.shape.get();
            let start = d.batch.from[0];
            for t in &d.batch.from {
                let (x, y, w, h) = shape.rect(p);
                stroke((
                    x + (f64::from(t.col) - f64::from(start.col)) * w,
                    y + (f64::from(t.row) - f64::from(start.row)) * h,
                    w,
                    h,
                ));
            }
        }
    }
    fn menu(&self, w: &gtk::Widget, x: f64, y: f64, shortcut: Option<&'static str>) {
        let mut ids = self.selected.borrow().iter().cloned().collect::<Vec<_>>();
        ids.sort();
        self.menu.show(
            w,
            (x, y),
            json!({"desktop":*self.desktop.borrow(),"ids":ids,"writable":self.writable.get()}),
            self.send.get().unwrap().clone(),
            shortcut,
        );
    }
    pub fn install(
        overlay: &gtk::Overlay,
        send: impl Fn(&'static str, serde_json::Value) + 'static,
    ) -> Rc<Self> {
        let grid = Rc::new(Self::default());
        let send: Rc<SendRequest> = Rc::new(send);
        grid.send.get_or_init(|| send.clone());
        let area = gtk::DrawingArea::new();
        area.set_can_target(false);
        area.add_css_class("desktop-selection-layer");
        overlay.add_overlay(&area);
        grid.area.set(Some(&area));
        let weak = Rc::downgrade(&grid);
        area.set_draw_func(move |a, c, _, _| {
            if let Some(g) = weak.upgrade() {
                g.draw(c, a)
            }
        });
        overlay.set_focusable(true);
        let click = gtk::GestureClick::new();
        click.set_button(0);
        click.set_propagation_phase(gtk::PropagationPhase::Capture);
        let g = grid.clone();
        // Defer Ctrl-deselect until release so Ctrl-drag can copy the
        // existing selection, including the tile under the pointer.
        let deselect = Rc::new(RefCell::new(None));
        let pending = deselect.clone();
        click.connect_pressed(move |c, _, x, y| {
            pending.take();
            if g.menu.visible() {
                return;
            }
            let Some(w) = c.widget() else { return };
            g.activate();
            g.menu.close();
            let ctrl = c
                .current_event_state()
                .contains(gdk::ModifierType::CONTROL_MASK);
            let item = g.hit(&w, x, y);
            if let Some(id) = &item {
                if let Some(tile) = g.tiles.borrow().get(id) {
                    tile.widget.grab_focus();
                }
                if ctrl && c.current_button() == 1 {
                    if g.selected.borrow().contains(id) {
                        pending.replace(Some(id.clone()));
                    } else {
                        let mut next = g.selected.borrow().clone();
                        next.insert(id.clone());
                        g.select(next);
                    }
                } else if !g.selected.borrow().contains(id) {
                    g.select(HashSet::from([id.clone()]))
                }
            } else {
                w.grab_focus();
                if !ctrl || c.current_button() == 3 {
                    g.select(HashSet::new())
                }
            }
            if c.current_button() == 3 {
                c.set_state(gtk::EventSequenceState::Claimed);
                g.menu(&w, x, y, None);
            }
        });
        let g = grid.clone();
        let launch = send.clone();
        click.connect_released(move |c, n, x, y| {
            if let Some(id) = deselect.take() {
                let mut next = g.selected.borrow().clone();
                next.remove(&id);
                g.select(next);
                return;
            }
            if g.menu.visible() {
                return;
            }
            if c.current_button() == 1
                && !c
                    .current_event_state()
                    .contains(gdk::ModifierType::CONTROL_MASK)
                && let Some(w) = c.widget()
                && let Some(id) = g.hit(&w, x, y)
            {
                if n == 2 {
                    launch("Launch", json!({"method":"launch","id":id}));
                }
                g.select(HashSet::from([id]));
            }
        });
        overlay.add_controller(click);
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let g = grid.clone();
        let launch = send.clone();
        keys.connect_key_pressed(move |k, key, _, mods| {
            use gdk::Key;
            let Some(w) = k.widget() else {
                return glib::Propagation::Proceed;
            };
            if g.menu.visible() {
                return glib::Propagation::Proceed;
            }
            let ctrl = mods.contains(gdk::ModifierType::CONTROL_MASK);
            let shift = mods.contains(gdk::ModifierType::SHIFT_MASK);
            g.activate();
            let focus = w.root().and_then(|r| r.focus());
            let tile = g
                .tiles
                .borrow()
                .values()
                .find(|t| Some(&t.widget) == focus.as_ref())
                .map(|t| (t.id.clone(), t.pos))
                .or_else(|| {
                    let ids = g.selected.borrow();
                    if ids.len() != 1 {
                        return None;
                    }
                    let id = ids.iter().next()?;
                    Some((id.clone(), g.tiles.borrow().get(id)?.pos))
                });
            let (x, y) = tile
                .as_ref()
                .map(|(_, pos)| {
                    let (x, y, w, h) = g.shape.get().rect(*pos);
                    (x + w / 2., y + h / 2.)
                })
                .unwrap_or((10., 10.));
            match key {
                Key::Escape => {
                    g.marquee.take();
                    g.select(HashSet::new());
                    g.repaint()
                }
                Key::a | Key::A if ctrl => g.select(g.tiles.borrow().keys().cloned().collect()),
                Key::Return | Key::KP_Enter if !mods.contains(gdk::ModifierType::ALT_MASK) => {
                    if let Some((id, _)) = tile {
                        launch("Launch", json!({"method":"launch","id":id}))
                    }
                }
                _ => {
                    let shortcut = match key {
                        Key::Menu => None,
                        Key::F10 if shift => None,
                        Key::F2 => Some("rename"),
                        Key::Delete if shift => Some("delete"),
                        Key::Delete => Some("trash"),
                        Key::c if ctrl => Some("copy"),
                        Key::x if ctrl => Some("cut"),
                        Key::v if ctrl => Some("paste"),
                        Key::N | Key::n if ctrl && shift => Some("new-folder"),
                        Key::Return if mods.contains(gdk::ModifierType::ALT_MASK) => {
                            Some("properties")
                        }
                        _ => return glib::Propagation::Proceed,
                    };
                    if matches!(shortcut, Some("paste" | "new-folder")) {
                        g.select(HashSet::new())
                    } else if g.selected.borrow().is_empty()
                        && let Some((id, _)) = tile
                    {
                        g.select(HashSet::from([id]))
                    }
                    g.menu(&w, x, y, shortcut);
                }
            }
            glib::Propagation::Stop
        });
        overlay.add_controller(keys);
        let rect = gtk::GestureDrag::new();
        let g = grid.clone();
        rect.connect_drag_begin(move |r, x, y| {
            if g.menu.visible() || r.widget().is_some_and(|w| g.hit(&w, x, y).is_some()) {
                r.set_state(gtk::EventSequenceState::Denied);
                return;
            }
            let base = g.selected.borrow().clone();
            g.marquee.replace(Some(Marquee {
                base,
                rect: (x, y, 0., 0.),
                bounds: None,
            }));
        });
        let g = grid.clone();
        rect.connect_drag_update(move |r, dx, dy| {
            let Some((x, y)) = r.start_point() else {
                return;
            };
            let mut slot = g.marquee.borrow_mut();
            let Some(m) = slot.as_mut() else { return };
            r.set_state(gtk::EventSequenceState::Claimed);
            let (a, b, w, h) = (x.min(x + dx), y.min(y + dy), dx.abs(), dy.abs());
            m.rect = (a, b, w, h);
            let shape = g.shape.get();
            g.repaint();
            // The rectangle is painted once per frame. Selection only changes
            // when an edge enters or leaves an icon cell.
            let bounds = shape.point(a, b).zip(shape.point(a + w, b + h));
            if bounds == m.bounds {
                return;
            }
            m.bounds = bounds;
            let mut ids = m.base.clone();
            for tile in g.tiles.borrow().values() {
                let (u, v, c, d) = shape.rect(tile.pos);
                if u < a + w && u + c > a && v < b + h && v + d > b {
                    ids.insert(tile.id.clone());
                }
            }
            g.select(ids);
        });
        let g = grid.clone();
        rect.connect_drag_end(move |_, _, _| {
            g.marquee.take();
            g.repaint()
        });
        overlay.add_controller(rect);

        let source = gtk::DragSource::new();
        source.set_actions(file_drag::actions());
        source.set_propagation_phase(gtk::PropagationPhase::Capture);
        let g = grid.clone();
        source.connect_prepare(move |s, x, y| {
            if !g.writable.get() {
                return None;
            }
            let id = g.hit(&s.widget()?, x, y)?;
            let tiles = g.tiles.borrow();
            let head = tiles.get(&id)?;
            let ids = g.selected.borrow();
            if !ids.contains(&id) {
                return None;
            }
            let mut from = vec![head.pos];
            from.extend(
                ids.iter()
                    .filter(|i| **i != id)
                    .filter_map(|i| tiles.get(i).map(|t| t.pos)),
            );
            let app = if from.len() == 1 {
                head.app.clone()
            } else {
                None
            };
            let dir = gio::File::for_path(g.desktop.borrow().as_str());
            let files: Vec<_> = ids.iter().map(|name| dir.child(name)).collect();
            let provider = file_drag::provider(&files, s.current_event_state());
            let movement = Movement(Rc::new(Batch {
                files,
                id,
                app,
                generation: g.generation.get(),
                from,
            }));
            Some(gdk::ContentProvider::new_union(&[
                gdk::ContentProvider::for_value(&movement.to_value()),
                provider,
                gdk::ContentProvider::for_bytes(
                    "application/x-uflinux-desktop-move",
                    &glib::Bytes::from_static(b"local"),
                ),
            ]))
        });
        let g = grid.clone();
        source.connect_drag_begin(move |_, drag| {
            let Some(m) = drag
                .content()
                .value(Movement::static_type())
                .ok()
                .and_then(|v| v.get::<Movement>().ok())
            else {
                return;
            };
            let map = g.tiles.borrow();
            let Some(anchor) = map.get(&m.0.id) else {
                return;
            };
            let snapshot = gtk::WidgetPaintable::new(Some(&anchor.widget)).current_image();
            let picture = gtk::Picture::for_paintable(&snapshot);
            picture.set_size_request(anchor.widget.width(), anchor.widget.height());
            let stack = gtk::Overlay::new();
            stack.set_child(Some(&picture));
            if m.0.from.len() > 1 {
                stack.add_css_class("desktop-stack");
                let badge = gtk::Label::new(Some(&m.0.from.len().to_string()));
                badge.add_css_class("desktop-count");
                badge.set_halign(gtk::Align::End);
                badge.set_valign(gtk::Align::Start);
                stack.add_overlay(&badge);
            }
            gtk::DragIcon::for_drag(drag).set_child(Some(&stack));
            drag.set_hotspot(anchor.widget.width() / 2, anchor.widget.height() / 2);
            for id in g.selected.borrow().iter() {
                if let Some(tile) = map.get(id) {
                    tile.widget.set_opacity(0.35)
                }
            }
        });
        let g = grid.clone();
        source.connect_drag_end(move |_, _, _| {
            for tile in g.tiles.borrow().values() {
                if tile.widget.opacity() < 1. {
                    tile.widget.set_opacity(1.)
                }
            }
            g.clear_drop();
        });
        overlay.add_controller(source);
        // A single target handles both desktop moves and incoming app IDs.
        // Nested targets can cancel each other's Wayland drop negotiation.
        let target = gtk::DropTarget::new(Movement::static_type(), file_drag::actions());
        target.set_types(&[
            Movement::static_type(),
            app_drag::app_type(),
            gdk::FileList::static_type(),
        ]);
        target.set_preload(true);
        let offered = Rc::new(Cell::new(gdk::DragAction::empty()));
        let initial = offered.clone();
        target.connect_accept(move |_, drop| {
            initial.set(file_drag::offered(drop));
            drop.formats().contains_type(Movement::static_type())
                || drop.formats().contains_type(app_drag::app_type())
                || drop.formats().contains_type(gdk::FileList::static_type())
                || drop.formats().contain_mime_type("text/uri-list")
                || drop.formats().contain_mime_type(app_drag::MIME)
        });
        let request = move |t: &gtk::DropTarget| {
            file_drag::mode(
                file_drag::keys(&t.current_drop()?, t.current_event_state()),
                offered.get(),
            )
        };
        let preview = request.clone();
        let g = grid.clone();
        let motion = move |t: &gtk::DropTarget, x: f64, y: f64| {
            if !g.writable.get() {
                return gdk::DragAction::empty();
            }
            let movement = t.value().and_then(|v| v.get::<Movement>().ok());
            let folder = g.folder_at(t, x, y, movement.as_ref().map(|m| m.0.as_ref()));
            g.highlight(folder.as_deref());
            if folder.is_none()
                && let Some(m) = movement
            {
                if g.destination(m.0, x, y).is_none() {
                    return gdk::DragAction::empty();
                }
                return gdk::DragAction::MOVE;
            }
            let Some(drop) = t.current_drop() else {
                return gdk::DragAction::empty();
            };
            file_drag::cursor(preview(t), drop.actions(), movement.is_some())
        };
        target.connect_enter(motion.clone());
        target.connect_motion(motion);
        let g = grid.clone();
        target.connect_leave(move |_| g.clear_drop());
        let g = grid.clone();
        let receive = move |t: &gtk::DropTarget, value: &glib::Value, x: f64, y: f64| {
            g.clear_drop();
            if !g.writable.get() {
                return false;
            }
            let movement = value.get::<Movement>().ok();
            let folder = g.folder_at(t, x, y, movement.as_ref().map(|m| m.0.as_ref()));
            if folder.is_some() || value.is::<gdk::FileList>() {
                let mut req =
                    json!({"desktop":*g.desktop.borrow(),"folder":folder,"ids":[],"writable":true});
                if let Ok(AppId(id)) = value.get::<AppId>() {
                    req["drop_app"] = json!(id);
                } else {
                    let Some(mode) = request(t) else { return false };
                    let files = if let Some(m) = movement {
                        m.0.files.clone()
                    } else if let Ok(files) = value.get::<gdk::FileList>() {
                        files.files()
                    } else {
                        return false;
                    };
                    if files.is_empty() {
                        return false;
                    }
                    req["uris"] = json!(
                        files
                            .iter()
                            .map(|f| f.uri().to_string())
                            .collect::<Vec<_>>()
                    );
                    req["mode"] = json!(mode);
                }
                glib::spawn_future_local(async move {
                    if let Err(e) = desktop_menu::call(&req).await {
                        eprintln!("desktop drop: {e}")
                    }
                });
                return true;
            }
            if let Ok(AppId(id)) = value.get::<AppId>() {
                let Some(pos) = g.shape.get().point(x, y) else {
                    return false;
                };
                send(
                    "CreateAppShortcut",
                    json!({
                        "method":"create-app-shortcut", "app_id":id,
                        "monitor":pos.monitor, "col":pos.col, "row":pos.row
                    }),
                );
                return true;
            }
            let Ok(Movement(m)) = value.get::<Movement>() else {
                return false;
            };
            let dest = g.destination(m.clone(), x, y);
            g.clear_drop();
            let Some(pos) = dest else { return false };
            if m.from.len() == 1 {
                send(
                    "Place",
                    json!({
                        "method":"place", "id":m.id, "monitor":pos.monitor, "col":pos.col, "row":pos.row
                    }),
                );
            } else {
                send(
                    "PlaceMany",
                    json!({
                        "method":"place-many", "generation":m.generation, "sources":m.from, "target":pos
                    }),
                );
            }
            true
        };
        target.connect_drop(receive);
        overlay.add_controller(target);
        grid
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn keeps_spacing_and_finds_nearest_fit() {
        let s = Shape {
            columns: 4,
            rows: 2,
            ..Default::default()
        };
        let p = |col, row| Pos {
            monitor: 0,
            col,
            row,
        };
        let group = [p(1, 0), p(0, 0)];
        let valid = anchors(s, &group, [p(1, 0), p(0, 0), p(2, 1)].into_iter());
        assert_eq!(nearest(&valid, p(2, 1)), Some(p(2, 0)));
        assert_eq!(nearest(&valid, p(0, 1)), Some(p(1, 1)));
        assert_eq!(
            nearest(
                &anchors(Shape { columns: 1, ..s }, &group, std::iter::empty()),
                p(0, 0)
            ),
            None
        );
    }
}
