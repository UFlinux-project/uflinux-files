//! The sidebar uses symbolic icons. Folder views share these full-colour assets.
use std::path::{Path, PathBuf};
use ufm_core::paths;

struct Folder {
    path: PathBuf,
    name: &'static str,
    icon: gio::BytesIcon,
}

macro_rules! artwork {
    ($name:literal) => {
        gio::BytesIcon::new(&glib::Bytes::from_static(include_bytes!(concat!(
            "../../../../data/papirus/",
            $name,
            ".svg"
        ))))
    };
}

macro_rules! folder {
    ($path:expr, $name:literal) => {
        Folder {
            path: $path,
            name: $name,
            icon: artwork!($name),
        }
    };
}

thread_local! {
    static ORDINARY: gio::BytesIcon = artwork!("folder");
    static RECENT: gio::BytesIcon = artwork!("folder-recent");
    static STARRED: gio::BytesIcon = artwork!("folder-favorites");
    static NETWORK: gio::BytesIcon = artwork!("folder-network");

    // Match the configured path, never a basename in an unrelated directory.
    // Home comes first because disabled XDG directories can point to it.
    static FOLDERS: [Folder; 9] = [
        folder!(paths::home(), "user-home"),
        folder!(paths::desktop_dir(), "user-desktop"),
        folder!(paths::user_dir("XDG_DOCUMENTS_DIR", "Documents"), "folder-documents"),
        folder!(paths::user_dir("XDG_DOWNLOAD_DIR", "Downloads"), "folder-download"),
        folder!(paths::user_dir("XDG_PICTURES_DIR", "Pictures"), "folder-pictures"),
        folder!(paths::user_dir("XDG_MUSIC_DIR", "Music"), "folder-music"),
        folder!(paths::user_dir("XDG_VIDEOS_DIR", "Videos"), "folder-videos"),
        folder!(paths::user_dir("XDG_TEMPLATES_DIR", "Templates"), "folder-templates"),
        folder!(paths::user_dir("XDG_PUBLICSHARE_DIR", "Public"), "folder-publicshare"),
    ];
}

pub fn name(path: &Path) -> Option<&'static str> {
    FOLDERS.with(|items| items.iter().find(|f| f.path == path).map(|f| f.name))
}

pub fn location(name: &str) -> Option<ufm_core::Location> {
    FOLDERS.with(|items| {
        items
            .iter()
            .find(|f| f.name == name)
            .map(|f| ufm_core::Location::file(f.path.clone()))
    })
}

pub fn icon(name: &str) -> Option<gio::BytesIcon> {
    let cached = match name {
        "folder" => &ORDINARY,
        "document-open-recent" => &RECENT,
        "starred" => &STARRED,
        "network-workgroup" => &NETWORK,
        _ => {
            return FOLDERS.with(|items| {
                items
                    .iter()
                    .find(|f| f.name == name)
                    .map(|f| f.icon.clone())
            });
        }
    };
    Some(cached.with(Clone::clone))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn regular_and_virtual_folders_have_distinct_bundled_artwork() {
        let icons = [
            "folder",
            "document-open-recent",
            "starred",
            "network-workgroup",
            "user-desktop",
        ]
        .map(|name| icon(name).unwrap().bytes());
        for (i, svg) in icons.iter().enumerate() {
            assert!(svg.starts_with(b"<svg"));
            assert!(!icons[..i].contains(svg));
        }
        assert!(icon("text-x-generic").is_none());
    }

    #[test]
    fn folder_artwork_is_specific_to_the_configured_path() {
        assert_eq!(name(&paths::home()), Some("user-home"));
        assert_eq!(name(&paths::home().join("unrelated/Pictures")), None);
        FOLDERS.with(|items| {
            for f in items {
                assert!(icon(f.name).unwrap().bytes().starts_with(b"<svg"));
            }
        });
    }
}
