//! The provider supplies menu rows. Clipboard ownership stays with the focused renderer.
use super::desktop_grid::SendRequest;
use gtk::{gdk, gio, glib, prelude::*};
use serde_json::{Value, json};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

const COPIED: &str = "x-special/gnome-copied-files";
const URIS: &str = "text/uri-list";
#[derive(Default)]
pub struct Menu {
    serial: Cell<u64>,
    popup: RefCell<Option<gtk::PopoverMenu>>,
}
struct Selection {
    request: Value,
    send: Rc<SendRequest>,
    clipboard: gdk::Clipboard,
}

// Only menu descriptions go to the running icon provider. The full Files
// service still validates and executes commands, including drag and drop.
async fn preview(request: &Value) -> Result<Value, glib::Error> {
    match request_menu(
        request,
        "org.uflinux.FileManager.Desktop1",
        gio::DBusCallFlags::NO_AUTO_START,
        1000,
    )
    .await
    {
        Ok(rows) => Ok(rows),
        // Older providers do not export DesktopMenu1. Preserve their Files path.
        Err(_) => call(request).await,
    }
}

pub(super) async fn call(request: &Value) -> Result<Value, glib::Error> {
    request_menu(request, "org.uflinux.Files", gio::DBusCallFlags::NONE, 5000).await
}

async fn request_menu(
    request: &Value,
    destination: &str,
    flags: gio::DBusCallFlags,
    timeout: i32,
) -> Result<Value, glib::Error> {
    let bus = gio::bus_get_future(gio::BusType::Session).await?;
    let result = bus
        .call_future(
            Some(destination),
            "/org/uflinux/Files/DesktopMenu",
            "org.uflinux.Files.DesktopMenu1",
            "Request",
            Some(&(request.to_string(),).to_variant()),
            None,
            flags,
            timeout,
        )
        .await?;
    Ok(serde_json::from_str(&result.child_get::<String>(0)).unwrap_or_default())
}

impl Selection {
    fn activate(&self, action: &str, target: Option<&str>) {
        let ids = self.request["ids"].as_array().unwrap();
        match action {
            "open" | "reveal" | "trash" if ids.len() == 1 => {
                let method = match action {
                    "open" => "Launch",
                    "reveal" => "Reveal",
                    _ => "Trash",
                };
                (self.send)(method, json!({"method":method.to_lowercase(),"id":ids[0]}));
            }
            "copy" | "cut" => {
                if ids.is_empty() {
                    return;
                }
                let dir = gio::File::for_path(self.request["desktop"].as_str().unwrap());
                let files = ids
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|id| dir.child(id))
                    .collect::<Vec<_>>();
                let uris = files
                    .iter()
                    .map(|f| f.uri().to_string())
                    .collect::<Vec<_>>()
                    .join("\r\n");
                let provider = gdk::ContentProvider::new_union(&[
                    gdk::ContentProvider::for_bytes(
                        COPIED,
                        &glib::Bytes::from_owned(format!("{action}\n{uris}").into_bytes()),
                    ),
                    gdk::ContentProvider::for_bytes(
                        URIS,
                        &glib::Bytes::from_owned(format!("{uris}\r\n").into_bytes()),
                    ),
                    gdk::ContentProvider::for_value(&gdk::FileList::from_array(&files).to_value()),
                ]);
                if let Err(e) = self.clipboard.set_content(Some(&provider)) {
                    eprintln!("desktop clipboard: {e}")
                }
            }
            "appearance" | "displays" => {
                if let Err(e) = gio::Subprocess::newv(
                    &[
                        "uflinux-settings".as_ref(),
                        "--page".as_ref(),
                        action.as_ref(),
                    ],
                    gio::SubprocessFlags::NONE,
                ) {
                    eprintln!("desktop settings: {e}")
                }
            }
            _ => {
                let mut request = self.request.clone();
                request["action"] = json!(action);
                request["target"] = json!(target);
                glib::spawn_future_local(async move {
                    if let Err(e) = call(&request).await {
                        eprintln!("desktop action: {e}")
                    }
                });
            }
        }
    }
}

fn rows(
    data: &Value,
    actions: &gio::SimpleActionGroup,
    selection: &Rc<Selection>,
    counter: &mut usize,
) -> gio::Menu {
    let menu = gio::Menu::new();
    for row in data.as_array().into_iter().flatten() {
        if row["section"].is_array() {
            menu.append_section(None, &rows(&row["section"], actions, selection, counter));
            continue;
        }
        let label = row["label"].as_str();
        let item = if row["submenu"].is_array() {
            gio::MenuItem::new_submenu(label, &rows(&row["submenu"], actions, selection, counter))
        } else if let Some(key) = row["action"].as_str() {
            *counter += 1;
            let name = format!("item{counter}");
            let action = gio::SimpleAction::new(&name, None);
            let selection = selection.clone();
            let key = key.to_owned();
            let target = row["target"].as_str().map(str::to_owned);
            action.connect_activate(move |_, _| selection.activate(&key, target.as_deref()));
            actions.add_action(&action);
            gio::MenuItem::new(label, Some(&format!("desk.{name}")))
        } else {
            continue;
        };
        if let Some(icon) = row["icon"].as_str() {
            if let Ok(icon) = gio::Icon::for_string(icon) {
                item.set_icon(&icon)
            }
        }
        menu.append_item(&item);
    }
    menu
}

fn show_icons(widget: &gtk::Widget) {
    let row = widget.accessible_role() == gtk::AccessibleRole::MenuItem;
    let mut child = widget.first_child();
    while let Some(w) = child {
        child = w.next_sibling();
        if row
            && let Some(image) = w.downcast_ref::<gtk::Image>()
            && image.gicon().is_some()
        {
            image.set_margin_end(10);
            image.set_visible(true)
        } else {
            show_icons(&w)
        }
    }
}

impl Menu {
    pub fn visible(&self) -> bool {
        self.popup.borrow().is_some()
    }
    pub fn close(&self) {
        self.serial.set(self.serial.get().wrapping_add(1));
        let old = self.popup.take();
        if let Some(p) = old {
            p.popdown();
        }
    }
    pub fn show(
        self: &Rc<Self>,
        widget: &gtk::Widget,
        point: (f64, f64),
        mut request: Value,
        send: Rc<SendRequest>,
        shortcut: Option<&'static str>,
    ) {
        self.close();
        let serial = self.serial.get();
        let clipboard = widget.clipboard();
        let formats = clipboard.formats();
        request["paste"] = json!(
            formats.contain_mime_type(COPIED)
                || formats.contain_mime_type(URIS)
                || formats.contains_type(gdk::FileList::static_type())
        );
        let selection = Rc::new(Selection {
            clipboard,
            send,
            request,
        });
        if let Some(action @ ("cut" | "copy")) = shortcut {
            if action == "copy" || selection.request["writable"] == true {
                selection.activate(action, None);
            }
            return;
        }
        let weak = Rc::downgrade(self);
        let parent = widget.downgrade();
        glib::spawn_future_local(async move {
            let reply = preview(&selection.request).await;
            let (Some(menu), Some(parent)) = (weak.upgrade(), parent.upgrade()) else {
                return;
            };
            if serial != menu.serial.get() || !parent.is_mapped() {
                return;
            }
            let model = reply.unwrap_or_else(|e| {
                eprintln!("desktop menu: {e}");
                let ids = selection.request["ids"].as_array().unwrap();
                if ids.len() != 1 {
                    return Value::Null;
                }
                let mut basic = vec![
                    json!({"label":crate::tr("Open"), "action":"open", "icon":"document-open-symbolic"}),
                    json!({"label":crate::tr("Show in Files"), "action":"reveal", "icon":"folder-open-symbolic"}),
                ];
                if selection.request["writable"] == true {
                    basic.push(json!({
                        "label":crate::tr("Move to Trash"),
                        "action":"trash", "icon":"user-trash-symbolic"
                    }));
                }
                Value::Array(basic)
            });
            if let Some(key) = shortcut {
                if contains(&model, key) {
                    selection.activate(key, None)
                }
                return;
            }
            let actions = gio::SimpleActionGroup::new();
            let model = rows(&model, &actions, &selection, &mut 0);
            if model.n_items() == 0 {
                return;
            }
            let p = gtk::PopoverMenu::from_model(Some(&model));
            p.insert_action_group("desk", Some(&actions));
            p.set_halign(gtk::Align::Start);
            p.set_has_arrow(false);
            p.set_parent(&parent);
            p.set_pointing_to(Some(&gdk::Rectangle::new(
                point.0 as i32,
                point.1 as i32,
                1,
                1,
            )));
            let previous = parent.root().and_then(|r| r.focus()).map(|w| w.downgrade());
            p.connect_closed(move |p| {
                if let Some(menu) = weak.upgrade()
                    && menu.serial.get() == serial
                {
                    menu.popup.take();
                    if let Some(widget) = previous.as_ref().and_then(glib::WeakRef::upgrade) {
                        widget.grab_focus();
                    }
                }
                let p = p.clone();
                glib::idle_add_local_once(move || {
                    if p.parent().is_some() {
                        p.unparent()
                    }
                });
            });
            menu.popup.replace(Some(p.clone()));
            p.popup();
            show_icons(p.upcast_ref());
        });
    }
}
fn contains(rows: &Value, key: &str) -> bool {
    rows.as_array().is_some_and(|items| {
        items.iter().any(|r| {
            r["action"] == key || contains(&r["section"], key) || contains(&r["submenu"], key)
        })
    })
}
