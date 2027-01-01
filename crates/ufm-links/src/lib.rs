//! Desktop links and installed application shortcuts. Only an installed
//! desktop ID can be used to create or move an application shortcut.
use gio::prelude::*;
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

const GROUP: &str = "Desktop Entry";
pub const INSTALLER: &str = "/usr/share/applications/org.uflinux.Installer.desktop";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Local(PathBuf),
    Web(String),
    Computer,
    Trash,
}

impl Target {
    #[must_use]
    pub fn parse(input: &str) -> Option<Self> {
        if input.chars().any(char::is_control) {
            return None;
        }
        match input {
            "computer://" => return Some(Self::Computer),
            "trash://" => return Some(Self::Trash),
            _ if Path::new(input).is_absolute() => return Some(Self::Local(input.into())),
            _ => {}
        }
        if input.chars().any(char::is_whitespace) {
            return None;
        }
        let uri = glib::Uri::parse(input, glib::UriFlags::NONE).ok()?;
        if uri.userinfo().is_some() {
            return None;
        }
        match uri.scheme().as_str() {
            "file"
                if uri.host().is_none_or(|h| h.is_empty() || h == "localhost")
                    && uri.query().is_none()
                    && uri.fragment().is_none() =>
            {
                let (path, _) = glib::filename_from_uri(input).ok()?;
                path.is_absolute().then_some(Self::Local(path))
            }
            "http" | "https" if uri.host().is_some_and(|h| !h.is_empty()) => {
                Some(Self::Web(input.to_owned()))
            }
            _ => None,
        }
    }

    #[must_use]
    pub fn uri(&self) -> String {
        match self {
            Self::Local(path) => gio::File::for_path(path).uri().to_string(),
            Self::Web(url) => url.clone(),
            Self::Computer => "computer://".into(),
            Self::Trash => "trash://".into(),
        }
    }

    #[must_use]
    pub fn icon(&self) -> &'static str {
        match self {
            Self::Local(path) if path.is_dir() => "folder",
            Self::Local(_) => "text-x-generic",
            Self::Web(_) => "web-browser",
            Self::Computer => "computer",
            Self::Trash => "user-trash",
        }
    }

    #[must_use]
    pub fn desktop_entry(&self, name: &str) -> String {
        let key = glib::KeyFile::new();
        key.set_string(GROUP, "Type", "Link");
        key.set_string(GROUP, "Name", name);
        key.set_string(GROUP, "Icon", self.icon());
        key.set_string(GROUP, "URL", &self.uri());
        key.to_data().to_string()
    }

    /// Files handles its own virtual directories without a `GVfs` backend.
    pub fn launch(&self) -> Result<(), String> {
        let uri = self.uri();
        if matches!(self, Self::Computer | Self::Trash)
            || matches!(self, Self::Local(p) if p.is_dir())
        {
            // Let GIO reap the child even when a running Files instance
            // handles the request and its second process exits immediately.
            let mut argv: Vec<&std::ffi::OsStr> = vec!["uflinux-files".as_ref(), uri.as_ref()];
            if managed() {
                argv.insert(0, "app".as_ref());
                argv.insert(0, LAUNCHER.as_ref());
            }
            return gio::Subprocess::newv(&argv, gio::SubprocessFlags::NONE)
                .map(|_| ())
                .map_err(|e| e.message().to_string());
        }
        launch_default(&uri).map_err(|e| e.message().to_string())
    }
}

#[derive(Debug)]
pub struct Shortcut {
    pub name: String,
    pub target: Target,
}

/// Application drops carry desktop IDs, never source paths or commands.
pub fn installed(id: &str) -> Option<gio::DesktopAppInfo> {
    if !id.ends_with(".desktop")
        || id.starts_with('.')
        || id.len() > 255
        || id.contains('/')
        || id.chars().any(char::is_control)
    {
        return None;
    }
    gio::DesktopAppInfo::new(id).filter(|app| app.should_show() && app.id().as_deref() == Some(id))
}

/// Only genuine symlinks to installed entries are movable to the panel.
/// Preserve the exported path for Flatpak, whose final target is versioned.
pub fn application_link(path: &Path) -> Option<gio::DesktopAppInfo> {
    application_target(path, &path.read_link().ok()?)
}

/// Reuse the symlink metadata from directory enumeration, when available.
pub fn application_target(path: &Path, link: &Path) -> Option<gio::DesktopAppInfo> {
    let target = path.parent()?.join(link);
    if target.extension()? != "desktop" || !target.is_file() {
        return None;
    }
    // Most links name the exported desktop file exactly. Only resolve
    // symlink chains for external aliases and shadowed installations.
    let real = std::cell::OnceCell::new();
    let canonical = || real.get_or_init(|| target.canonicalize().ok()).as_ref();
    let lookup = |candidate: &Path| {
        for root in std::iter::once(glib::user_data_dir()).chain(glib::system_data_dirs()) {
            let Ok(relative) = candidate.strip_prefix(root.join("applications")) else {
                continue;
            };
            let id = relative.to_str()?.replace('/', "-");
            let Some(app) = installed(&id) else { continue };
            let file = app.filename()?;
            // UFlinux generates localized entries for system applications.
            let localized = target == Path::new("/usr/share/applications").join(&id)
                && file == Path::new("/usr/share/uflinux/desktop-session/applications").join(&id);
            if file == target
                || localized
                || canonical().is_some_and(|p| file.canonicalize().as_ref().ok() == Some(p))
            {
                return Some(app);
            }
        }
        None
    };
    lookup(&target).or_else(|| lookup(canonical().filter(|p| **p != target)?))
}

pub fn create_application_link(dir: &Path, id: &str) -> io::Result<PathBuf> {
    let source = installed(id)
        .and_then(|app| app.filename())
        .filter(|p| p.is_absolute() && p.is_file())
        .ok_or(io::ErrorKind::NotFound)?;
    let stem = id
        .strip_suffix(".desktop")
        .ok_or(io::ErrorKind::InvalidInput)?;
    for index in 1..=1000 {
        let dest = dir.join(if index == 1 {
            id.to_owned()
        } else {
            format!("{stem} ({index}).desktop")
        });
        match std::os::unix::fs::symlink(&source, &dest) {
            Ok(()) => return Ok(dest),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e),
        }
    }
    Err(io::ErrorKind::AlreadyExists.into())
}

/// Only examine bounded regular files. A .desktop FIFO must never stall a scan.
/// Ordinary application entries and plain files are left to their usual handler.
pub fn read(path: &Path) -> io::Result<Option<Shortcut>> {
    if path.extension().is_none_or(|ext| ext != "desktop") {
        return Ok(None);
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut data = String::new();
    file.take(65537).read_to_string(&mut data)?;
    if data.len() > 65536 || data.contains('\0') {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let key = glib::KeyFile::new();
    if key.load_from_data(&data, glib::KeyFileFlags::NONE).is_err()
        || key.string(GROUP, "Type").as_deref() != Ok("Link")
    {
        return Ok(None);
    }
    let target = key
        .string(GROUP, "URL")
        .ok()
        .filter(|url| !url.starts_with('/'))
        .and_then(|url| Target::parse(&url))
        .ok_or(io::ErrorKind::InvalidData)?;
    let name = key
        .locale_string(GROUP, "Name", None)
        .ok()
        .filter(|name| !name.trim().is_empty() && !name.chars().any(char::is_control))
        .ok_or(io::ErrorKind::InvalidData)?
        .to_string();
    Ok(Some(Shortcut { name, target }))
}

/// Resolve relative symlinks and bounded chains of desktop links on activation.
/// Copy, trash and rename always keep the original directory entry.
pub fn resolve(path: &Path) -> io::Result<Target> {
    let mut path = path.to_owned();
    for _ in 0..32 {
        if path.is_symlink() {
            path = path.canonicalize()?;
        }
        let meta = path.metadata()?;
        if meta.is_dir() {
            return Ok(Target::Local(path));
        }
        if !meta.is_file() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        match read(&path)? {
            Some(Shortcut {
                target: Target::Local(next),
                ..
            }) => path = next,
            Some(shortcut) => return Ok(shortcut.target),
            None => return Ok(Target::Local(path)),
        }
    }
    Err(io::Error::from_raw_os_error(libc::ELOOP))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};
    #[test]
    fn escaped_link_and_relative_symlink_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("číslo 1 #%.txt");
        fs::write(&file, "").unwrap();
        let link = dir.path().join("example.desktop");
        let target = Target::Local(file.clone());
        fs::write(&link, target.desktop_entry("A \\ B")).unwrap();
        assert_eq!(read(&link).unwrap().unwrap().name, "A \\ B");
        let alias = dir.path().join("alias");
        symlink("example.desktop", &alias).unwrap();
        assert_eq!(resolve(&alias).unwrap(), target);
        fs::remove_file(file).unwrap();
        assert!(resolve(&alias).is_err());
    }
    #[test]
    fn desktop_links_never_use_exec_and_cannot_inject_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("site.desktop");
        fs::write(
            &path,
            "[Desktop Entry]\nType=Link\nName=Site\nURL=https://example.org\nExec=false\n",
        )
        .unwrap();
        assert_eq!(
            resolve(&path).unwrap(),
            Target::Web("https://example.org".into())
        );
        let data = Target::Computer.desktop_entry("name\nExec=unexpected");
        assert!(!data.lines().any(|line| line.starts_with("Exec=")));
        fs::write(
            &path,
            "[Desktop Entry]\nType=Link\nName=Site\nURL=javascript:alert(1)\n",
        )
        .unwrap();
        assert!(resolve(&path).is_err());
    }

    #[test]
    fn loops_and_unsupported_addresses_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("loop.desktop");
        fs::write(&file, Target::Local(file.clone()).desktop_entry("loop")).unwrap();
        assert!(resolve(&file).is_err());
        for url in [
            "javascript:alert(1)",
            "file://evil/dir",
            "https:",
            "ssh://example.org",
            "https://a\nExec=bad",
            "relative",
        ] {
            assert!(Target::parse(url).is_none(), "{url}");
        }
        for url in [
            "https://example.org/a?q=1",
            "http://example.org",
            "trash://",
            "computer://",
        ] {
            assert_eq!(Target::parse(url).unwrap().uri(), url);
        }
    }
}

const LAUNCHER: &str = "/usr/libexec/uflinux-workload";

fn managed() -> bool {
    std::env::var("UFLINUX_COMPOSITOR").as_deref() == Ok("mutter") && Path::new(LAUNCHER).is_file()
}

fn launch_overrides() -> bool {
    managed()
        || glib::user_config_dir()
            .join("uflinux/graphics.json")
            .is_file()
}

/// Resolve a launch only for an installed desktop entry. The optional helper
/// supplies a transient GKeyFile, leaving GIO responsible for arguments.
pub fn gpu_override(app: &gio::AppInfo) -> Option<gio::DesktopAppInfo> {
    if !launch_overrides() {
        return None;
    }
    let desktop = app.downcast_ref::<gio::DesktopAppInfo>()?;
    let output = std::process::Command::new("/usr/libexec/uflinux-gpu")
        .arg("entry")
        .arg(app.id()?.as_str())
        .arg(desktop.filename()?)
        .output()
        .ok()?;
    if !output.status.success() || output.stdout.is_empty() {
        return None;
    }
    let entry = glib::KeyFile::new();
    entry
        .load_from_data(
            std::str::from_utf8(&output.stdout).ok()?,
            glib::KeyFileFlags::KEEP_TRANSLATIONS,
        )
        .ok()?;
    gio::DesktopAppInfo::from_keyfile(&entry)
}

#[must_use]
pub fn preferred(app: gio::DesktopAppInfo) -> gio::DesktopAppInfo {
    gpu_override(app.upcast_ref()).unwrap_or(app)
}

pub fn launch_default(uri: &str) -> Result<(), glib::Error> {
    if launch_overrides()
        && let Ok(app) = gio::File::for_uri(uri).query_default_handler(gio::Cancellable::NONE)
        && let Some(chosen) = gpu_override(&app)
    {
        return chosen.launch_uris(&[uri], gio::AppLaunchContext::NONE);
    }
    gio::AppInfo::launch_default_for_uri(uri, gio::AppLaunchContext::NONE)
}
