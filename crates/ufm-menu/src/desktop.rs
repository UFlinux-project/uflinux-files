//! Desktop requests and their serializable, read-only menu descriptions.
use crate::{create, links, mark, popup};
use gio::prelude::*;
use serde_json::{Value, json};
use std::path::Path;
use ufm_core::{
    Location, Starred,
    config::Bookmarks,
    entry::{Entry, EntryFlags},
    paths,
};
use ufm_desktop_ipc::{RENDERER_NAME, valid_id};
use ufm_vfs::Readers;

pub const MENU_PATH: &str = "/org/uflinux/Files/DesktopMenu";
pub const XML: &str = r#"<node><interface name="org.uflinux.Files.DesktopMenu1">
<method name="Request"><arg type="s" direction="in"/><arg type="s" direction="out"/></method>
</interface></node>"#;

pub async fn is_renderer(connection: &gio::DBusConnection, sender: Option<String>) -> bool {
    let owner = connection
        .call_future(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "GetNameOwner",
            Some(&(RENDERER_NAME,).to_variant()),
            None,
            gio::DBusCallFlags::NO_AUTO_START,
            1000,
        )
        .await
        .ok()
        .map(|v| v.child_get::<String>(0));
    owner.is_some() && owner == sender
}

/// Run on a worker. The provider has no command handlers, even for requests
/// from the renderer. Build and serialize the model on the same thread.
pub fn preview(request: &str) -> Option<String> {
    let request: Value = serde_json::from_str(request).ok()?;
    if ["action", "mode", "drop_app"]
        .iter()
        .any(|key| request.get(key).is_some())
    {
        return None;
    }
    Some(Selection::from_request(request)?.rows().to_string())
}

pub struct Selection {
    pub request: Value,
    pub folder: Location,
    pub picked: Vec<Entry>,
    bookmarked: bool,
    pub writable: bool,
}

impl Selection {
    pub fn load(request: &str) -> Option<Self> {
        Self::from_request(serde_json::from_str(request).ok()?)
    }

    fn from_request(request: Value) -> Option<Self> {
        let dir = paths::desktop_dir();
        if !dir.is_absolute()
            || dir == paths::home()
            || dir != Path::new(request["desktop"].as_str()?)
            || !dir.is_dir()
        {
            return None;
        }
        let dropping = request.get("mode").is_some() || request.get("drop_app").is_some();
        let dir = if dropping && !request["folder"].is_null() {
            let id = request["folder"].as_str()?;
            if !valid_id(id) || !dir.join(id).is_dir() {
                return None;
            }
            dir.join(id)
        } else {
            dir
        };
        let ids = request["ids"].as_array()?;
        let mut picked = Vec::with_capacity(ids.len());
        let readers = Readers::local_only();
        for id in ids {
            let id = id.as_str()?;
            if !valid_id(id) {
                return None;
            }
            let mut entry = readers.metadata(&Location::file(dir.join(id))).ok()?;
            links::describe(&mut entry);
            picked.push(entry);
        }
        let writable = request["writable"] == true
            && gio::File::for_path(&dir)
                .query_info(
                    "access::can-write",
                    gio::FileQueryInfoFlags::NONE,
                    gio::Cancellable::NONE,
                )
                .is_ok_and(|i| i.boolean("access::can-write"));
        let folder = Location::file(dir);
        let bookmarked = !dropping
            && picked.is_empty()
            && Bookmarks::load(&Bookmarks::path())
                .unwrap_or_default()
                .find(&folder)
                .is_some();
        if !picked.is_empty() {
            Starred::load(&Starred::path())
                .unwrap_or_default()
                .stamp(&mut picked)
        }
        Some(Self {
            request,
            folder,
            picked,
            bookmarked,
            writable,
        })
    }

    pub fn rows(&self) -> Value {
        let picked = &self.picked;
        let single = if let [entry] = picked.as_slice() {
            Some(entry)
        } else {
            None
        };
        let paste = self.writable && self.request["paste"] == true;
        let scope = popup::Scope {
            in_current: true,
            pastable: paste,
            bookmarked: self.bookmarked,
            starred: all_starred(picked),
            openable: single.is_some_and(popup::openable),
            extracting: single
                .is_some_and(|e| !e.kind.is_dir() && popup::container_of(&e.location).is_some()),
        };
        let model = popup::compact(
            picked,
            scope,
            false,
            self.writable && create::source_folder(picked).is_some(),
        );
        links::menu(&model, picked, self.writable, paste);
        bluetooth_menu(&model, picked);
        let extra = gio::Menu::new();
        if picked.is_empty() {
            if let Some(row) = popup::terminal_row(&self.folder) {
                extra.append_item(&row.item())
            }
            extra.append_item(&popup::menu_item(
                mark("Open Desktop in Files"),
                "win.desktop",
                "folder-open-symbolic",
            ));
            model.append_section(None, &extra);
            let settings = gio::Menu::new();
            settings.append_item(&popup::menu_item(
                mark("Change Wallpaper"),
                "win.appearance",
                "preferences-desktop-wallpaper-symbolic",
            ));
            settings.append_item(&popup::menu_item(
                mark("Display Settings"),
                "win.displays",
                "video-display-symbolic",
            ));
            model.append_section(None, &settings);
        } else if single.is_some() {
            extra.append_item(&popup::menu_item(
                mark("Show in Files"),
                "win.reveal",
                "folder-open-symbolic",
            ));
            model.append_section(None, &extra);
        }
        encode(model.upcast_ref(), self.writable)
    }
}

fn encode(model: &gio::MenuModel, writable: bool) -> Value {
    let mut result = Vec::new();
    for i in 0..model.n_items() {
        let attr = |name| model.item_attribute_value(i, name, None);
        let string = |name| attr(name).and_then(|v| v.str().map(str::to_owned));
        let icon = attr("icon")
            .and_then(|v| gio::Icon::deserialize(&v))
            .and_then(|i| i.to_string())
            .map(|s| s.to_string());
        let mut row = json!({"label":string("label"),"icon":icon});
        if let Some(action) = string("action") {
            let Some(key) = action.strip_prefix("win.") else {
                continue;
            };
            if matches!(
                key,
                "move-other" | "copy-other" | "folder-split" | "desktop-shortcut"
            ) || !writable
                && matches!(
                    key,
                    "new-folder" | "rename" | "delete" | "trash" | "cut" | "extract"
                )
            {
                continue;
            }
            row["action"] = json!(key);
            row["target"] = json!(string("target"));
        } else {
            let Some((kind, child)) = ["section", "submenu"]
                .into_iter()
                .find_map(|k| model.item_link(i, k).map(|child| (k, child)))
            else {
                continue;
            };
            let items = encode(&child, writable);
            if items.as_array().is_none_or(Vec::is_empty) {
                continue;
            }
            row[kind] = items;
        }
        result.push(row);
    }
    Value::Array(result)
}

/// Whether every row a menu covers already carries a star. An empty selection
/// counts as not starred: over the background there is no row to unstar, and the
/// menu leaves the command out there anyway.
pub fn all_starred(picked: &[Entry]) -> bool {
    !picked.is_empty()
        && picked
            .iter()
            .all(|entry| entry.flags.contains(EntryFlags::STARRED))
}

pub fn bluetooth_paths(entries: &[Entry]) -> Option<Vec<&Path>> {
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

pub fn bluetooth_menu(model: &gio::Menu, picked: &[Entry]) {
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

pub fn allowed(rows: &Value, key: &str, target: &Value) -> bool {
    rows.as_array().is_some_and(|items| {
        items.iter().any(|r| {
            r["action"] == key && &r["target"] == target
                || allowed(&r["section"], key, target)
                || allowed(&r["submenu"], key, target)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_listed_actions_with_exact_targets_are_accepted() {
        let menu = gio::Menu::new();
        let section = gio::Menu::new();
        section.append_item(&popup::menu_item(
            "Delete",
            "win.delete",
            "edit-delete-symbolic",
        ));
        section.append_item(&popup::menu_item("Copy", "win.copy", "edit-copy-symbolic"));
        section.append_item(&popup::submenu(
            "Compress",
            &create::formats(),
            "package-x-generic-symbolic",
        ));
        menu.append_section(None, &section);
        let rows = encode(menu.upcast_ref(), true);
        assert!(allowed(&rows, "compress", &json!(".zip")));
        assert!(!allowed(&rows, "compress", &json!("not-a-format")));
        assert!(allowed(&rows, "delete", &Value::Null));
        assert!(!allowed(&rows, "paste", &Value::Null));
        let readonly = encode(menu.upcast_ref(), false);
        assert!(allowed(&readonly, "copy", &Value::Null));
        assert!(!allowed(&readonly, "delete", &Value::Null));
    }
}
