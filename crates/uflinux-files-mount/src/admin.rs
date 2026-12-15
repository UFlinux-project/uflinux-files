//! The authenticated child serves one inherited pipe pair. Pin parent
//! directories before every operation and never follow a symlink as root.
use rustix::fs::{self as unix, CWD, Mode, OFlags, RenameFlags, ResolveFlags};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use ufm_core::admin::{MAX_TEXT, Reply, Request, Response, receive, send};
use ufm_mount::monitor::Observer;

pub fn serve() -> io::Result<()> {
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    send(&mut output, &Response::Ok(Reply::Ready))?;
    loop {
        let request = match receive(&mut input) {
            Ok(request) => request,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) => return Err(e),
        };
        let response = perform(request, &Observer::new()).map_err(|e| e.to_string());
        send(&mut output, &response)?;
    }
}

fn denied() -> io::Error {
    io::ErrorKind::PermissionDenied.into()
}

struct Local<'a>(&'a Observer);
impl Local<'_> {
    fn check(&self, path: &Path) -> io::Result<()> {
        if !path.is_absolute()
            || path.components().any(|c| matches!(c, Component::ParentDir))
            || ["/dev", "/sys", "/proc"]
                .iter()
                .any(|root| path.starts_with(root))
        {
            return Err(denied());
        }
        let mount = self
            .0
            .points()
            .iter()
            .filter(|p| path.starts_with(&p.path))
            .max_by_key(|p| p.path.as_os_str().len())
            .ok_or_else(denied)?;
        if !matches!(
            mount.fstype.as_str(),
            "ext2"
                | "ext3"
                | "ext4"
                | "xfs"
                | "btrfs"
                | "f2fs"
                | "vfat"
                | "exfat"
                | "ntfs3"
                | "overlay"
                | "tmpfs"
                | "zfs"
                | "squashfs"
                | "erofs"
                | "iso9660"
                | "udf"
        ) {
            return Err(denied());
        }
        Ok(())
    }

    fn dir(&self, path: &Path) -> io::Result<File> {
        self.check(path)?;
        Ok(unix::openat2(
            CWD,
            path,
            OFlags::DIRECTORY | OFlags::PATH | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::NO_SYMLINKS,
        )?
        .into())
    }

    fn target(&self, path: &Path) -> io::Result<(File, PathBuf)> {
        self.check(path)?;
        let dir = self.dir(path.parent().ok_or_else(denied)?)?;
        let name = path.file_name().ok_or_else(denied)?;
        let node = fd_path(&dir).join(name);
        Ok((dir, node))
    }

    fn copy(&self, src: &Path, dst: &Path, depth: u32) -> io::Result<()> {
        if depth > 64 || dst.starts_with(src) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let (_parent, out) = self.target(dst)?;
        let (_base, input) = self.target(src)?;
        let meta = fs::symlink_metadata(&input)?;
        if meta.is_dir() {
            let dir = self.dir(src)?;
            fs::DirBuilder::new().mode(0o700).create(&out)?;
            for item in fs::read_dir(fd_path(&dir))? {
                let name = item?.file_name();
                self.copy(&src.join(&name), &dst.join(&name), depth + 1)?;
            }
        } else {
            let mut reader = regular(&input, false)?;
            let mut writer = new_file(&out)?;
            if let Err(error) = io::copy(&mut reader, &mut writer).and_then(|_| writer.sync_all()) {
                let _ = fs::remove_file(out);
                return Err(error);
            }
        }
        Ok(())
    }

    fn delete(&self, path: &Path, depth: u32) -> io::Result<()> {
        if depth > 64 || self.0.points().iter().any(|p| p.path.starts_with(path)) {
            return Err(denied());
        }
        let (_parent, node) = self.target(path)?;
        let meta = fs::symlink_metadata(&node)?;
        if meta.is_dir() {
            let dir = self.dir(path)?;
            for item in fs::read_dir(fd_path(&dir))? {
                self.delete(&path.join(item?.file_name()), depth + 1)?;
            }
            fs::remove_dir(node)
        } else if meta.is_file() || meta.is_symlink() {
            fs::remove_file(node)
        } else {
            Err(denied())
        }
    }
}

fn fd_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}
fn new_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)
}
fn regular(path: &Path, write: bool) -> io::Result<File> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(denied());
    }
    let file = OpenOptions::new()
        .read(true)
        .write(write)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(denied());
    }
    Ok(file)
}

fn text(file: &mut File) -> io::Result<String> {
    let mut value = String::new();
    file.take(MAX_TEXT as u64 + 1).read_to_string(&mut value)?;
    if value.len() > MAX_TEXT || value.contains('\0') {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(value)
}

fn perform(request: Request, table: &Observer) -> io::Result<Reply> {
    let local = Local(table);
    match request {
        Request::List(path) => {
            let dir = local.dir(&path)?;
            let mut rows = Vec::new();
            for entry in fs::read_dir(fd_path(&dir))? {
                let entry = entry?;
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                if kind.is_file() || kind.is_dir() {
                    if rows.len() >= 16000 {
                        return Err(io::ErrorKind::FileTooLarge.into());
                    }
                    rows.push((name, kind.is_dir()));
                }
            }
            rows.sort_by(|(a, x), (b, y)| y.cmp(x).then_with(|| a.cmp(b)));
            return Ok(Reply::Listing(path, rows));
        }
        Request::Create(path, folder) => {
            let (_dir, node) = local.target(&path)?;
            if folder {
                fs::DirBuilder::new().mode(0o700).create(node)?;
            } else {
                new_file(&node)?;
            }
        }
        Request::Copy(src, dst) => local.copy(&src, &dst, 0)?,
        Request::Move(src, dst) => {
            let (_a, input) = local.target(&src)?;
            let (_b, out) = local.target(&dst)?;
            match unix::renameat_with(CWD, input, CWD, out, RenameFlags::NOREPLACE) {
                Ok(()) => (),
                Err(rustix::io::Errno::XDEV) => {
                    local.copy(&src, &dst, 0)?;
                    local.delete(&src, 0)?;
                }
                Err(e) => return Err(e.into()),
            }
        }
        Request::Delete(path) => local.delete(&path, 0)?,
        Request::Read(path) => {
            let (_dir, node) = local.target(&path)?;
            return Ok(Reply::Text(path, text(&mut regular(&node, false)?)?));
        }
        Request::Save(path, original, value) => {
            if value.len() > MAX_TEXT || value.contains('\0') {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let (_dir, node) = local.target(&path)?;
            let mut file = regular(&node, true)?;
            if text(&mut file)? != original {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            // Keep the original ownership, mode and ACLs. Verify the same
            // descriptor we write and restore the old bytes on a write error.
            let mut save = |bytes: &[u8]| -> io::Result<()> {
                file.rewind()?;
                file.write_all(bytes)?;
                file.set_len(bytes.len() as u64)?;
                file.sync_all()
            };
            if let Err(e) = save(value.as_bytes()) {
                let _ = save(original.as_bytes());
                return Err(e);
            }
        }
    }
    Ok(Reply::Done)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn protected_edits_and_file_operations() {
        let base = tempfile::tempdir().unwrap();
        // A chroot can have no entry for / in /proc/self/mountinfo.
        // Use the observer's fixture API and exercise real file operations.
        let mounts = base.path().join("mountinfo");
        fs::write(&mounts, "1 0 8:1 / / rw - ext4 /dev/root rw\n").unwrap();
        let table = Observer::at(&mounts);
        let perform = |request| super::perform(request, &table);
        let dir = base.path().join("folder");
        let file = dir.join("file");
        let copy = base.path().join("copy");
        let moved = base.path().join("moved");
        let missing = Observer::at(base.path().join("absent"));
        let error = super::perform(Request::Create(dir.clone(), true), &missing).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        perform(Request::Create(dir.clone(), true)).unwrap();
        perform(Request::Create(file.clone(), false)).unwrap();
        perform(Request::Save(file.clone(), String::new(), "text".into())).unwrap();
        assert!(perform(Request::Save(file.clone(), String::new(), "stale".into())).is_err());
        assert!(perform(Request::Copy(file.clone(), file.clone())).is_err());
        perform(Request::Copy(dir, copy.clone())).unwrap();
        perform(Request::Move(copy, moved.clone())).unwrap();
        assert_eq!(fs::read(moved.join("file")).unwrap(), b"text");
        perform(Request::Delete(moved.clone())).unwrap();
        assert!(!moved.exists());
        let link = base.path().join("link");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(perform(Request::Read(link)).is_err());
        assert!(perform(Request::Read("/proc/self/environ".into())).is_err());
        assert!(perform(Request::Delete("/".into())).is_err());
    }
}
