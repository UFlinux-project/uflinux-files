//! A virtual page with its own selection. Application metadata never becomes
//! a file selection, so file operations cannot reach the installed entries.
use super::app_drag;
use gtk::{gdk, prelude::*};
use std::{cell::Cell, rc::Rc};

#[derive(PartialEq, Eq)]
struct App {
    id: String,
    name: String,
    icon: String,
}

fn catalog() -> Vec<App> {
    let mut apps = gio::AppInfo::all()
        .into_iter()
        .filter(|info| info.should_show())
        .filter_map(|info| {
            Some(App {
                id: info.id()?.to_string(),
                name: info.display_name().to_string(),
                icon: info
                    .icon()
                    .and_then(|i| i.to_string())
                    .map_or_else(|| "application-x-executable".into(), |s| s.to_string()),
            })
        })
        .collect::<Vec<_>>();
    apps.sort_by(|a, b| {
        glib::GString::from(&a.name)
            .as_gstr()
            .collate(&b.name)
            .then_with(|| a.id.cmp(&b.id))
    });
    apps.dedup_by(|a, b| a.id == b.id);
    apps
}

pub fn icon(image: &gtk::Image, name: &str, size: i32) {
    // Adding the generic icon to GThemedIcon can mask a real app icon
    // inherited from hicolor. Exhaust the app's own names first.
    if let Ok(icon) = gio::Icon::for_string(name)
        && (icon.is::<gio::FileIcon>()
            || gtk::IconTheme::for_display(&image.display()).has_gicon(&icon))
    {
        image.set_from_gicon(&icon);
    } else {
        image.set_icon_name(Some("application-x-executable"));
    }
    image.set_pixel_size(size);
}

thread_local! {static CATALOG:std::cell::RefCell<std::rc::Weak<Catalog>>=Default::default();}
struct Catalog {
    model: gio::ListStore,
    pages: std::cell::RefCell<Vec<std::rc::Weak<Page>>>,
    busy: Cell<bool>,
    dirty: Cell<bool>,
    monitor: gio::AppInfoMonitor,
    handler: Cell<Option<glib::SignalHandlerId>>,
}
impl Drop for Catalog {
    fn drop(&mut self) {
        if let Some(h) = self.handler.take() {
            self.monitor.disconnect(h)
        }
    }
}
impl Catalog {
    fn shared() -> Rc<Self> {
        CATALOG.with_borrow_mut(|slot| {
            if let Some(value) = slot.upgrade() {
                return value;
            }
            let value = Rc::new(Self {
                model: gio::ListStore::new::<glib::BoxedAnyObject>(),
                pages: Default::default(),
                busy: Cell::new(false),
                dirty: Cell::new(true),
                monitor: gio::AppInfoMonitor::get(),
                handler: Cell::new(None),
            });
            let weak = Rc::downgrade(&value);
            value
                .handler
                .set(Some(value.monitor.connect_changed(move |_| {
                    if let Some(c) = weak.upgrade() {
                        c.dirty.set(true);
                        c.load();
                    }
                })));
            *slot = Rc::downgrade(&value);
            value
        })
    }
    fn visible(&self) -> Vec<Rc<Page>> {
        let mut pages = self.pages.borrow_mut();
        pages.retain(|p| p.strong_count() > 0);
        pages
            .iter()
            .filter_map(std::rc::Weak::upgrade)
            .filter(|p| p.widget.is_mapped())
            .collect()
    }
    fn load(self: &Rc<Self>) {
        if !self.dirty.get() || self.busy.get() || self.visible().is_empty() {
            return;
        }
        self.busy.set(true);
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let Some(c) = weak.upgrade() else { return };
            c.dirty.set(false);
            let result = gio::spawn_blocking(catalog).await;
            c.busy.set(false);
            if c.dirty.get() {
                c.load();
                return;
            }
            let Ok(apps) = result else {
                c.dirty.set(true);
                for p in c.visible() {
                    p.error(&crate::tr("Applications could not be loaded"))
                }
                return;
            };
            // Preserve stable rows and selections around an install/update.
            let equal = |i: usize, app: &App| {
                c.model
                    .item(i as u32)
                    .and_downcast::<glib::BoxedAnyObject>()
                    .is_some_and(|o| &*o.borrow::<App>() == app)
            };
            let old = c.model.n_items() as usize;
            let len = old.min(apps.len());
            let start = (0..len).take_while(|&i| equal(i, &apps[i])).count();
            let end = (0..len - start)
                .take_while(|&i| equal(old - 1 - i, &apps[apps.len() - 1 - i]))
                .count();
            if start + end != old || old != apps.len() {
                let n = apps.len() - start - end;
                let rows = apps
                    .into_iter()
                    .skip(start)
                    .take(n)
                    .map(glib::BoxedAnyObject::new)
                    .collect::<Vec<_>>();
                c.model
                    .splice(start as u32, (old - start - end) as u32, &rows);
            }
            for p in c.visible() {
                p.count()
            }
        });
    }
}
pub struct Page {
    pub widget: adw::ToastOverlay,
    catalog: Rc<Catalog>,
    view: std::rc::Weak<super::view::View>,
}

fn app_at(item: &gtk::ListItem) -> Option<glib::BoxedAnyObject> {
    item.item()?.downcast().ok()
}

impl Page {
    pub fn new(view: std::rc::Weak<super::view::View>) -> Rc<Self> {
        let page = Rc::new(Self {
            widget: adw::ToastOverlay::new(),
            catalog: Catalog::shared(),
            view,
        });
        page.catalog.pages.borrow_mut().push(Rc::downgrade(&page));
        let weak = Rc::downgrade(&page);
        page.widget.connect_map(move |_| {
            if let Some(page) = weak.upgrade() {
                page.refresh();
            }
        });
        let factory = gtk::SignalListItemFactory::new();
        let weak = Rc::downgrade(&page);
        factory.connect_setup(move |_, object| {
            let item = object.downcast_ref::<gtk::ListItem>().unwrap();
            let tile = gtk::Box::new(gtk::Orientation::Vertical, 6);
            tile.set_width_request(112);
            tile.set_margin_top(10);
            tile.set_margin_bottom(10);
            let image = gtk::Image::new();
            tile.append(&image);
            let label = gtk::Label::new(None);
            label.set_wrap(true);
            label.set_lines(2);
            label.set_max_width_chars(14);
            label.set_ellipsize(gtk::pango::EllipsizeMode::End);
            label.set_justify(gtk::Justification::Center);
            tile.append(&label);
            let drag = gtk::DragSource::new();
            drag.set_actions(gdk::DragAction::COPY);
            let row = item.downgrade();
            let picture = image.downgrade();
            drag.connect_prepare(move |drag, _, _| {
                if let Some(image) = picture.upgrade() {
                    drag.set_icon(Some(&gtk::WidgetPaintable::new(Some(&image))), 32, 32);
                }
                app_drag::content(&app_at(&row.upgrade()?)?.borrow::<App>().id)
            });
            tile.add_controller(drag);
            let click = gtk::GestureClick::new();
            click.set_button(3);
            let row = item.downgrade();
            let owner = weak.clone();
            click.connect_pressed(move |gesture, _, x, y| {
                if let (Some(page), Some(row), Some(widget)) =
                    (owner.upgrade(), row.upgrade(), gesture.widget())
                    && let Some(data) = app_at(&row)
                {
                    page.menu(&widget, &data.borrow::<App>().id, x as i32, y as i32);
                }
            });
            tile.add_controller(click);
            item.set_child(Some(&tile));
        });
        factory.connect_bind(|_, object| {
            let item = object.downcast_ref::<gtk::ListItem>().unwrap();
            let data = app_at(item).unwrap();
            let app = data.borrow::<App>();
            let tile = item.child().unwrap();
            icon(
                &tile.first_child().and_downcast::<gtk::Image>().unwrap(),
                &app.icon,
                64,
            );
            tile.last_child()
                .and_downcast::<gtk::Label>()
                .unwrap()
                .set_text(&app.name);
            tile.set_tooltip_text(Some(&app.name));
            tile.update_property(&[gtk::accessible::Property::Label(&app.name)]);
        });
        let grid = gtk::GridView::new(
            Some(gtk::SingleSelection::new(Some(page.catalog.model.clone()))),
            Some(factory),
        );
        grid.set_max_columns(24);
        grid.set_single_click_activate(false);
        let weak = Rc::downgrade(&page);
        grid.connect_activate(move |_, i| {
            if let Some(page) = weak.upgrade()
                && let Some(data) = page
                    .catalog
                    .model
                    .item(i)
                    .and_downcast::<glib::BoxedAnyObject>()
            {
                page.open(&data.borrow::<App>().id, false);
            }
        });
        let scroll = gtk::ScrolledWindow::builder()
            .child(&grid)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .build();
        page.widget.set_child(Some(&scroll));
        page
    }

    fn count(&self) {
        if let Some(view) = self.view.upgrade() {
            view.set_status(Some(&super::row::format_items(u64::from(
                self.catalog.model.n_items(),
            ))))
        }
    }
    pub fn refresh(&self) {
        self.count();
        self.catalog.load()
    }
    pub fn invalidate(&self) {
        self.catalog.dirty.set(true);
        self.catalog.load()
    }

    fn error(&self, message: &str) {
        self.widget.add_toast(adw::Toast::new(message));
    }

    fn open(&self, id: &str, store: bool) {
        let Some(app) = ufm_links::installed(id) else {
            self.error(&crate::tr("Application unavailable"));
            return;
        };
        let context = self.widget.display().app_launch_context();
        let result = if store {
            let uri = format!("appstream://{}", glib::Uri::escape_string(id, None, false));
            gio::DesktopAppInfo::new("org.uflinux.Software.desktop")
                .ok_or_else(|| crate::tr("UFlinux Store is unavailable"))
                .and_then(|store| {
                    ufm_links::preferred(store)
                        .launch_uris(&[&uri], Some(&context))
                        .map_err(|e| e.to_string())
                })
        } else {
            ufm_links::preferred(app)
                .launch(&[], Some(&context))
                .map_err(|e| e.to_string())
        };
        if let Err(message) = result {
            self.error(&message);
        }
    }

    fn menu(self: &Rc<Self>, widget: &gtk::Widget, id: &str, x: i32, y: i32) {
        let menu = gtk::Popover::new();
        menu.set_parent(widget);
        menu.set_pointing_to(Some(&gdk::Rectangle::new(x, y, 1, 1)));
        let actions = gtk::Box::new(gtk::Orientation::Vertical, 0);
        for (text, store) in [
            (crate::tr("Open"), false),
            (crate::tr("Show in UFlinux Store"), true),
        ] {
            let button = gtk::Button::with_label(&text);
            button.add_css_class("flat");
            let id = id.to_owned();
            let weak = Rc::downgrade(self);
            let popup = menu.downgrade();
            button.connect_clicked(move |_| {
                if let Some(popup) = popup.upgrade() {
                    popup.popdown();
                }
                if let Some(page) = weak.upgrade() {
                    page.open(&id, store);
                }
            });
            actions.append(&button);
        }
        menu.set_child(Some(&actions));
        menu.connect_closed(|menu| menu.unparent());
        menu.popup();
    }
}
