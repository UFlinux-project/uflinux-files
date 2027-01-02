//! Archive format choices and selection checks shared by Files and the desktop.
use gio::prelude::*;
use std::path::{Path, PathBuf};
use ufm_core::Entry;

pub struct Format {
    pub extension: &'static str,
    label: &'static str,
    pub args: &'static [&'static str],
}

pub const FORMATS: &[Format] = &[
    Format {
        extension: ".zip",
        label: "ZIP",
        args: &["--format", "zip"],
    },
    Format {
        extension: ".7z",
        label: "7z",
        args: &["--format", "7zip"],
    },
    Format {
        extension: ".rar",
        label: "RAR",
        args: &[],
    },
    Format {
        extension: ".tar",
        label: "TAR",
        args: &["--format", "pax"],
    },
    Format {
        extension: ".tar.gz",
        label: "TAR.GZ",
        args: &["--format", "pax", "-z"],
    },
    Format {
        extension: ".tar.bz2",
        label: "TAR.BZ2",
        args: &["--format", "pax", "-j"],
    },
    Format {
        extension: ".tar.xz",
        label: "TAR.XZ",
        args: &["--format", "pax", "-J"],
    },
    Format {
        extension: ".tar.zst",
        label: "TAR.ZST",
        args: &["--format", "pax", "--zstd"],
    },
];

pub fn formats() -> gio::Menu {
    let menu = gio::Menu::new();
    for format in FORMATS {
        let item =
            crate::popup::menu_item(format.label, "win.compress", "package-x-generic-symbolic");
        item.set_action_and_target_value(
            Some("win.compress"),
            Some(&format.extension.to_variant()),
        );
        menu.append_item(&item);
    }
    menu
}

pub fn format_for(extension: &str) -> Option<&'static Format> {
    FORMATS.iter().find(|format| format.extension == extension)
}

pub fn source_folder(entries: &[Entry]) -> Option<PathBuf> {
    let folder = entries.first()?.location.as_path()?.parent()?;
    entries
        .iter()
        .all(|entry| {
            entry.location.is_real()
                && entry.location.as_path().and_then(Path::parent) == Some(folder)
        })
        .then(|| folder.to_path_buf())
}
