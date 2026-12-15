# Network filesystems

UFLinux Files does not implement SMB, NFS, FTP, WebDAV or SFTP. It mounts them
and then browses the result with the ordinary local code path. That decision
shapes everything below, and the reason is not laziness: a mounted share is
readable by every application in the session, including the ones with no concept
of a remote location, and a file manager with one browsing path has one set of
bugs.

## The five protocols

| Protocol | How | As | Package |
| --- | --- | --- | --- |
| SMB | kernel `cifs`, through the helper | root | `cifs-utils` |
| NFS | kernel `nfs`, through the helper | root | `nfs-utils` |
| SFTP | `sshfs` | user | `sshfs` and `fuse3` |
| WebDAV | `rclone mount` | user | `rclone` and `fuse3` |
| FTP | `rclone mount` | user | `rclone` and `fuse3` |

SSHFS uses the user’s SSH keys or agent and normal SSH host verification.
Establish trust in a new host with SSH before connecting in Files.
WebDAV uses the full collection URL. FTP uses a host, port and remote path.
`davs://` enables HTTPS and `ftps://` uses implicit TLS. Each rclone mount
gets a separate write cache and a process-local remote definition.

Files checks the kernel mount table and reads the first directory entry, or
confirms the folder is empty, before reporting success. This catches servers
that check credentials only on the first listing. On failure Files attempts
to detach the mount and reports the error. It never writes a test file.

## Mount points

Shares are mounted under `$XDG_RUNTIME_DIR/ufm/<slug>`, falling back to
`/tmp/ufm-$UID` when there is no runtime directory. The slug is derived from the
URI, so the same share always gets the same directory and two mounts of one
server never collide.

A per-user runtime directory means the mounts are gone when the session is,
which turns a stale mount into something that heals itself at boot rather than
a surprise at login. It also means an application that cannot see `/run/user`
needs a path it can, so the file manager maintains a `Network` folder of symlinks
into the mount root, and that is the folder a "connect to a share" flow points
other programs at.

The folder is `$XDG_DATA_HOME/uflinux/filemanager/Network`
(`~/.local/share/…` by default), overridable with
`UFLINUX_FILES_NETWORK_DIR` for tests. Mounting a share puts one symlink in it,
named after the share's label and pointing at the mount point; ejecting removes
that symlink and nothing else. A link the user made by hand with the same name,
pointing somewhere else, is left alone — the folder is shared with whatever else
the desktop puts there.

GTK4 is not what surfaces this folder. GtkPlacesView builds its network section
from the GIO volume monitor, and there is no location in the library that it
scans for network entries, so the file manager adds its own rows for the shares
in its own table. The `Network` folder exists for *other* applications — a file
chooser in an editor, a terminal, an uploader — which is the reason for mounting
in the first place.

## Credentials

The mount table stores the server address without its password. Remembering
a password writes it in plaintext to the per-user `credentials.json` with
mode `0600` after a successful connection. Only the list of saved addresses
is cached for menu construction. Symlinks, non-regular files, foreign owners
and group or world permissions are rejected.

SMB needs a temporary credentials file even for an unsaved password. Files
creates it privately, passes the filename to the helper and removes it when
the helper exits. The helper supplies an anonymous copy to `mount.cifs`.
SMB uses the caller’s UID and primary GID, with modes `0700` and `0600`
for directories and files. NFS permissions come from the server’s export
and identity mapping. A read-only mount limits editing in Files too.

For rclone, Files sends the password to `rclone obscure -` through stdin
and puts the resulting token in the child’s `RCLONE_CONFIG_UFM_PASS`.
Treat this reversible token as sensitive. The mount command contains no
password. Anonymous FTP uses the anonymous account.

## Privilege

The policy matches the installed helper path and its first argument.
Network mount, network unmount, device mount and device unmount each have
their own action. For a manual NFS or SMB connection, Files asks
`org.uflinux.Desktop.Authorization1.EnsureAuthorizationAgent` on the session
bus to confirm that the desktop agent has registered. It then invokes
`pkexec --disable-internal-agent` on the worker. The active user's network
mount action requires `auth_self` on every connection. Saved SMB credentials
are for the server and cannot satisfy this prompt.

The seat rule allows an active local user to detach a managed share without
authenticating again. It also covers the two local device actions. It never
approves a new network mount. A failed or cancelled prompt leaves the share
available for a manual retry.

The helper's argv is fixed in shape and shared with the planner
(`ufm_mount::plan::helper_argv`), so the two cannot drift:

    uflinux-files-mount mount   --type cifs --source //srv/share --target DIR --options uid=1000,…
    uflinux-files-mount unmount --type nfs  --source srv:/export --target DIR --options

The helper validates the filesystem type against a short list — `cifs` and `nfs`,
nothing else, since those are the two that need `mount(2)` — and never runs a
shell. Every argument it passes on is built from its own literals, so the only
arguments beginning with `-` are `-t` and `-o`; a source or an option list that
starts with a dash is refused rather than re-read by `mount(8)` as a flag.

Files prepares an empty, private directory under `/run/user/UID/ufm`.
The helper derives the UID from `PKEXEC_UID` and checks the caller's ownership,
permissions and directory path. The `devices` subdirectory is reserved for
local volumes. The helper validates the options for each protocol and adds
`nosuid,nodev`. On disconnect it compares the requested type, source and
mount point with the kernel's entry. It never resets permissions on the
mounted directory.

## Records, disconnect and cleanup

Each record in `mounts.json` has a stable ID. A lock serializes changes
across windows, background cleanup and command-line operations. Files
reloads the table under the lock before changing a record.

- **Disconnect** detaches the share and removes its managed link. The
  address, saved credentials and login preference stay available.
- **Reconnect** reuses the saved settings. **Reconnect…** prompts when
  a named account needs a password. Disconnect a stale mount first.
- **Forget** removes the saved password and record. Files refuses to forget
  a live mount and verifies that a stale mount has detached first.

The UI uses mountinfo for status and probes FUSE endpoints on a worker.
After a change the windows invalidate affected listings and return tabs
inside detached shares to Network. Other tabs keep their location.

`--sweep-mounts` cleans stale FUSE mounts, leftover temporary credentials,
unreferenced saved passwords and empty orphan directories. It skips live
mount points, symlinks, nonempty directories and the local `devices`
directory. `--idle-after SECONDS` also detaches unused shares unless marked
for login. Both kinds of detach retain the row and saved password.
`--json` separates completed actions in `done`, outstanding work in
`pending` and diagnostic messages in `notes`.

## Connecting at login

The `autostart` flag on a record is the whole feature: a share's menu row flips
it, `mounts.json` stores it, the idle sweep spares shares that carry it, and
`--connect-at-login` acts on it. There is no second file and no second daemon —
the table already knows which shares exist, and whatever runs this command is one
short-lived process rather than something to keep resident.

What runs it is not this package's business, and the reason is worth recording
here because it rules the obvious answer out. UFlinux 3 is OpenRC, greetd and
pila: there is no systemd in the image at all as init or userspace — the only
package with that name is `systemd-boot`, the EFI bootloader — so there is no
user unit to drop in and `--connect-at-login` is not a `.service` waiting to be
enabled. The hook that does exist is `/usr/libexec/uflinux-autostart`, the shell
script the distro's own `uflinux` package runs once a pila session is up; it is
the file that launches `uflinux-desktop --supervise` and the rest of the session,
and it is the file a line calling this command would go into. That file is the
distro's to ship, so this project ships the command and the answers, and not the
trigger.

The sidebar offers **Connect at Login** for protocols that can connect
without polkit. Existing marks on NFS or SMB shares can be switched off.
Run the sweep before the login command to clear stale mounts.

The run asks nobody anything, since it happens before a window exists. Each
marked share gets one of four answers, and two of them are not failures:

- `mounted` — the share was absent, nothing was needed to try, and the mount
  worked
- `already` — the share was already connected, so nothing was run. Two windows,
  or a session starter and a late manual run, will both ask; the second should be
  a no-op and not a "device or resource busy" to interpret
- `skipped` — the mount point is stale, credentials are missing or an
  NFS or SMB connection needs manual authorization
- `failed` — the command ran and the kernel did not confirm a mount; the
  backend's reason is recorded in `last_error` beside the record, as it is for
  any other failure

`Login::summary` prints `verb<TAB>id` with the reason indented under each — the
shape `Sweep::summary` uses, so one session log reads as one format — and a run
with nothing marked says `nothing marked connect at login` rather than printing
nothing. `--json` reports `attempts` and `not_mounted`. The exit code is 0 for
any run that got far enough to answer: a server that is not up yet is an
ordinary morning, and the reason is beside the record for the Network group to
show. A share whose server was down is one click from Reconnect in a window; the
session that ran this command has nothing it could do differently.
