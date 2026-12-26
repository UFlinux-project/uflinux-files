//! Short-lived, off-thread inventory of local block volumes.
use std::path::PathBuf;
use std::process::Command;

use serde_json::Value;
use ufm_vfs::fsinfo::FsInfo;

use super::computer::{Card, CardId};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Volume {
    pub drive: PathBuf,
    pub token: String,
    pub blank: bool,
    pub format: bool,
    pub eject: bool,
    pub mount: bool,
    pub managed: bool,
    pub automount: bool,
}

impl Volume {
    pub fn menu(&self) -> Vec<super::popup::MenuRow> {
        let mut rows = Vec::new();
        let mut add = |label, action| {
            rows.push(super::popup::MenuRow {
                label,
                action,
                target: Some(self.token.clone()),
            });
        };
        if self.managed {
            add(super::window::mark("Unmount"), "win.unmount-volume");
        }
        if self.eject {
            add(super::window::mark("Eject"), "win.eject");
        }
        if self.format {
            add(super::window::mark("Format…"), "win.format-volume");
        }
        add(super::window::mark("Properties"), "win.drive-properties");
        rows
    }
}

/// Computer keeps the full inventory. Sidebars only link to real directories.
pub fn sidebar_place(card: &Card, controls: bool) -> Option<super::panel::Place> {
    let CardId::Device {
        path,
        mountpoint: Some(point),
    } = &card.id
    else {
        return None;
    };
    if !point.is_absolute() || point.starts_with("/dev") {
        return None;
    }
    Some(super::panel::Place::Device {
        volume: if controls { card.volume.clone() } else { None },
        path: path.clone(),
        mountpoint: Some(point.clone()),
        label: card.label.clone(),
        icon: card.icon.clone(),
        usage: card.usage.clone(),
        used_per_mille: card.fraction.map(|f| (f * 1000.0) as u16),
    })
}

// One inventory per Files process, including portal pickers. A picker
// receives raw cards only and never starts the window's automount actions.
use gio::prelude::*;
use std::{
    cell::{Cell, RefCell},
    rc::{Rc, Weak},
    time::Duration,
};
pub type Subscription = Rc<dyn Fn(Vec<Card>)>;
type Listener = Weak<dyn Fn(Vec<Card>)>;
#[derive(Default)]
struct Inventory {
    mounts: std::cell::OnceCell<gio::UnixMountMonitor>,
    clients: RefCell<Vec<Listener>>,
    cards: RefCell<Option<Vec<Card>>>,
    busy: Cell<bool>,
    dirty: Cell<bool>,
    pending: RefCell<Option<glib::SourceId>>,
    watch: RefCell<Option<gio::FileMonitor>>,
    udisks: RefCell<Vec<gio::SignalSubscription>>,
    service_present: Cell<bool>,
    unwatch: std::cell::OnceCell<Box<dyn FnOnce()>>,
    recovery: RefCell<Option<glib::SourceId>>,
}
thread_local! {static INVENTORY:Rc<Inventory>=Inventory::start();}
impl Drop for Inventory {
    fn drop(&mut self) {
        if let Some(unwatch) = self.unwatch.take() {
            unwatch();
        }
        if let Some(timer) = self.recovery.take() {
            timer.remove();
        }
    }
}

fn recovery_delay(dev: bool, udisks: bool) -> Duration {
    Duration::from_secs(if dev && udisks { 120 } else { 30 })
}

impl Inventory {
    fn start() -> Rc<Self> {
        let inv = Rc::new(Self::default());
        // Watch the mount table directly. The filesystem cards do not need
        // a separate inventory of GIO drives or a volume service.
        let monitor = inv.mounts.get_or_init(gio::UnixMountMonitor::get);
        let weak = Rc::downgrade(&inv);
        let changed = move |_: &gio::UnixMountMonitor| {
            if let Some(inv) = weak.upgrade() {
                inv.schedule();
            }
        };
        monitor.connect_mounts_changed(changed.clone());
        monitor.connect_mountpoints_changed(changed);
        // Unmounted disks can appear without changing the mount table.
        if let Ok(dev) = gio::File::for_path("/dev")
            .monitor_directory(gio::FileMonitorFlags::NONE, gio::Cancellable::NONE)
        {
            let weak = Rc::downgrade(&inv);
            dev.connect_changed(move |_, _, _, event| {
                if matches!(
                    event,
                    gio::FileMonitorEvent::Created | gio::FileMonitorEvent::Deleted
                ) && let Some(inv) = weak.upgrade()
                {
                    inv.schedule()
                }
            });
            inv.watch.replace(Some(dev));
        }
        // A new block node can exist before UDisks has probed its filesystem.
        // Refresh when its properties become available, even if /dev is unchanged.
        let weak = Rc::downgrade(&inv);
        glib::spawn_future_local(async move {
            let Ok(bus) = gio::bus_get_future(gio::BusType::System).await else {
                return;
            };
            let Some(inv) = weak.upgrade() else {
                return;
            };
            let owner = move |present| {
                if let Some(inv) = weak.upgrade() {
                    inv.service_present.set(present);
                    inv.schedule();
                }
            };
            let appeared = owner.clone();
            let id = gio::bus_watch_name_on_connection(
                &bus,
                SERVICE,
                gio::BusNameWatcherFlags::NONE,
                move |_, _, _| appeared(true),
                move |_, _| owner(false),
            );
            let _ = inv.unwatch.set(Box::new(move || gio::bus_unwatch_name(id)));
            let weak = Rc::downgrade(&inv);
            let changed = move |_: gio::DBusSignalRef<'_>| {
                if let Some(inv) = weak.upgrade() {
                    inv.schedule();
                }
            };
            let mut subscriptions = inv.udisks.borrow_mut();
            subscriptions.push(bus.subscribe_to_signal(
                Some(SERVICE),
                Some("org.freedesktop.DBus.ObjectManager"),
                None,
                Some("/org/freedesktop/UDisks2"),
                None,
                gio::DBusSignalFlags::NONE,
                changed.clone(),
            ));
            for interface in [BLOCK, FS, DRIVE] {
                subscriptions.push(bus.subscribe_to_signal(
                    Some(SERVICE),
                    Some("org.freedesktop.DBus.Properties"),
                    Some("PropertiesChanged"),
                    None,
                    Some(interface),
                    gio::DBusSignalFlags::NONE,
                    changed.clone(),
                ));
            }
        });
        inv
    }

    // Count from the latest scan. Events reset the deadline and a picker
    // with no remaining listeners stops polling after the cache expires.
    fn arm_recovery(self: &Rc<Self>) {
        let delay = recovery_delay(
            self.watch
                .borrow()
                .as_ref()
                .is_some_and(|watch| !watch.is_cancelled()),
            self.service_present.get(),
        );
        let weak = Rc::downgrade(self);
        let timer = glib::timeout_add_local_once(delay, move || {
            if let Some(inv) = weak.upgrade() {
                inv.recovery.take();
                inv.schedule();
            }
        });
        if let Some(old) = self.recovery.replace(Some(timer)) {
            old.remove();
        }
    }
    fn schedule(self: &Rc<Self>) {
        self.cards.take();
        if self.pending.borrow().is_some() {
            return;
        }
        let weak = Rc::downgrade(self);
        self.pending.replace(Some(glib::timeout_add_local_once(
            Duration::from_millis(120),
            move || {
                if let Some(inv) = weak.upgrade() {
                    inv.pending.take();
                    inv.load();
                }
            },
        )));
    }
    fn listeners(&self) -> Vec<Subscription> {
        self.clients.borrow_mut().retain(|w| w.strong_count() > 0);
        self.clients
            .borrow()
            .iter()
            .filter_map(Weak::upgrade)
            .collect()
    }
    fn load(self: &Rc<Self>) {
        if self.listeners().is_empty() {
            return;
        }
        if self.busy.replace(true) {
            self.dirty.set(true);
            return;
        }
        let inv = self.clone();
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(discover).await;
            inv.busy.set(false);
            if inv.dirty.replace(false) {
                inv.load();
                return;
            }
            if inv.pending.borrow().is_some() {
                return;
            }
            inv.arm_recovery();
            let cards = result.unwrap_or_default();
            inv.cards.replace(Some(cards.clone()));
            for cb in inv.listeners() {
                cb(cards.clone())
            }
        });
    }
}
pub fn subscribe(callback: impl Fn(Vec<Card>) + 'static) -> Subscription {
    let cb: Subscription = Rc::new(callback);
    INVENTORY.with(|inv| {
        inv.listeners();
        inv.clients.borrow_mut().push(Rc::downgrade(&cb));
        let cached = inv.cards.borrow().clone();
        if let Some(cards) = cached {
            cb(cards)
        } else if !inv.busy.get() && inv.pending.borrow().is_none() {
            inv.load()
        }
    });
    cb
}
pub fn invalidate() {
    INVENTORY.with(|inv| inv.schedule())
}

pub fn discover() -> Vec<Card> {
    let mut cards = local();
    external_shares(&mut cards);
    cards
}

fn local() -> Vec<Card> {
    let Ok(output) = Command::new("lsblk")
        .args([
            "--json",
            "--tree",
            "--all",
            "--bytes",
            "--output",
            "PATH,TYPE,MODEL,FSTYPE,LABEL,UUID,RM,RO,MOUNTPOINTS,SIZE,PARTTYPE,TRAN,PTTYPE,PARTUUID,DISK-SEQ,MAJ:MIN",
        ])
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let Ok(mut json) = serde_json::from_slice::<Value>(&output.stdout) else {
        return Vec::new();
    };
    if let Some(roots) = json.get_mut("blockdevices").and_then(Value::as_array_mut)
        && let Ok((_, objects)) = inventory()
    {
        for root in roots {
            enrich_filesystem(root, &objects);
        }
    }
    let fs = FsInfo::new();
    let mut cards = Vec::new();
    if let Some(roots) = json.get("blockdevices").and_then(Value::as_array) {
        for root in roots {
            visit(root, &fs, &mut cards, false, None);
        }
    }
    cards
}

fn enrich_filesystem(node: &mut Value, objects: &Objects) {
    if let Some(block) = field(node, "path").and_then(|path| block_for(objects, path.as_ref())) {
        let value = |key| block.get(key).and_then(glib::Variant::str);
        for (field_name, property_name) in [
            ("fstype", "IdType"),
            ("label", "IdLabel"),
            ("uuid", "IdUUID"),
        ] {
            if field(node, field_name).is_none()
                && let Some(data) = value(property_name).filter(|data| !data.is_empty())
            {
                node[field_name] = data.into();
            }
        }
        node["udisks-blank"] = (value("IdType") == Some("") && value("IdUsage") == Some("")).into();
        node["udisks-automount"] = (property(block, "HintAuto")
            && !property(block, "HintSystem")
            && !property(block, "HintIgnore"))
        .into();
    }
    if let Some(children) = node.get_mut("children").and_then(Value::as_array_mut) {
        for child in children {
            enrich_filesystem(child, objects);
        }
    }
}

fn external_shares(cards: &mut Vec<Card>) {
    for point in ufm_mount::monitor::Observer::new().points() {
        if !matches!(
            point.fstype.as_str(),
            "cifs" | "nfs" | "nfs4" | "fuse.sshfs" | "fuse.rclone" | "davfs" | "fuse.davfs"
        ) || point.path.starts_with(ufm_core::paths::mount_root())
        {
            continue;
        }
        // Inventory must not wake remote servers or block on an offline NFS mount.
        cards.push(Card {
            id: CardId::Device {
                path: point.path.clone(),
                mountpoint: Some(point.path.clone()),
            },
            label: point.source.clone(),
            detail: point.path.display().to_string(),
            icon: "network-server".into(),
            fraction: None,
            usage: point.fstype.clone(),
            state: None,
            can_open: true,
            volume: None,
            can_disconnect: false,
        });
    }
    let mut seen = std::collections::HashSet::new();
    cards.retain(|card| match &card.id {
        CardId::Device { path, .. } => seen.insert(path.clone()),
        _ => true,
    });
}

fn field<'a>(node: &'a Value, key: &str) -> Option<&'a str> {
    node.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn protected(node: &Value) -> bool {
    field(node, "fstype") == Some("swap")
        || node["mountpoints"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .any(|p| {
                matches!(
                    p,
                    "/" | "/etc"
                        | "/usr"
                        | "/var"
                        | "/home"
                        | "/boot"
                        | "/boot/efi"
                        | "/efi"
                        | "[SWAP]"
                        | "/sysroot"
                ) || (p.starts_with("/media/")
                    && std::path::Path::new(p)
                        .join("apks/.boot_repository")
                        .is_file())
                    || [
                        "/boot/",
                        "/home/",
                        "/var/",
                        "/usr/",
                        "/etc/",
                        "/sysroot/",
                        "/run/initramfs/",
                    ]
                    .iter()
                    .any(|prefix| p.starts_with(prefix))
            })
        || node["children"]
            .as_array()
            .is_some_and(|children| children.iter().any(protected))
}

fn visit(
    node: &Value,
    fs: &FsInfo,
    cards: &mut Vec<Card>,
    parent_removable: bool,
    parent_model: Option<&str>,
) {
    visit_volume(
        node,
        fs,
        cards,
        parent_removable,
        parent_model,
        node,
        protected(node),
    );
}

fn visit_volume(
    node: &Value,
    fs: &FsInfo,
    cards: &mut Vec<Card>,
    parent_removable: bool,
    parent_model: Option<&str>,
    disk: &Value,
    system: bool,
) {
    let kind = field(node, "type").unwrap_or("");
    let removable = parent_removable
        || field(node, "tran") == Some("usb")
        || node.get("rm").and_then(Value::as_bool).unwrap_or(false);
    let fstype = field(node, "fstype").unwrap_or("");
    let path = field(node, "path").unwrap_or("");
    let model = field(node, "model").or(parent_model);
    let leaf = node["children"].as_array().is_none_or(Vec::is_empty);
    if let Some(children) = node.get("children").and_then(Value::as_array) {
        for child in children {
            visit_volume(child, fs, cards, removable, model, disk, system);
        }
    }

    let optical = kind == "rom";
    let efi = field(node, "parttype")
        .is_some_and(|p| p.eq_ignore_ascii_case("c12a7328-f81f-11d2-ba4b-00a0c93ec93b"));
    let standalone_disk = kind == "disk" && leaf && field(node, "pttype").is_none();
    let size = node.get("size").and_then(Value::as_u64).unwrap_or(0);
    let reserved = field(node, "parttype").is_some_and(|ty| {
        matches!(
            ty.to_ascii_lowercase().as_str(),
            "0xef"
                | "0x05"
                | "0x0f"
                | "0x85"
                | "0x82"
                | "0x8e"
                | "0xfd"
                | "21686148-6449-6e6f-744e-656564454649"
                | "e3c9e316-0b5c-4db8-817d-f92df00215ae"
                | "de94bba4-06d1-4d40-a16a-bfd50179d6ac"
                | "0657fd6d-a4ab-43c4-84e5-0933c84b4f4f"
                | "e6d6d379-f507-44c2-a23c-238f2a3df928"
                | "a19d880f-05fc-4d3b-a006-743f0f84911e"
        )
    });
    if path.is_empty()
        || path.starts_with("/dev/loop")
        || path.starts_with("/dev/ram")
        || path.starts_with("/dev/zram")
        || efi
        || reserved
        || fstype == "swap"
        || !(optical
            || (standalone_disk && size > 0)
            || (kind == "part" && leaf && size > 0)
            || (matches!(kind, "part" | "lvm" | "crypt" | "raid1" | "raid0") && !fstype.is_empty()))
    {
        return;
    }

    let mountpoint = node
        .get("mountpoints")
        .and_then(Value::as_array)
        .and_then(|points| {
            let paths = || {
                points
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|path| !path.is_empty())
            };
            paths().find(|path| *path == "/").or_else(|| paths().next())
        })
        .map(PathBuf::from);
    let root = mountpoint
        .as_deref()
        .is_some_and(|p| p == std::path::Path::new("/"));
    let fallback = crate::tr("{size} Volume").replace("{size}", &ufm_core::entry::human_size(size));
    let label = if root {
        "System"
    } else if optical {
        field(node, "label").unwrap_or(super::window::mark("DVD Drive"))
    } else {
        field(node, "label").unwrap_or(&fallback)
    };
    let icon = if optical {
        "media-optical-dvd"
    } else if removable {
        "drive-removable-media"
    } else {
        "drive-harddisk"
    };
    let hints = mountpoint
        .as_deref()
        .map(|p| fs.hints(p))
        .unwrap_or_default();
    let state = if mountpoint.is_some() {
        node.get("ro")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            .then_some(super::window::mark("Read-only"))
    } else {
        Some(match fstype {
            "" if optical && size == 0 => super::window::mark("No disc"),
            "" if optical => super::window::mark("No readable disc"),
            "" if node["udisks-blank"].as_bool() == Some(true) => {
                super::window::mark("Unformatted")
            }
            "" => super::window::mark("Filesystem unknown"),
            "crypto_LUKS" => super::window::mark("Locked"),
            "ext2" | "ext3" | "ext4" | "btrfs" | "xfs" | "f2fs" | "vfat" | "exfat" | "ntfs"
            | "ntfs3" | "iso9660" | "udf" => super::window::mark("Not mounted"),
            _ => super::window::mark("Unsupported"),
        })
    };
    let usage = match (hints.free, hints.total) {
        (Some(free), Some(total)) if total > 0 => crate::tr("{free} free of {total}")
            .replace("{free}", &ufm_core::entry::human_size(free.min(total)))
            .replace("{total}", &ufm_core::entry::human_size(total)),
        _ if size > 0 && !(optical && fstype.is_empty()) => ufm_core::entry::human_size(size),
        _ => crate::tr(state.unwrap_or(super::window::mark("Mounted"))).into(),
    };
    let writable = node["ro"].as_bool() == Some(false) && disk["ro"].as_bool() == Some(false);
    let blank = state == Some("Unformatted");
    let identified = disk["disk-seq"].as_u64().is_some_and(|seq| seq > 0);
    let safe =
        !system && identified && size > 0 && matches!(field(disk, "type"), Some("disk" | "rom"));
    let volume = Volume {
        drive: PathBuf::from(field(disk, "path").unwrap_or(path)),
        token: format!(
            "{path}:{fstype}:{}:{}:{}:{}:{size}",
            disk["disk-seq"], node["maj:min"], node["partuuid"], node["uuid"]
        ),
        blank,
        format: safe
            && writable
            && leaf
            && !optical
            && (standalone_disk || kind == "part")
            && blank,
        eject: safe && (removable || optical),
        mount: state == Some("Not mounted"),
        managed: mountpoint.as_ref().is_some_and(|p| {
            private(p) || p.starts_with("/run/media") || p.starts_with("/media") && !system
        }),
        automount: removable
            && !system
            && state == Some("Not mounted")
            && node["udisks-automount"].as_bool() == Some(true),
    };
    cards.push(Card {
        id: CardId::Device {
            path: PathBuf::from(path),
            mountpoint: mountpoint.clone(),
        },
        label: label.into(),
        detail: [model, (!fstype.is_empty()).then_some(fstype), Some(path)]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · "),
        icon: icon.into(),
        fraction: hints.used_fraction(),
        usage,
        state,
        can_open: mountpoint.is_some(),
        volume: Some(volume),
        can_disconnect: false,
    });
}

/// Serialise mount preparation and drive operations, including hotplug automount.
pub static DRIVE_QUEUE: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub fn eject_button(volume: &Volume) -> gtk::Button {
    use gtk::prelude::*;
    let button = gtk::Button::from_icon_name("media-eject-symbolic");
    button.add_css_class("flat");
    button.add_css_class("circular");
    button.set_valign(gtk::Align::Center);
    button.set_tooltip_text(Some(&crate::tr(if volume.eject {
        "Eject"
    } else {
        "Unmount"
    })));
    button.set_action_target_value(Some(&volume.token.to_variant()));
    button.set_action_name(Some(if volume.eject {
        "win.eject"
    } else {
        "win.unmount-volume"
    }));
    button
}

type Props = std::collections::HashMap<String, glib::Variant>;
type Objects =
    std::collections::HashMap<glib::variant::ObjectPath, std::collections::HashMap<String, Props>>;
const SERVICE: &str = "org.freedesktop.UDisks2";
const BLOCK: &str = "org.freedesktop.UDisks2.Block";
const DRIVE: &str = "org.freedesktop.UDisks2.Drive";
const FS: &str = "org.freedesktop.UDisks2.Filesystem";

fn property(props: &Props, key: &str) -> bool {
    props.get(key).and_then(glib::Variant::get).unwrap_or(false)
}

fn block_for<'a>(objects: &'a Objects, path: &std::path::Path) -> Option<&'a Props> {
    objects
        .values()
        .filter_map(|obj| obj.get(BLOCK))
        .find(|block| is_device(block, path))
}

fn is_device(block: &Props, path: &std::path::Path) -> bool {
    block
        .get("Device")
        .and_then(|v| v.fixed_array::<u8>().ok())
        .and_then(|v| v.strip_suffix(&[0]))
        == Some(path.as_os_str().as_encoded_bytes())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DriveAction {
    Properties,
    Format,
    Eject,
}

fn disks_args(device: &std::path::Path, format: bool) -> Vec<&std::ffi::OsStr> {
    let mut args = vec![
        "gnome-disks".as_ref(),
        "--block-device".as_ref(),
        device.as_os_str(),
    ];
    if format {
        args.push("--format-device".as_ref());
    }
    args
}

fn open_disks(device: &std::path::Path, format: bool) -> Result<(), String> {
    gio::Subprocess::newv(&disks_args(device, format), gio::SubprocessFlags::NONE)
        .map(|_| ())
        .map_err(|e| format!("{} {e}", crate::tr("Could not open GNOME Disks.")))
}

/// Get a single snapshot for each mount or drive operation.
fn inventory() -> Result<(gio::DBusConnection, Objects), String> {
    let changed = || crate::tr("The drive changed or is no longer available.");
    let bus = gio::bus_get_sync(gio::BusType::System, gio::Cancellable::NONE)
        .map_err(|e| e.to_string())?;
    let reply = bus
        .call_sync(
            Some(SERVICE),
            "/org/freedesktop/UDisks2",
            "org.freedesktop.DBus.ObjectManager",
            "GetManagedObjects",
            None,
            None,
            gio::DBusCallFlags::NONE,
            5000,
            gio::Cancellable::NONE,
        )
        .map_err(|e| e.to_string())?;
    let (objects,) = reply.get::<(Objects,)>().ok_or_else(changed)?;
    Ok((bus, objects))
}

fn private(point: &std::path::Path) -> bool {
    point.starts_with(ufm_core::paths::mount_root().join("devices"))
}

fn legacy_unmount(device: &std::path::Path, target: &std::path::Path) -> Result<(), String> {
    let out = Command::new("/usr/bin/pkexec")
        .arg(ufm_mount::plan::HELPER)
        .arg("device-unmount")
        .arg("--device")
        .arg(device)
        .arg("--target")
        .arg(target)
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(format!(
            "{} {}",
            crate::tr("Could not unmount the volume."),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

// Revalidate after taking the same queue as eject. UDisks enforces the active
// session policy, selects safe filesystem defaults and owns the mount directory.
pub fn change_mount(
    token: &str,
    expected: Option<&PathBuf>,
    automatic: bool,
) -> Result<PathBuf, String> {
    use glib::variant::ToVariant;
    let _guard = DRIVE_QUEUE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let changed = || crate::tr("The drive changed or is no longer available.");
    let cards = local();
    let card = cards
        .iter()
        .find(|c| c.volume.as_ref().is_some_and(|v| v.token == token))
        .ok_or_else(changed)?;
    let v = card.volume.as_ref().ok_or_else(changed)?;
    let CardId::Device { path, mountpoint } = &card.id else {
        return Err(changed());
    };
    if expected.is_none()
        && let Some(point) = mountpoint
    {
        return Ok(point.clone());
    }
    if mountpoint.as_ref() != expected || (automatic && !v.automount) || !(v.mount || v.managed) {
        return Err(changed());
    }
    if let Some(point) = expected
        && private(point)
    {
        legacy_unmount(path, point)?;
        return Ok(point.clone());
    }
    let (bus, objects) = inventory()?;
    let (object, interfaces) = objects
        .iter()
        .find(|(_, i)| {
            i.contains_key(FS)
                && i.get(BLOCK)
                    .is_some_and(|b| is_device(b, path) && !property(b, "HintIgnore"))
        })
        .ok_or_else(changed)?;
    if automatic
        && (property(&interfaces[BLOCK], "HintSystem") || !property(&interfaces[BLOCK], "HintAuto"))
    {
        return Err(changed());
    }
    let mut options = Props::new();
    if automatic {
        options.insert("auth.no_user_interaction".into(), true.to_variant());
    }
    let method = if expected.is_none() {
        options.insert("options".into(), "nodev,nosuid".to_variant());
        "Mount"
    } else {
        "Unmount"
    };
    let reply = bus
        .call_sync(
            Some(SERVICE),
            object.as_str(),
            FS,
            method,
            Some(&(options,).to_variant()),
            None,
            if automatic {
                gio::DBusCallFlags::NONE
            } else {
                gio::DBusCallFlags::ALLOW_INTERACTIVE_AUTHORIZATION
            },
            60_000,
            gio::Cancellable::NONE,
        )
        .map_err(|e| e.to_string())?;
    if let Some(point) = expected {
        return Ok(point.clone());
    }
    reply
        .get::<(String,)>()
        .map(|(point,)| PathBuf::from(point))
        .filter(|p| p.is_absolute())
        .ok_or_else(changed)
}

pub fn drive_operation(token: &str, action: DriveAction) -> Result<(), String> {
    let _guard = DRIVE_QUEUE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let changed = || crate::tr("The drive changed or is no longer available.");
    let cards = local();
    let card = cards
        .iter()
        .find(|c| c.volume.as_ref().is_some_and(|v| v.token == token))
        .ok_or_else(changed)?;
    let v = card.volume.as_ref().ok_or_else(changed)?;
    let CardId::Device { path, .. } = &card.id else {
        return Err(changed());
    };
    match action {
        DriveAction::Properties => return open_disks(path, false),
        DriveAction::Format if !v.format => return Err(changed()),
        DriveAction::Eject if !v.eject => return Err(changed()),
        _ => {}
    }
    let (bus, objects) = inventory()?;
    let block = block_for(&objects, path).ok_or_else(changed)?;
    if property(block, "HintIgnore") {
        return Err(changed());
    }
    if action == DriveAction::Format {
        let usage = block.get("IdUsage").and_then(glib::Variant::str);
        if block.get("ReadOnly").and_then(glib::Variant::get) != Some(false)
            || usage != Some(if v.blank { "" } else { "filesystem" })
            || (v.blank && block.get("IdType").and_then(glib::Variant::str) != Some(""))
        {
            return Err(changed());
        }
        return open_disks(path, true);
    }
    let drive_path = block_for(&objects, &v.drive)
        .and_then(|p| p.get("Drive"))
        .and_then(glib::Variant::get::<glib::variant::ObjectPath>)
        .ok_or_else(changed)?;
    let drive = objects
        .get(&drive_path)
        .and_then(|o| o.get(DRIVE))
        .ok_or_else(changed)?;
    let operation = eject_method(drive, &objects)?;
    eject(&bus, &objects, &cards, drive_path.as_str(), operation)
}

fn eject_method(drive: &Props, objects: &Objects) -> Result<&'static str, String> {
    if property(drive, "Ejectable") {
        Ok("Eject")
    } else if property(drive, "CanPowerOff") {
        if let Some(sibling) = drive
            .get("SiblingId")
            .and_then(glib::Variant::str)
            .filter(|s| !s.is_empty())
            && objects
                .values()
                .filter_map(|o| o.get(DRIVE))
                .filter(|d| d.get("SiblingId").and_then(glib::Variant::str) == Some(sibling))
                .count()
                > 1
        {
            return Err(crate::tr(
                "This drive shares power with other drives. Unmount its volumes separately.",
            ));
        }
        Ok("PowerOff")
    } else {
        Err(crate::tr(
            "This drive cannot be ejected. Unmount its volumes separately.",
        ))
    }
}

fn eject(
    bus: &gio::DBusConnection,
    objects: &Objects,
    cards: &[Card],
    drive_path: &str,
    operation: &str,
) -> Result<(), String> {
    use glib::variant::ToVariant;
    let call = |path: &str, iface: &str, method: &str| {
        bus.call_sync(
            Some(SERVICE),
            path,
            iface,
            method,
            Some(&(Props::new(),).to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            60_000,
            gio::Cancellable::NONE,
        )
        .map_err(|e| e.to_string())
    };
    // Never force an unmount. The Files helper owns only its private mounts.
    for (object, interfaces) in objects {
        let Some(block) = interfaces.get(BLOCK) else {
            continue;
        };
        if block.get("Drive").and_then(glib::Variant::str) != Some(drive_path) {
            continue;
        }
        let Some(points) = interfaces
            .get(FS)
            .and_then(|props| props.get("MountPoints"))
        else {
            continue;
        };
        if points.n_children() == 0 {
            continue;
        }
        let managed = cards.iter().find_map(|card| {
            let CardId::Device {
                path,
                mountpoint: Some(point),
            } = &card.id
            else {
                return None;
            };
            (private(point) && is_device(block, path)).then_some((path, point))
        });
        if let Some((device, target)) = managed {
            legacy_unmount(device, target)?;
        } else {
            call(object.as_str(), FS, "Unmount")?;
        }
    }
    call(drive_path, DRIVE, operation).map(|_| ())
}

#[cfg(test)]
mod tests {
    #[test]
    fn fast_recovery_when_either_monitor_is_missing() {
        for dev in [true, false] {
            for bus in [true, false] {
                let seconds = super::recovery_delay(dev, bus).as_secs();
                assert_eq!(seconds, if dev && bus { 120 } else { 30 });
            }
        }
    }

    use super::*;

    fn volumes(node: &Value) -> Vec<Volume> {
        let mut cards = Vec::new();
        visit(node, &FsInfo::new(), &mut cards, false, None);
        cards.into_iter().filter_map(|c| c.volume).collect()
    }

    #[test]
    fn sidebar_uses_only_mounted_paths_and_never_a_device_node() {
        for (point, shown) in [
            (None, false),
            (Some("/dev/sdb1"), false),
            (Some("/run/media/test/USB"), true),
        ] {
            let node = serde_json::json!({"path":"/dev/sdb1","type":"part","fstype":"ext4","size":4096,"mountpoints":[point]});
            let mut cards = Vec::new();
            visit(&node, &FsInfo::new(), &mut cards, false, None);
            let card = &cards[0];
            assert!(!card.label.starts_with("/dev/"));
            assert_eq!(card.volume.as_ref().unwrap().managed, shown);
            for controls in [false, true] {
                assert_eq!(sidebar_place(card, controls).is_some(), shown);
            }
        }
    }

    #[test]
    fn eject_prefers_media_eject_and_refuses_shared_power() {
        use glib::variant::ToVariant;
        let mut drive = Props::from([
            ("CanPowerOff".into(), true.to_variant()),
            ("SiblingId".into(), "usb".to_variant()),
        ]);
        assert_eq!(eject_method(&drive, &Objects::new()).unwrap(), "PowerOff");
        let mut objects = Objects::new();
        for path in ["/disk1", "/disk2"] {
            objects.insert(
                glib::variant::ObjectPath::try_from(path).unwrap(),
                std::collections::HashMap::from([(DRIVE.into(), drive.clone())]),
            );
        }
        let reply = (objects,).to_variant();
        assert_eq!(reply.type_().as_str(), "(a{oa{sa{sv}}})");
        let (objects,) = reply.get::<(Objects,)>().unwrap();
        assert!(eject_method(&drive, &objects).is_err());
        drive.insert("Ejectable".into(), true.to_variant());
        assert_eq!(eject_method(&drive, &objects).unwrap(), "Eject");
        assert!(eject_method(&Props::new(), &objects).is_err());
    }

    #[test]
    fn properties_selects_even_a_protected_partition_without_formatting() {
        let disk = serde_json::json!({"path":"/dev/sda","type":"disk","ro":true,
            "disk-seq":17,"children":[{"path":"/dev/sda2","type":"part",
            "fstype":"ext4","size":4096,"ro":true,"mountpoints":["/"]}]});
        let volume = volumes(&disk).remove(0);
        let rows = volume.menu();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].action, "win.drive-properties");
        assert_eq!(rows[0].target.as_ref(), Some(&volume.token));
        assert_eq!(
            disks_args(std::path::Path::new("/dev/sda2"), false)
                .iter()
                .map(|s| s.to_str().unwrap())
                .collect::<Vec<_>>(),
            ["gnome-disks", "--block-device", "/dev/sda2"]
        );
    }

    #[test]
    fn only_blank_internal_or_writable_removable_volumes_offer_format() {
        let mut disk = serde_json::json!({"path":"/dev/sdb","type":"disk","size":4096,
            "disk-seq":17,"ro":false,"maj:min":"8:16"});
        assert!(!volumes(&disk)[0].format);
        disk["udisks-blank"] = true.into();
        let blank = volumes(&disk).remove(0);
        assert!(blank.blank && blank.format && !blank.eject);
        assert_eq!(
            disks_args(std::path::Path::new("/dev/sdb"), true)
                .iter()
                .map(|s| s.to_str().unwrap())
                .collect::<Vec<_>>(),
            [
                "gnome-disks",
                "--block-device",
                "/dev/sdb",
                "--format-device"
            ]
        );
        disk["fstype"] = "ext4".into();
        assert!(!volumes(&disk)[0].format);
        disk["tran"] = "usb".into();
        let usb = volumes(&disk).remove(0);
        assert!(!usb.format && usb.eject && usb.mount && !usb.blank);
        disk["disk-seq"] = 18.into();
        assert_ne!(usb.token, volumes(&disk)[0].token);
        disk["ro"] = true.into();
        assert!(!volumes(&disk)[0].format && volumes(&disk)[0].eject);
        disk["ro"] = false.into();
        for signature in ["crypto_LUKS", "linux_raid_member", "LVM2_member", "unknown"] {
            disk["fstype"] = signature.into();
            assert!(!volumes(&disk)[0].format);
        }
    }

    #[test]
    fn a_system_mount_protects_the_entire_disk_including_blank_siblings() {
        let mut disk = serde_json::json!({"path":"/dev/sdb","type":"disk","size":4096,
            "disk-seq":17,"ro":false,"pttype":"gpt","children":[
            {"type":"part","path":"/dev/sdb1","pttype":"gpt","ro":false,"size":2048,"udisks-blank":true},
            {"type":"part","path":"/dev/sdb2","fstype":"ext4","size":2048,"ro":false}]});
        let parts = volumes(&disk);
        assert_eq!(parts.len(), 2);
        assert!(parts[0].format && !parts[1].format);
        disk["rm"] = true.into();
        for point in ["/", "/boot/efi", "/home", "/var/home", "[SWAP]"] {
            disk["children"][1]["mountpoints"] = serde_json::json!([point]);
            assert!(volumes(&disk).iter().all(|v| !v.format && !v.eject));
        }
        disk["children"] = serde_json::json!([]);
        assert!(volumes(&disk).is_empty());
    }

    #[test]
    fn usb_transport_marks_children_removable_even_when_rm_is_false() {
        let node = serde_json::json!({"path":"/dev/sdb", "type":"disk", "tran":"usb", "rm":false,
            "children":[{"path":"/dev/sdb1", "type":"part", "fstype":"exfat", "size":1024, "mountpoints":[null]}]});
        let mut cards = Vec::new();
        visit(&node, &FsInfo::new(), &mut cards, false, None);
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].icon, "drive-removable-media");
        assert!(cards[0].usage.contains("1.0 kB"));
    }

    #[test]
    fn optical_drives_remain_visible_with_or_without_a_data_disc() {
        let nodes = [
            serde_json::json!({"path":"/dev/sr0","type":"rom","model":"  DVD Writer  ","size":0}),
            serde_json::json!({"path":"/dev/sr1","type":"rom","model":"DVD-ROM","fstype":"udf","label":"Backup","size":4_700_000_000u64}),
        ];
        let mut cards = Vec::new();
        for node in &nodes {
            visit(node, &FsInfo::new(), &mut cards, false, None);
        }
        assert_eq!(cards.len(), 2);
        assert_eq!(cards[0].icon, "media-optical-dvd");
        assert_eq!(cards[0].detail, "DVD Writer · /dev/sr0");
        assert_eq!(cards[0].usage, "No disc");
        assert_eq!(cards[1].icon, "media-optical-dvd");
        assert_eq!(cards[1].label, "Backup");
        assert_eq!(cards[1].usage, "4.7 GB");
        assert_eq!(cards[1].state, Some("Not mounted"));
    }

    #[test]
    fn drive_models_follow_partitions_and_blank_drives_keep_their_own_card() {
        let nodes = [
            serde_json::json!({"path":"/dev/sda","type":"disk","model":"Internal SSD",
                "children":[{"path":"/dev/sda1","type":"part","label":"Data","fstype":"ext4","size":100_000_000_000u64}]}),
            serde_json::json!({"path":"/dev/sdb","type":"disk","model":"External SSD","size":250_000_000_000u64}),
        ];
        let mut cards = Vec::new();
        for node in &nodes {
            visit(node, &FsInfo::new(), &mut cards, false, None);
        }
        assert_eq!(cards.len(), 2);
        assert_eq!(cards[0].detail, "Internal SSD · ext4 · /dev/sda1");
        assert_eq!(cards[1].detail, "External SSD · /dev/sdb");
        assert_eq!(cards[1].usage, "250 GB");
        assert_eq!(cards[1].state, Some("Filesystem unknown"));
    }

    #[test]
    fn udisks_supplies_missing_fat_metadata_for_usb_disks_and_partitions() {
        use glib::variant::ToVariant;

        for path in ["/dev/sdb", "/dev/sdb1"] {
            let block = Props::from([
                (
                    "Device".into(),
                    [path.as_bytes(), &[0]].concat().to_variant(),
                ),
                ("IdType".into(), "vfat".to_variant()),
                ("IdLabel".into(), "QAUSB".to_variant()),
                ("IdUUID".into(), "C001-FEED".to_variant()),
                ("IdUsage".into(), "filesystem".to_variant()),
                ("HintAuto".into(), true.to_variant()),
            ]);
            let objects = Objects::from([(
                glib::variant::ObjectPath::try_from("/test/block").unwrap(),
                [(BLOCK.to_string(), block)].into(),
            )]);
            let mut disk = serde_json::json!({"path":"/dev/sdb","type":"disk",
                "size":4096,"disk-seq":17,"ro":false,"tran":"usb"});
            if path != "/dev/sdb" {
                disk["children"] = serde_json::json!([{"path":path,"type":"part",
                    "size":2048,"ro":false}]);
            }
            enrich_filesystem(&mut disk, &objects);
            let mut cards = Vec::new();
            visit(&disk, &FsInfo::new(), &mut cards, false, None);
            let card = cards.remove(0);
            assert_eq!(card.label, "QAUSB");
            assert_eq!(card.state, Some("Not mounted"));
            let volume = card.volume.unwrap();
            assert!(volume.mount && volume.automount && !volume.format);
        }
    }

    #[test]
    fn inventory_keeps_system_unmounted_and_locked_volumes_but_skips_efi() {
        let nodes: Value = serde_json::json!({"blockdevices": [
            {"path":"/dev/vda1","type":"part","fstype":"ext4","label":"System","mountpoints":["/"]},
            {"path":"/dev/vda2","type":"part","fstype":"vfat","label":"EFI","parttype":"c12a7328-f81f-11d2-ba4b-00a0c93ec93b","mountpoints":[null]},
            {"path":"/dev/sdb1","type":"part","fstype":"exfat","label":"Photos","mountpoints":[null],"rm":true},
            {"path":"/dev/sdc1","type":"part","fstype":"crypto_LUKS","label":"Private","mountpoints":[null]}
        ]});
        let fs = FsInfo::new();
        let mut cards = Vec::new();
        for node in nodes["blockdevices"].as_array().unwrap() {
            visit(node, &fs, &mut cards, false, None);
        }
        assert_eq!(
            cards
                .iter()
                .map(|card| card.label.as_str())
                .collect::<Vec<_>>(),
            ["System", "Photos", "Private"]
        );
        assert_eq!(cards[1].state, Some("Not mounted"));
        assert_eq!(cards[2].state, Some("Locked"));
    }
}
