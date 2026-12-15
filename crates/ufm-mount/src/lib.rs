//! Network filesystem mounts for UFLinux Files.
//!
//! The plan is to mount rather than to proxy: a share mounted at
//! `$XDG_RUNTIME_DIR/ufm/<slug>` is readable by every application, including
//! ones with no concept of a remote location, and the file manager itself needs
//! only one code path for browsing — the local one in `ufm-vfs`.
//!
//! Two privilege levels are involved, and the split follows what UFLinux
//! actually ships:
//!
//! * SMB and NFS go through a dedicated polkit helper.
//! * SFTP, WebDAV and FTP use SSHFS or rclone in the user's session.
//!
//! Everything here is about *planning* a mount: [`backend`] turns a [`Share`]
//! into the exact argv to run, [`table`] remembers the intent, and [`monitor`]
//! reports whether the kernel still agrees. No mount is attempted in this crate's
//! tests, which is also why the argv is asserted rather than the mount point.
//! Passwords are excluded from command-line arguments.

#![deny(unsafe_code)]
#![forbid(unsafe_code)]
// The prose in this crate names products and protocols — UFLinux, WebDAV, rclone
// — which `doc_markdown` reads as unquoted code. Backticking them would make the
// comments harder to read, not easier.
#![allow(clippy::doc_markdown)]

pub mod backend;
pub mod credentials;
pub mod monitor;
pub mod plan;
pub mod sweep;
pub mod table;
pub mod uri;

pub use backend::{Backend, MountTarget};
pub use credentials::{CredentialStore, FileStore, Secret, read_protected, write_secret};
pub use monitor::{MountState, cannot, observe};
pub use plan::{Command, Plan};
pub use sweep::{Action, Sweep, SweepItem};
pub use table::{MountRecord, MountTable, mountpoint_for, now};
pub use uri::{ParsedUri, Protocol, Share};
