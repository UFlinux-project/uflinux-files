//! Shortcut metadata and link actions.
use crate::{mark, popup};
use gio::prelude::*;
use ufm_core::entry::{Entry, EntryFlags};
use ufm_links::Target;

pub fn describe(entry: &mut Entry) {
    if !entry.name.ends_with(".desktop") && !entry.flags.contains(EntryFlags::SYMLINK) {
        return;
    }
    let Some(path) = entry.location.as_path() else {
        return;
    };
    if !entry.location.is_real() {
        return;
    }
    let linked = entry.flags.contains(EntryFlags::SYMLINK);
    let app = if linked {
        ufm_links::application_link(path)
    } else if entry.kind == ufm_core::EntryKind::File
        && entry.size <= 65536
        && path.symlink_metadata().is_ok_and(|m| m.is_file())
    {
        gio::DesktopAppInfo::from_filename(path)
    } else {
        None
    };
    if let Some(app) = app {
        entry.flags.insert(EntryFlags::APPLICATION);
        entry.icon_key = app
            .icon()
            .and_then(|icon| icon.to_string())
            .map_or_else(|| "application-x-executable".into(), |s| s.to_string());
        return;
    }
    if linked {
        return;
    }
    if let Ok(Some(shortcut)) = ufm_links::read(path) {
        entry.flags.insert(EntryFlags::SHORTCUT);
        entry.icon_key = shortcut.target.icon().into();
        if let Target::Local(target) = shortcut.target {
            entry.flags.set(EntryFlags::BROKEN, !target.exists());
        }
    }
}

pub fn menu(model: &gio::Menu, picked: &[Entry], writable: bool, paste: bool) {
    let section = gio::Menu::new();
    let add = |title, action, icon| section.append_item(&popup::menu_item(title, action, icon));
    if picked.is_empty() {
        if writable {
            add(
                mark("New Shortcut…"),
                "win.new-shortcut",
                "list-add-symbolic",
            );
        }
        if paste {
            add(
                mark("Paste as Link"),
                "win.paste-link",
                "edit-paste-symbolic",
            );
        }
    } else if picked.iter().all(|e| e.location.is_real()) {
        if let [entry] = picked
            && entry
                .flags
                .intersects(EntryFlags::SYMLINK | EntryFlags::SHORTCUT)
            && entry.icon_key != "web-browser"
        {
            add(
                mark("Open Target Location"),
                "win.link-location",
                "folder-open-symbolic",
            );
        }
        if writable {
            add(
                mark("Create Symbolic Link"),
                "win.symlink",
                "insert-link-symbolic",
            );
        }
        add(
            mark("Create Desktop Shortcut"),
            "win.desktop-shortcut",
            "user-desktop-symbolic",
        );
    }
    if section.n_items() > 0 {
        model.append_section(None, &section);
    }
}
