//! Artwork and display-only names. Never feed these labels to a file operation.
use std::cell::Cell;
use ufm_core::entry::{Entry, EntryFlags, EntryKind};

thread_local! {
    pub(super) static SHOW_EXTENSIONS: Cell<bool> = const { Cell::new(false) };
}

macro_rules! artwork {
    ($($name:literal,)*) => {
        pub(super) fn icon(name: &str) -> Option<gio::BytesIcon> {
            let bytes: &'static [u8] = match name {
                $($name => include_bytes!(concat!("../../../../data/papirus/files/", $name, ".svg")),)*
                _ => return None,
            };
            Some(gio::BytesIcon::new(&glib::Bytes::from_static(bytes)))
        }
    };
}

artwork! {
    "application-pdf",
    "x-office-document",
    "x-office-spreadsheet",
    "x-office-presentation",
    "text-spreadsheet",
    "application-epub+zip",
    "text-x-generic",
    "text-x-log",
    "text-markdown",
    "text-html",
    "text-css",
    "text-xml",
    "application-json",
    "application-x-yaml",
    "application-toml",
    "text-x-rust",
    "text-x-python",
    "text-x-csrc",
    "text-x-c++src",
    "text-x-java",
    "text-x-javascript",
    "text-x-go",
    "text-x-ruby",
    "text-x-lua",
    "application-x-php",
    "application-x-shellscript",
    "text-x-sql",
    "application-vnd.oasis.opendocument.database",
    "application-x-iso",
    "application-x-executable",
    "application-x-compress",
    "package-x-generic",
    "application-pkix-cert",
    "application-pgp-keys",
    "application-x-bittorrent",
    "x-office-calendar",
    "font-x-generic",
    "image-svg+xml",
    "image-x-generic",
    "audio-x-generic",
    "video-x-generic",
}

fn by_extension(ext: &str) -> Option<&'static str> {
    Some(match ext {
        "pdf" => "application-pdf",
        "doc" | "docx" | "docm" | "dot" | "dotx" | "odt" | "ott" | "rtf" | "pages" | "wp"
        | "wpd" => "x-office-document",
        "xls" | "xlsx" | "xlsm" | "ods" | "ots" | "xlt" | "xltx" | "numbers" => {
            "x-office-spreadsheet"
        }
        "ppt" | "pptx" | "pptm" | "odp" | "otp" | "pps" | "ppsx" | "key" => "x-office-presentation",
        "csv" | "tsv" => "text-spreadsheet",
        "epub" | "mobi" | "azw" | "azw3" | "fb2" => "application-epub+zip",
        "txt" | "text" | "nfo" | "readme" => "text-x-generic",
        "log" => "text-x-log",
        "md" | "mkd" | "markdown" | "rst" => "text-markdown",
        "html" | "htm" | "xhtml" => "text-html",
        "css" | "scss" | "sass" | "less" => "text-css",
        "xml" | "xsl" | "xslt" | "xsd" | "rss" | "atom" | "ui" => "text-xml",
        "json" | "jsonc" | "jsonl" | "geojson" => "application-json",
        "yaml" | "yml" => "application-x-yaml",
        "toml" | "ini" | "conf" | "cfg" | "properties" => "application-toml",
        "rs" => "text-x-rust",
        "py" | "pyw" | "pyi" => "text-x-python",
        "c" | "h" => "text-x-csrc",
        "cpp" | "cxx" | "cc" | "hpp" | "hxx" => "text-x-c++src",
        "java" | "class" | "jar" => "text-x-java",
        "js" | "mjs" | "cjs" | "jsx" | "ts" | "tsx" => "text-x-javascript",
        "go" => "text-x-go",
        "rb" => "text-x-ruby",
        "lua" => "text-x-lua",
        "php" => "application-x-php",
        "sh" | "bash" | "fish" | "zsh" | "ksh" => "application-x-shellscript",
        "sql" => "text-x-sql",
        "db" | "sqlite" | "sqlite3" | "odb" | "mdb" => {
            "application-vnd.oasis.opendocument.database"
        }
        "iso" | "img" | "raw" | "qcow" | "qcow2" | "vhd" | "vhdx" | "vdi" | "vmdk" => {
            "application-x-iso"
        }
        "exe" | "com" | "appimage" | "bin" | "run" | "elf" => "application-x-executable",
        "zip" | "rar" | "7z" | "tar" | "gz" | "bz2" | "xz" | "tgz" | "zst" | "tbz2" | "txz"
        | "lz" | "lz4" | "lzma" | "cab" => "application-x-compress",
        "apk" | "rpm" | "deb" | "flatpak" | "flatpakref" => "package-x-generic",
        "crt" | "cer" | "pem" | "der" | "p12" | "pfx" => "application-pkix-cert",
        "asc" | "gpg" | "pgp" | "keyring" => "application-pgp-keys",
        "torrent" => "application-x-bittorrent",
        "ics" | "ical" => "x-office-calendar",
        "ttf" | "otf" | "woff" | "woff2" | "ttc" => "font-x-generic",
        "svg" | "svgz" => "image-svg+xml",
        "jpg" | "jpeg" | "png" | "webp" | "bmp" | "tif" | "tiff" | "gif" | "avif" | "heic"
        | "heif" | "jxl" | "ico" | "psd" | "xcf" | "dng" => "image-x-generic",
        "aac" | "flac" | "m4a" | "mp3" | "oga" | "ogg" | "opus" | "wav" | "wma" | "aiff"
        | "mid" | "mka" => "audio-x-generic",
        "mp4" | "m4v" | "mkv" | "mov" | "avi" | "webm" | "ogv" | "flv" | "wmv" | "mpg" | "mpeg"
        | "m2ts" => "video-x-generic",
        _ => return None,
    })
}

pub(super) fn artwork_name(entry: &Entry) -> Option<&'static str> {
    if !matches!(entry.kind, EntryKind::File | EntryKind::Archive) {
        return None;
    }
    let ext = entry
        .name
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase());
    ext.as_deref().and_then(by_extension).or_else(|| {
        match entry.mime.as_deref()?.split_once('/')?.0 {
            "image" => Some("image-x-generic"),
            "video" => Some("video-x-generic"),
            "audio" => Some("audio-x-generic"),
            "text" => Some("text-x-generic"),
            "font" => Some("font-x-generic"),
            _ => None,
        }
    })
}

// Return borrowed slices so scanning a listing for collisions needs no copy of
// each name. Never infer an extension from the label of a desktop shortcut.
pub(super) fn short_name(entry: &Entry) -> &str {
    let name = entry.name.as_str();
    if !matches!(entry.kind, EntryKind::File | EntryKind::Archive)
        || entry
            .flags
            .intersects(EntryFlags::SHORTCUT | EntryFlags::BROKEN)
        || entry.mode.is_some_and(|mode| mode & 0o111 != 0)
        || name.starts_with('.')
        || name.contains(['\u{202e}', '\u{202d}', '\u{2066}', '\u{2067}', '\u{2068}'])
    {
        return name;
    }
    let Some((base, ext)) = name.rsplit_once('.') else {
        return name;
    };
    let ext = ext.to_ascii_lowercase();
    if matches!(
        ext.as_str(),
        "sh" | "bash"
            | "fish"
            | "zsh"
            | "ksh"
            | "py"
            | "pyw"
            | "js"
            | "cjs"
            | "mjs"
            | "rb"
            | "lua"
            | "php"
            | "exe"
            | "com"
            | "appimage"
            | "bin"
            | "run"
            | "elf"
            | "desktop"
            | "jar"
            | "bat"
            | "cmd"
            | "ps1"
            | "vbs"
            | "msi"
    ) || by_extension(&ext).is_none()
        || base.trim_end() != base
        || base.ends_with('.')
    {
        return name;
    }
    if let Some((stem, previous)) = base.rsplit_once('.') {
        if previous.eq_ignore_ascii_case("tar")
            && matches!(
                ext.as_str(),
                "gz" | "bz2" | "xz" | "lz" | "lzma" | "lz4" | "zst"
            )
        {
            return stem;
        }
        let previous = previous.to_ascii_lowercase();
        if by_extension(&previous).is_some()
            || matches!(
                previous.as_str(),
                "desktop" | "bat" | "cmd" | "vbs" | "ps1" | "msi"
            )
        {
            return name;
        }
    }
    base
}
