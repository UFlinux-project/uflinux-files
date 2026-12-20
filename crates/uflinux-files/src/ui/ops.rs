//! File operations: new folder, rename, trash, delete, copy and paste.
//!
//! The work is `GIO`'s. [`gio::File`] does the reading, copying and removing,
//! which means this module does not reimplement `rename(2)` semantics, the
//! trash-directory specification, or the copy-then-delete fallback that a move
//! across filesystems needs. What it adds is the three decisions `GIO` leaves to
//! the caller: what to call something when the name is taken, which rows a
//! batch may not touch, and what to say when only part of a batch succeeded.
//!
//! Every operation runs on a worker thread and reports through the window's
//! listing queue (see [`super::job`]), for the same reason a directory read
//! does: a copy that crosses onto a USB stick or off a network mount blocks for
//! as long as the write takes, and a window that froze for it looks broken.
//!
//! One thing `GIO` does *not* do is copy a directory: `g_file_copy` refuses one
//! outright. [`copy_tree`] is the recursion that covers it, and it is also why
//! [`remove_all`] exists — `g_file_delete` will not remove a folder that still
//! has anything in it either.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use adw::prelude::*;

use ufm_core::Location;
use ufm_core::entry::Entry;
use ufm_vfs::du;

use super::job::{Event, Handle};
use super::jobs::{Brake, Jobs, Kind, Reporter, Unit};
use super::transfer;
use super::undo::{self, Displaced, Effect, Record, Stash, Trashed};

/// No cancellation flag, for the calls that finish in one system call and would
/// only grow an argument list by taking one. The operations that can take a
/// while pass a [`Brake`] instead, which is what the Cancel button pulls.
const NO_CANCEL: Option<&gio::Cancellable> = None;

/// Copy without following symlinks, so a link arrives as a link rather than as
/// a second copy of whatever it pointed at.
const COPY_FLAGS: gio::FileCopyFlags = gio::FileCopyFlags::NOFOLLOW_SYMLINKS;

/// Metadata flags for [`gio::FileExt::copy_attributes`]. `ALL_METADATA` asks
/// for everything the filesystem can carry, including the timestamps that a
/// plain copy would leave at now.
const META_FLAGS: gio::FileCopyFlags = gio::FileCopyFlags::ALL_METADATA.union(COPY_FLAGS);

/// The attributes an enumeration has to return for the recursion to work: the
/// name to recurse on, and the type to decide whether to.
const ENUMERATE: &str = "standard::name,standard::type,standard::size";

/// The attributes a collision needs: what the row is, how big, and when it last
/// changed. Nothing else is worth a `stat` before a prompt opens.
const SIDE_ATTRIBUTES: &str = "standard::type,standard::size,time::modified";

/// The one attribute name [`side_of`] reads a timestamp from, so the list above
/// and the read below cannot drift apart.
const TIME_MODIFIED: &str = "time::modified";

/// The name the new-folder dialog offers before any counter is added.
const UNTITLED: &str = super::window::mark("Untitled folder");

/// What a paste should do with what the clipboard holds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Transfer {
    /// Leave the originals where they are. The default, because a clipboard that
    /// has been written to by an older version of the settings file, or one the
    /// user has not chosen a transfer for yet, should not destroy anything.
    #[default]
    Copy,
    /// Move them, which is what a cut means.
    Move,
}

impl Transfer {
    /// The past tense of this operation, for the message it reports with. The
    /// banner looks the word up (`ops.rs`), so both arms carry the marker.
    #[must_use]
    pub fn past(self) -> &'static str {
        match self {
            Self::Copy => super::window::mark("Copied"),
            Self::Move => super::window::mark("Moved"),
        }
    }
}

/// What the user picked up, and what a paste should do with it.
///
/// Held by the window rather than by a global clipboard: a cut in one window
/// pasting into another would need a selection to survive being copied out of a
/// listing that window no longer has, and the two windows can disagree about
/// whether a row is even still there.
#[derive(Debug, Clone, Default)]
pub struct Clipboard {
    sources: Vec<Entry>,
    transfer: Transfer,
}

impl Clipboard {
    /// Remember `entries` for a later paste. `transfer` says whether the user
    /// copied or cut them, which is the only difference a paste can see.
    pub fn set(&mut self, entries: &[Entry], transfer: Transfer) {
        self.sources = entries.to_vec();
        self.transfer = transfer;
    }

    /// Forget the selection. A cut that has been pasted stays put until the user
    /// picks something up again, which is what every other file manager does and
    /// what lets one cut feed two folders.
    pub fn clear(&mut self) {
        self.sources.clear();
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.sources.is_empty()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.sources.len()
    }

    #[must_use]
    pub fn transfer(&self) -> Transfer {
        self.transfer
    }

    /// What a paste into `folder` would actually do.
    #[must_use]
    pub fn plan(&self, folder: &Location) -> Plan {
        plan(&self.sources, folder, self.transfer)
    }
}

/// One planned step: put `from` at `to`, name included.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    /// Where it reads from.
    pub from: Location,
    /// Where it writes to. Unique unless the user answered a [`Conflict`] by
    /// replacing, in which case it is the taken name and `replace` says so.
    pub to: Location,
    /// Whether a row already at `to` is to be thrown away to make room. Set only
    /// by an answer to a collision, which is the only way this program comes to
    /// destroy a file it did not put there.
    pub replace: bool,
    /// How big the row is, when the listing already knew. `None` for a folder,
    /// whose size is not in a listing and is not worth a walk before a paste has
    /// decided it will touch the row at all. A plan whose every step has one is a
    /// plan that can report a percentage; one with a `None` anywhere can report
    /// only rows finished, which is the difference between a bar that measures
    /// and a bar that merely moves.
    pub bytes: Option<u64>,
}

impl Step {
    /// A step that writes where nothing is in the way.
    #[must_use]
    pub fn new(from: Location, to: Location) -> Self {
        Self {
            from,
            to,
            replace: false,
            bytes: None,
        }
    }
}

/// A row whose name the target folder already has, and everything the prompt
/// needs to describe the two rows that want the same name.
///
/// Recorded by [`plan`] rather than resolved there. Whether a collision should
/// become `report (2).pdf` or throw the old file away is a question about what
/// the user meant, and a file manager that guesses wrong in one direction fills
/// the disk with copies while guessing wrong in the other loses a file.
#[derive(Debug, Clone)]
pub struct Conflict {
    /// Which entry of [`Plan::steps`] this is about. The index rather than a copy
    /// of the step is what lets an answer put the step back in the order the user
    /// picked the rows in.
    pub at: usize,
    /// The name both rows want.
    pub name: String,
    /// The folder being pasted into.
    pub into: Location,
    /// The row that would arrive, from the listing the paste was asked for.
    pub incoming: Side,
    /// The row already on disk, when a `stat` for it came back. Read from the
    /// filesystem rather than from a listing: a listing can be seconds old, and a
    /// prompt that describes a file which is already gone is worse than one that
    /// says nothing about it.
    pub existing: Option<Side>,
    /// Whether the two rows are the same row as far as a person comparing them
    /// can tell: same kind, same length, modified in the same second. The prompt
    /// says so in words and starts on Skip, because pasting a copy of a file over
    /// a file that is already that file writes the same bytes twice and changes
    /// nothing. Decided here rather than in the prompt, so that the rule is one
    /// and is testable without a display.
    pub identical: bool,
    /// Whether the row that would arrive is newer than the one standing there.
    /// What the "Overwrite if newer" answer is asked about, and `false` when
    /// either side has no modification time: a program that cannot tell which of
    /// two files is the later one has no business quietly picking one.
    pub newer: bool,
    /// How many further collisions this paste will run into after this one. The
    /// prompt turns that into a "apply to the rest" answer, and a prompt that
    /// offers to answer questions there are no longer is would be lying about
    /// the batch.
    pub more: usize,
}

/// One side of a collision, in the three terms a person actually compares: what
/// kind of row it is, how full, and when it last changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Side {
    /// Whether it is a folder rather than a file.
    pub folder: bool,
    /// Bytes for a file, entries for a folder.
    pub size: u64,
    /// When it last changed, when the filesystem says.
    pub modified: Option<SystemTime>,
}

impl Side {
    /// Describe the row a listing reports.
    #[must_use]
    pub fn of(entry: &Entry) -> Self {
        Self {
            folder: entry.kind.is_dir(),
            size: if entry.kind.is_dir() {
                u64::from(entry.child_count.unwrap_or(0))
            } else {
                entry.size
            },
            modified: entry.modified,
        }
    }
}

/// An answer to one collision. `*All` variants answer the rest of the batch
/// without asking again; see [`resolve`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choose {
    /// Throw the row already there away and put this one in its place.
    Replace,
    /// Put this one beside it, under the free name [`plan`] already worked out.
    Rename,
    /// Leave the folder alone as far as this row goes.
    Skip,
    /// Replace, but only when the row that would arrive is the later of the two;
    /// otherwise this row is left alone. What the prompt offers when both sides
    /// know when they changed, because it is the answer that cannot lose work:
    /// the file being written over is the one that has not been touched since.
    Newer,
    /// Replace, and answer the rows behind this one the same way.
    ReplaceAll,
    /// Rename, and answer the rows behind this one the same way.
    RenameAll,
    /// Skip, and answer the rows behind this one the same way.
    SkipAll,
    /// Replace if newer, and answer the rows behind this one the same way.
    NewerAll,
    /// Abandon the whole paste.
    Cancel,
}

/// Whether the two sides of a collision are the same row for the user's purposes.
///
/// Same kind, same length, modified in the same second — the three things the
/// prompt puts on screen, and all it can compare without reading both files,
/// which for a pair of two-gigabyte videos would cost a copy's worth of I/O to
/// avoid a copy's worth of I/O. A folder's size is its child count on one side
/// and nothing on the other, so a pair of folders is judged on time alone.
#[must_use]
fn identical(incoming: &Side, existing: &Side) -> bool {
    if incoming.folder != existing.folder || incoming.modified != existing.modified {
        return false;
    }
    incoming.folder || incoming.size == existing.size
}

/// Whether the arriving row changed later than the one standing there.
///
/// A missing time on either side answers `false`: not "the same age" but "not
/// knowable", which is the difference between offering a rule and applying one
/// that cannot be checked.
#[must_use]
fn arrives_newer(incoming: &Side, existing: &Side) -> bool {
    match (incoming.modified, existing.modified) {
        (Some(arriving), Some(standing)) => arriving > standing,
        _ => false,
    }
}

impl Step {
    /// The name to say in a message about this step.
    pub(crate) fn label(&self) -> String {
        self.from.file_name().unwrap_or("item").to_string()
    }
}

/// A rename worked out in advance: where the row goes, and what to say when it
/// cannot go there.
#[derive(Debug)]
pub enum RenamePlan {
    /// Rename this row to that location.
    Go {
        /// The row to rename.
        from: Location,
        /// The new name, already checked against what is on disk.
        to: Location,
        /// The folder the row lives in, for the refresh.
        folder: Location,
        /// The row's name before the change, for the message.
        label: String,
    },
    /// The name is the one the row already has. Nothing to do, nothing to say.
    Unchanged,
    /// The reason this rename was refused, worded for the banner.
    Refused(String),
}

/// A paste worked out in advance: what will happen, what will not, and what the
/// user has not answered yet.
///
/// A plan straight out of [`plan`] may still carry [`Plan::conflicts`], which
/// means its steps are written under names nobody has agreed to. [`resolve`] is
/// what clears them; [`paste`] resolves an unanswered plan by renaming, so a
/// caller with no prompt gets the behaviour this program had before there was
/// one rather than an overwrite.
#[derive(Debug, Default)]
pub struct Plan {
    /// The steps to run, in the order the user picked them.
    pub steps: Vec<Step>,
    /// Rows that will not be touched, each already worded for the banner.
    pub skipped: Vec<String>,
    /// Collisions waiting for an answer, in the order their steps appear.
    pub conflicts: Vec<Conflict>,
}

impl Plan {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }
}

/// What happened to one row that was thrown away.
enum Gone {
    /// It is in the trash directory.
    Trashed,
    /// It is gone for good, because the user asked for that or because the
    /// filesystem has no trash directory to put it in.
    Deleted,
}

/// How an operation turned out, for the banner and for the refresh.
#[derive(Debug)]
pub struct Outcome {
    /// Whether the operation did what was asked. A partial success is `false`,
    /// because the rows that failed are the interesting part of the answer.
    pub ok: bool,
    /// What to tell the user. Empty means there is nothing to say.
    pub message: String,
    /// The folders whose listings this invalidated, deduplicated. The window
    /// re-reads the one on screen; a parent column that is stale gets a reload.
    /// A failure that changed nothing reports nothing here, which is what stops
    /// a refused operation from costing a directory read.
    pub changed: Vec<Location>,
    /// Rows that were destroyed rather than moved, in the order they left. The
    /// field above answers which listings are stale, which is not the same
    /// question as which rows no longer exist: a folder that lost a row and a
    /// folder that gained one both need re-reading, and only one of them had a
    /// row destroyed. The star list asks the second question, and nothing in the
    /// drawing path asks it, which is why it costs a vector per operation rather
    /// than being worked out from the re-read. Rows that went to the trash are
    /// left out — they can come back, and a star list that forgot a place the
    /// user can still restore loses something they meant to keep.
    pub removed: Vec<Location>,
    /// What the operation did, in the terms an inverse needs — `Some` for the
    /// operations that can be put back, and only for those. The window hands this
    /// to the job table, which is what makes the Undo button sensitive.
    ///
    /// Carried by the outcome rather than reported separately because the record
    /// and the report describe one event: an operation that failed halfway has a
    /// record of the part it did, and a record that arrived beside a different
    /// message would be a claim about a folder the banner does not describe.
    pub undo: Option<Record>,
}

impl Outcome {
    pub(crate) fn done(message: impl Into<String>) -> Self {
        Self {
            ok: true,
            message: message.into(),
            changed: Vec::new(),
            removed: Vec::new(),
            undo: None,
        }
    }

    pub(crate) fn failed(message: impl Into<String>) -> Self {
        Self {
            ok: false,
            message: message.into(),
            changed: Vec::new(),
            removed: Vec::new(),
            undo: None,
        }
    }

    /// Say which folder this left behind. Takes `&mut self` because every call
    /// site has the location to hand before it starts working.
    pub(crate) fn note(&mut self, folder: &Location) {
        if !self.changed.contains(folder) {
            self.changed.push(folder.clone());
        }
    }

    /// Attach the reasons some rows were left out, turning a clean success into
    /// a report. A banner is the only place a skipped row can be mentioned, and
    /// a row that vanished without a word reads as a bug.
    #[must_use]
    pub(crate) fn with_skipped(mut self, skipped: &[String]) -> Self {
        if skipped.is_empty() {
            return self;
        }
        self.ok = false;
        self.message = if self.message.is_empty() {
            skipped.join("; ")
        } else {
            format!("{}; {}", self.message, skipped.join("; "))
        };
        self
    }
}

/// Work out what pasting `sources` into `folder` means.
///
/// Pure apart from the existence checks, which are one `stat` per candidate name
/// and are what makes the resulting [`Step`]s safe to run in any order.
///
/// A row whose name the folder already has is planned under a free name *and*
/// recorded as a collision. The step is the answer a file manager may give
/// without asking; the record is what lets it ask instead. Call [`resolve`] to
/// turn a plan with conflicts into one that is safe to run as answered.
#[must_use]
pub fn plan(sources: &[Entry], folder: &Location, transfer: Transfer) -> Plan {
    let mut plan = Plan::default();
    // Archive rows and `computer://` have no directory to write into; the reader
    // that produced them can list them but not change them.
    if !folder.is_real() {
        plan.skipped.push(
            crate::tr("{path}: paste needs a folder on disk.")
                .replace("{path}", &folder.display().to_string()),
        );
        return plan;
    }
    for source in sources {
        let from = &source.location;
        if !from.is_real() {
            plan.skipped
                .push(crate::tr("{name}: not a file on disk.").replace("{name}", &source.name));
            continue;
        }
        if transfer == Transfer::Copy && source.kind.is_dir() && folder.is_within(from) {
            plan.skipped.push(
                crate::tr("{name}: cannot copy a folder into itself.")
                    .replace("{name}", &source.name),
            );
            continue;
        }
        if transfer == Transfer::Move {
            // Moving a row into the folder it is already in is a no-op that
            // `g_file_move` answers with an error; saying so here is both cheaper
            // and clearer than passing that error through.
            if from.parent().as_ref() == Some(folder) {
                plan.skipped.push(
                    crate::tr("{name}: already in this folder.").replace("{name}", &source.name),
                );
                continue;
            }
            // `mv a a/b` is the one move that cannot be answered by renaming, and
            // `GIO` reports it as a failure partway through.
            if source.kind.is_dir() && folder.is_within(from) {
                plan.skipped.push(
                    crate::tr("{name}: cannot move a folder into itself.")
                        .replace("{name}", &source.name),
                );
                continue;
            }
        }
        let Ok(base) = folder.join(&source.name) else {
            plan.skipped.push(
                crate::tr("{name}: cannot be used as a name.").replace("{name}", &source.name),
            );
            continue;
        };
        // One `stat` per row, and the answer decides everything below: a free
        // name needs no decision from anyone, a taken one needs both a fallback
        // and a record of what is standing there.
        let taken = exists(&base);
        if taken {
            let incoming = Side::of(source);
            let existing = side_of(&base);
            // Both judgements are made here, from the one read of the standing
            // row, so that the prompt only has to say what they mean and the
            // rules can be tested without a display.
            let standing = existing.clone();
            plan.conflicts.push(Conflict {
                at: plan.steps.len(),
                name: source.name.clone(),
                into: folder.clone(),
                identical: standing
                    .as_ref()
                    .is_some_and(|side| identical(&incoming, side)),
                newer: standing
                    .as_ref()
                    .is_some_and(|side| arrives_newer(&incoming, side)),
                incoming,
                existing,
                more: 0,
            });
        }
        plan.steps.push(Step {
            from: from.clone(),
            // The rename answer, which is also the answer a plan with no prompt
            // gets. Computed even for a conflict so that answering `Rename` costs
            // nothing beyond moving the step back into place.
            to: if taken {
                accept(&base, exists)
            } else {
                base.clone()
            },
            replace: false,
            // The listing already carried a size for a file, and a folder's
            // child count is not a size. Whether the whole plan can be measured
            // is decided from these, in [`paste`].
            bytes: (!source.kind.is_dir()).then_some(source.size),
        });
    }
    // Filled in at the end rather than per row: a collision can only say how
    // many others follow it once the whole batch has been walked.
    let total = plan.conflicts.len();
    for (index, conflict) in plan.conflicts.iter_mut().enumerate() {
        conflict.more = total - index - 1;
    }
    plan
}

/// Apply the user's answers to the collisions in `plan`, in the order its steps
/// run.
///
/// The answers arrive through a callback rather than as a list for two reasons:
/// a prompt can be opened only for the collisions that are still worth asking
/// about — a standing `Replace all` answer means the rows behind it are never
/// shown — and the order the questions get asked is the order the work happens,
/// which is the one thing a paste may not get wrong.
///
/// The result has no conflicts left, so [`paste`] will run it as answered. A
/// [`Choose::Cancel`] abandons the whole paste rather than the one row: a user
/// who cancels a prompt about the third file did not ask for a partial copy.
#[must_use]
pub fn resolve(mut plan: Plan, mut answer: impl FnMut(&Conflict) -> Choose) -> Plan {
    if plan.conflicts.is_empty() {
        return plan;
    }
    let conflicts = std::mem::take(&mut plan.conflicts);
    let steps = std::mem::take(&mut plan.steps);
    // How many rows the paste was going to write, for the message a cancel
    // reports. `steps` is moved out of the plan below, so the number is taken
    // before that happens.
    let total = steps.len();
    let mut kept: Vec<Step> = Vec::with_capacity(total);
    // The reasons carried over from planning, with the rows the user declined
    // added to them: a skipped row is reported exactly like a row the folder
    // refused, because from the banner's point of view it is the same thing.
    let mut skipped = std::mem::take(&mut plan.skipped);
    // Where in `conflicts` the next step's collision would be. The list is built
    // in step order, so one cursor is enough.
    let mut next = 0_usize;
    // A `*All` answer leaves a standing answer for the collisions behind it, so
    // that answering once really does answer for the batch.
    let mut standing: Option<Choose> = None;
    for (index, mut step) in steps.into_iter().enumerate() {
        if conflicts
            .get(next)
            .is_none_or(|conflict| conflict.at != index)
        {
            kept.push(step);
            continue;
        }
        let conflict = conflicts[next].clone();
        next += 1;
        let choose = standing.unwrap_or_else(|| answer(&conflict));
        standing = match choose {
            Choose::ReplaceAll => Some(Choose::Replace),
            Choose::RenameAll => Some(Choose::Rename),
            Choose::SkipAll => Some(Choose::Skip),
            Choose::NewerAll => Some(Choose::Newer),
            _ => None,
        };
        match choose {
            Choose::Replace | Choose::ReplaceAll => {
                // The taken name, not the free one the plan was built with: this
                // answer says the row already there is the one that goes.
                if let Ok(joined) = conflict.into.join(&conflict.name) {
                    step.to = joined;
                }
                step.replace = true;
                kept.push(step);
            }
            Choose::Rename | Choose::RenameAll => kept.push(step),
            Choose::Newer | Choose::NewerAll => {
                // The same step the Replace answer would have written, but only
                // when the arriving row is provably the later of the two. When it
                // is not, the row is left where it is and reported, because a
                // paste that silently did nothing looks like a paste that worked.
                if conflict.newer {
                    if let Ok(joined) = conflict.into.join(&conflict.name) {
                        step.to = joined;
                    }
                    step.replace = true;
                    kept.push(step);
                } else {
                    skipped.push(
                        crate::tr("{name}: already up to date.").replace("{name}", &conflict.name),
                    );
                }
            }
            Choose::Skip | Choose::SkipAll => {
                skipped.push(crate::tr("{name}: not pasted.").replace("{name}", &conflict.name));
            }
            Choose::Cancel => {
                skipped.push(
                    crate::tr("Paste of {items} into {place} cancelled.")
                        .replace("{items}", &count(total))
                        .replace("{place}", &conflict.into.display().to_string()),
                );
                plan.steps.clear();
                plan.skipped = skipped;
                return plan;
            }
        }
    }
    plan.steps = kept;
    plan.skipped = skipped;
    plan
}

/// Describe the row already sitting at `location`, for the prompt that has to
/// compare two of them.
///
/// Read from the filesystem rather than from the listing on screen: a listing is
/// as old as the last time the folder was read, and a prompt that offers to
/// replace a file which is no longer there describes a file the user cannot see.
fn side_of(location: &Location) -> Option<Side> {
    let info = file(location)?
        .query_info(SIDE_ATTRIBUTES, gio::FileQueryInfoFlags::NONE, NO_CANCEL)
        .ok()?;
    let folder = info.file_type() == gio::FileType::Directory;
    Some(Side {
        folder,
        size: if folder {
            0
        } else {
            u64::try_from(info.size()).unwrap_or(0)
        },
        // Read as a string rather than as a number. `time::modified` is a
        // `UINT64` attribute, so `attribute_int64` trips a type assertion and
        // answers zero, and `attribute_status` is not a usable presence test —
        // it reports `Unset` for attributes a plain `stat` clearly filled in.
        // A value that is there prints as a number; one that is not prints as
        // nothing at all, which is the distinction the prompt cares about.
        modified: info
            .attribute_as_string(TIME_MODIFIED)
            .and_then(|reported| reported.parse::<i64>().ok())
            .map(epoch_seconds),
    })
}

/// A whole-second timestamp from the `time::modified` attribute, which `GIO`
/// reports as seconds around the epoch and a filesystem may report as a number
/// too large or too small to be a date at all.
///
/// Whole seconds is all the prompt compares: two rows modified in the same minute
/// are indistinguishable to a person deciding which one to keep. A clock so far
/// off the epoch that `SystemTime` cannot name it is reported as the epoch, which
/// reads as a file from 1970 — an honest answer to a filesystem lying about time.
#[must_use]
fn epoch_seconds(seconds: i64) -> SystemTime {
    let span = Duration::from_secs(seconds.unsigned_abs());
    let shifted = if seconds < 0 {
        SystemTime::UNIX_EPOCH.checked_sub(span)
    } else {
        SystemTime::UNIX_EPOCH.checked_add(span)
    };
    shifted.unwrap_or(SystemTime::UNIX_EPOCH)
}

/// `base`, or a free name beside it when `base` is taken.
pub(crate) fn accept(base: &Location, taken: impl Fn(&Location) -> bool) -> Location {
    if !taken(base) {
        return base.clone();
    }
    let Some(parent) = base.parent() else {
        return base.clone();
    };
    let name = base.file_name().unwrap_or("item");
    let named = unique_name(name, &mut |candidate: &str| {
        parent
            .join(candidate)
            .is_ok_and(|location| taken(&location))
    });
    parent.join(&named).unwrap_or_else(|_| base.clone())
}

/// A name `taken` says is free: `report.pdf`, then `report (2).pdf`,
/// `report (3).pdf`, and so on.
///
/// The counter goes before the extension because that is what keeps the
/// suggestion openable: `report.pdf (2)` is a file no image viewer will
/// recognise, and a name the user did not choose should still look like the file
/// it is a copy of.
#[must_use]
pub fn unique_name(name: &str, mut taken: impl FnMut(&str) -> bool) -> String {
    if !taken(name) {
        return name.to_string();
    }
    let (stem, extension) = split_name(name);
    for counter in 2..1000 {
        let candidate = format!("{stem} ({counter}){extension}");
        if !taken(&candidate) {
            return candidate;
        }
    }
    format!("{stem} (1000){extension}")
}

/// The name the new-folder dialog offers: `Untitled folder`, then `Untitled
/// folder 2`, `Untitled folder 3`.
///
/// No extension and no parentheses here: a folder is named after what it holds,
/// and a user who accepts the suggestion twice in a row expects the second one to
/// be the next in a series rather than a copy of a document.
#[must_use]
pub fn folder_name(mut taken: impl FnMut(&str) -> bool) -> String {
    if !taken(UNTITLED) {
        return UNTITLED.to_string();
    }
    for counter in 2..1000 {
        let candidate = format!("{UNTITLED} {counter}");
        if !taken(&candidate) {
            return candidate;
        }
    }
    format!("{UNTITLED} 1000")
}

/// Split `report.pdf` into `("report", ".pdf")`. A leading dot belongs to the
/// stem, so `.bashrc` grows its counter at the end rather than in the middle.
pub(super) fn split_name(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(at) if at > 0 => (&name[..at], &name[at..]),
        _ => (name, ""),
    }
}

/// Whether a location already names something on disk.
pub(crate) fn exists(location: &Location) -> bool {
    location
        .as_path()
        .is_some_and(|path| path.symlink_metadata().is_ok())
}

/// The `GIO` handle for a location, when it is a path the kernel can see.
pub(crate) fn file(location: &Location) -> Option<gio::File> {
    location.as_path().map(gio::File::for_path)
}

/// Run one planned step.
///
/// A step answering a collision by replacing runs with `OVERWRITE`, which is what
/// lets `GIO` do the destroying: replacing a file is a rename or a copy onto an
/// existing name, and both are atomic where the filesystem supports them. A step
/// that did not come from a collision never passes the flag, so nothing this
/// program plans on its own can overwrite anything.
/// Run one step, watching `brake` and reporting into `progress` as bytes land.
/// The callback counts bytes written *for this step*, which for a folder means the
/// whole subtree below it, so a paste can add the number straight onto the bytes
/// the rows before it wrote. A step nobody is measuring passes `None`.
///
/// The callback is also where Pause is caught. A copy of one enormous file spends
/// its whole life inside one `GIO` call, and the progress callback is the only
/// place that call lets us stop; it runs on the copying thread and may take as
/// long as it likes, because the only thing waiting for it is the copy.
fn run(
    step: &Step,
    transfer: Transfer,
    brake: &Brake,
    progress: &mut dyn FnMut(u64, &str, bool),
) -> Result<(), String> {
    let from = file(&step.from).ok_or("not a file on disk")?;
    let to = file(&step.to).ok_or("not a file on disk")?;
    let flags = if step.replace {
        COPY_FLAGS | gio::FileCopyFlags::OVERWRITE
    } else {
        COPY_FLAGS
    };
    let label = step.label();
    let mut told = |on: u64, name: &str, child_finished: bool| {
        brake.wait();
        progress(on, name, child_finished);
    };
    let result = if transfer == Transfer::Move {
        // `g_file_move` renames where it can and falls back to copy-then-delete
        // where it cannot, across filesystems and for directories included. The
        // fallback reports a file at a time, restarting its count for each one,
        // which only means anything for a step that is one file: a folder moved
        // across filesystems is measured by its rows, like the rename it could
        // have had.
        let one_file = !is_directory(&from, brake);
        let mut told_move: &mut dyn FnMut(i64, i64) =
            &mut |current: i64, _of: i64| told(u64::try_from(current).unwrap_or(0), &label, false);
        from.move_(
            &to,
            flags,
            Some(brake.gio()),
            if one_file { Some(&mut told_move) } else { None },
        )
        // A rename has nothing to report and finishes at once; the bar is told so
        // in words by the caller, which counts the row as done.
    } else if is_directory(&from, brake) {
        copy_tree(&from, &to, step.replace, brake, &mut told)
    } else {
        copy_file(
            &from,
            &to,
            flags,
            brake,
            Some(&mut |current: i64, _of: i64| {
                told(u64::try_from(current).unwrap_or(0), &label, false);
            }),
        )
    };
    result.map_err(|error| error.to_string())
}

pub(crate) fn is_directory(file: &gio::File, brake: &Brake) -> bool {
    file.query_file_type(
        gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
        Some(brake.gio()),
    ) == gio::FileType::Directory
}

/// Copy one file and then its metadata.
///
/// Two calls, and the second is allowed to fail: a copy that lost its timestamps
/// is still the copy that was asked for, and reporting it as a failure would
/// invite the user to try again and end up with two files.
pub(super) fn copy_file(
    from: &gio::File,
    to: &gio::File,
    flags: gio::FileCopyFlags,
    brake: &Brake,
    progress: Option<&mut dyn FnMut(i64, i64)>,
) -> Result<(), glib::Error> {
    from.copy(to, flags, Some(brake.gio()), progress)?;
    from.copy_attributes(to, META_FLAGS, Some(brake.gio())).ok();
    Ok(())
}

/// Copy a directory, its contents, and the metadata of everything in between.
///
/// `g_file_copy` refuses a directory, so the recursion is ours. The depth is
/// bounded by the worker's stack: a frame here is a handful of locals, so a 256
/// KiB stack lasts a few thousand levels, and no filesystem the reader can list
/// comes close.
///
/// `merge` says that a target which already exists is not a failure but the point:
/// replacing a folder means writing into the folder that is already there, so an
/// existing directory is walked into rather than complained about, and the files
/// inside it are overwritten one at a time. Without that, replacing a folder would
/// fail on its own name and leave the old contents mixed with the new.
///
/// `emit` counts the bytes this call has written, over the whole subtree, after
/// every file. One counter for the whole tree rather than one per file is what
/// makes a folder of ten thousand small files a bar that moves instead of one that
/// jumps; a caller that is not measuring passes `&mut |_| {}`. The callback is also
/// where a pause is caught, once per child, and where a cancel is noticed.
pub(super) fn copy_tree(
    from: &gio::File,
    to: &gio::File,
    merge: bool,
    brake: &Brake,
    emit: &mut dyn FnMut(u64, &str, bool),
) -> Result<(), glib::Error> {
    match to.make_directory(Some(brake.gio())) {
        Ok(()) => {}
        // Replacing a folder means merging into what is there, so the only error
        // worth passing on is one that is not "it already exists".
        Err(error) if merge && error.matches(gio::IOErrorEnum::Exists) => {}
        Err(error) => return Err(error),
    }
    from.copy_attributes(to, META_FLAGS, Some(brake.gio())).ok();
    let flags = if merge {
        COPY_FLAGS | gio::FileCopyFlags::OVERWRITE
    } else {
        COPY_FLAGS
    };
    let mut written = 0_u64;
    for child in children_of(from, brake)? {
        brake.wait();
        if brake.pulled() {
            return Err(glib::Error::new(
                gio::IOErrorEnum::Failed,
                super::window::mark("Operation cancelled"),
            ));
        }
        let source = from.child(&child.name);
        let target = to.child(&child.name);
        let base = written;
        let name = child.name.to_string_lossy();
        if child.dir {
            let mut below = 0_u64;
            copy_tree(
                &source,
                &target,
                merge,
                brake,
                &mut |on: u64, name, finished| {
                    below = on;
                    emit(base.saturating_add(on), name, finished);
                },
            )?;
            written = base.saturating_add(below);
        } else {
            let mut of_this = 0_u64;
            copy_file(
                &source,
                &target,
                flags,
                brake,
                Some(&mut |current: i64, _of: i64| {
                    of_this = u64::try_from(current).unwrap_or(0);
                    emit(base.saturating_add(of_this), &name, false);
                }),
            )?;
            // A file with nothing to report — empty, or a copy that never called
            // back — still occupies the size the enumeration gave it, and a bar
            // that ignored those rows would finish short.
            written = base.saturating_add(of_this.max(child.bytes));
        }
        emit(written, &name, true);
    }
    Ok(())
}

/// One child of a directory being walked, with what the walk needs to know about
/// it: whether to recurse, and how much to expect to write.
struct Child {
    name: PathBuf,
    dir: bool,
    /// Bytes for a file; zero for a folder, whose size is the point of a scan.
    bytes: u64,
}

/// The children of one directory, with their kinds and sizes.
///
/// Collected up front rather than while recursing: the enumerator holds the
/// directory open, and removing a folder whose read handle is still on it is the
/// kind of thing that works on one filesystem and not on another. The size comes
/// out of the same enumeration, which is one `stat` per row that a measuring copy
/// would otherwise have to repeat in order to say how far along it was.
fn children_of(dir: &gio::File, brake: &Brake) -> Result<Vec<Child>, glib::Error> {
    let mut out = Vec::new();
    let enumerator = dir.enumerate_children(
        ENUMERATE,
        gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
        Some(brake.gio()),
    )?;
    while let Some(info) = enumerator.next_file(Some(brake.gio()))? {
        out.push(Child {
            name: info.name(),
            dir: info.file_type() == gio::FileType::Directory,
            bytes: u64::try_from(info.size()).unwrap_or(0),
        });
    }
    Ok(out)
}

/// The names of one directory's children.
fn child_names(dir: &gio::File, brake: &Brake) -> Result<Vec<PathBuf>, glib::Error> {
    Ok(children_of(dir, brake)?
        .into_iter()
        .map(|child| child.name)
        .collect())
}

/// Remove a row and, when it is a folder, everything inside it.
pub(crate) fn remove_all(file: &gio::File, brake: &Brake) -> Result<(), glib::Error> {
    if is_directory(file, brake) {
        for name in child_names(file, brake)? {
            remove_all(&file.child(&name), brake)?;
        }
    }
    file.delete(Some(brake.gio()))
}

/// Move a row to trash. Failure must never imply permission to delete it.
fn discard_one(file: &gio::File, brake: &Brake) -> Result<Gone, String> {
    file.trash(Some(brake.gio()))
        .map(|()| Gone::Trashed)
        .map_err(|error| {
            crate::tr("Could not move to Trash; the item was left in place: {error}")
                .replace("{error}", &error.to_string())
        })
}

/// Hand work to a worker and report its outcome through the queue.
///
/// The fallback for a thread that could not start is the point of taking the
/// queue here rather than in the closure: nothing was done, and a window that
/// heard nothing back would go on showing rows that are still there.
pub(crate) fn spawn(handle: &Handle, work: impl FnOnce() -> Outcome + Send + 'static) {
    let worker = handle.clone();
    let spawned = thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(move || worker.send(Event::Operation { outcome: work() }));
    if spawned.is_err() {
        handle.send(Event::Operation {
            outcome: Outcome::failed("cannot start a worker for this operation."),
        });
    }
}

/// Register with the shared hub before spawning, so even a short job has
/// ordered start, progress and completion events. The hub outlives the window.
pub(crate) fn spawn_transfer(
    handle: &Handle,
    jobs: &Jobs,
    watch: transfer::Watch,
    total: Option<u64>,
    unit: Unit,
    work: impl FnOnce(&Brake, &mut Reporter) -> Outcome + Send + 'static,
) {
    let kind = watch.kind;
    let detail = watch.detail.clone();

    let (id, brake) = jobs.begin(kind, &detail, total, unit);
    jobs.add_brake(id, &brake);
    let hub = transfer::began(transfer::Began {
        id: id.raw(),
        watch,
        brake: brake.clone(),
        total,
        unit,
    });
    // A closed window no longer drains its queue. Keep a single progress
    // stream in the hub and send only the final listing refresh to the window.
    let mut reporter = Reporter::new(hub.as_ref().unwrap_or(handle), id);
    let failure = hub.clone();
    let worker = handle.clone();
    let spawned = thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(move || {
            let mut outcome = work(&brake, &mut reporter);
            reporter.flush();
            if let Some(hub) = hub {
                let status = if brake.pulled() {
                    transfer::ResultState::Cancelled
                } else if outcome.ok {
                    transfer::ResultState::Completed
                } else if !outcome.changed.is_empty() {
                    transfer::ResultState::Partial
                } else {
                    transfer::ResultState::Failed
                };
                hub.send(Event::Ended {
                    id: id.raw(),
                    status,
                    message: outcome.message.clone(),
                    undo: outcome.undo.take(),
                });
            }
            worker.send(Event::JobFinished { id, outcome });
        });
    if spawned.is_err() {
        let outcome = Outcome::failed(super::window::mark(
            "Cannot start a worker for this operation.",
        ));
        if let Some(hub) = failure {
            hub.send(Event::Ended {
                id: id.raw(),
                status: transfer::ResultState::Failed,
                message: outcome.message.clone(),
                undo: None,
            });
        }
        handle.send(Event::JobFinished { id, outcome });
    }
}

pub(crate) fn spawn_job(
    handle: &Handle,
    jobs: &Jobs,
    kind: Kind,
    detail: &str,
    total: Option<u64>,
    unit: Unit,
    work: impl FnOnce(&Brake, &mut Reporter) -> Outcome + Send + 'static,
) {
    let (id, brake) = jobs.begin(kind, detail, total, unit);
    jobs.add_brake(id, &brake);
    let worker = handle.clone();
    let mut reporter = Reporter::new(handle, id);
    let spawned = thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(move || {
            let outcome = work(&brake, &mut reporter);
            worker.send(Event::JobFinished { id, outcome });
        });
    if spawned.is_err() {
        handle.send(Event::JobFinished {
            id,
            outcome: Outcome::failed("cannot start a worker for this operation."),
        });
    }
}

/// Move `entries` to the trash, or remove them for good when `permanent`.
///
/// A job rather than a plain worker: throwing forty rows at the trash is a
/// second or two of disk work on a slow filesystem, and the rows go away one at
/// a time, so the transfer list can count them out and the Cancel button can leave the
/// rest where they are.
pub fn discard(handle: &Handle, jobs: &Jobs, entries: &[Entry], permanent: bool) {
    let picked = entries.to_vec();
    let kind = if permanent { Kind::Delete } else { Kind::Trash };
    let total = u64::try_from(picked.len()).ok();
    spawn_transfer(
        handle,
        jobs,
        transfer::Watch::bare(kind, &count(picked.len()), jobs),
        total,
        Unit::Rows,
        move |brake, reporter| {
            let trash_items = if permanent
                && picked
                    .iter()
                    .any(|entry| super::trash::is_stored(&entry.location))
            {
                super::trash::items(brake.vfs())
            } else {
                Vec::new()
            };
            let mut trashed = 0_usize;
            let mut deleted = 0_usize;
            let mut failures: Vec<String> = Vec::new();
            let mut changed: Vec<Location> = Vec::new();
            let mut gone: Vec<Location> = Vec::new();
            let mut homes: Vec<Location> = Vec::new();
            let mut stopped = false;
            for (index, entry) in picked.iter().enumerate() {
                if brake.pulled() {
                    stopped = true;
                    break;
                }
                let Some(target) = file(&entry.location) else {
                    failures.push(
                        crate::tr("{name}: not a file on disk.").replace("{name}", &entry.name),
                    );
                    continue;
                };
                // A row that is already in the bin is deleted as a pair, and the
                // pair comes apart in the order that cannot lie: the `trashinfo`
                // first, then the bytes. A sidecar left behind by a delete that
                // worked and a removal that did not is worse than either half on its
                // own — the next row trashed under that stored name is read with this
                // one's original path and deletion date, so the bin starts showing a
                // file the user never put there. A sidecar that will not move stops
                // the delete instead of following it, and a delete that then fails
                // puts the sidecar back where it was found.
                let sidecar = if permanent {
                    match trash_items
                        .iter()
                        .find(|item| item.stored == entry.location)
                    {
                        Some(item) => match take_sidecar(&item.info) {
                            Ok(body) => Some((item.info.clone(), body)),
                            Err(error) => {
                                failures.push(format!("{}: {error}", entry.name));
                                continue;
                            }
                        },
                        None => None,
                    }
                } else {
                    None
                };
                let removed = if permanent {
                    remove_all(&target, brake)
                        .map(|()| Gone::Deleted)
                        .map_err(|error| error.to_string())
                } else {
                    discard_one(&target, brake)
                };
                match removed {
                    Ok(Gone::Trashed) => {
                        trashed += 1;
                        homes.push(entry.location.clone());
                    }
                    Ok(Gone::Deleted) => {
                        deleted += 1;
                        // The rows that went to the trash are left out of this
                        // list on purpose: a trashed row comes back under undo,
                        // and a star list that forgets a row the user can still
                        // restore loses a place they meant to keep.
                        gone.push(entry.location.clone());
                    }
                    Err(message) => {
                        put_back(&sidecar);
                        failures.push(format!("{}: {message}", entry.name));
                        continue;
                    }
                }
                // Only a row that actually left counts as a change. A refusal costs
                // nothing, and re-reading a folder to discover it is unchanged is a
                // directory walk spent on confirming that nothing happened.
                if let Some(parent) = entry.location.parent()
                    && !changed.contains(&parent)
                {
                    changed.push(parent);
                }
                let done = u64::try_from(index + 1).unwrap_or(u64::MAX);
                reporter.update(&entry.name, done, total, Unit::Rows);
            }
            let mut parts = Vec::new();
            if stopped {
                parts.push(crate::tr("{verb} stopped").replace("{verb}", &kind.gerund()));
            }
            if trashed > 0 {
                parts.push(crate::tr("{rows} moved to trash").replace("{rows}", &count(trashed)));
            }
            if deleted > 0 {
                parts.push(crate::tr("{rows} deleted").replace("{rows}", &count(deleted)));
            }
            let mut outcome = if parts.is_empty() {
                Outcome::failed(String::new())
            } else {
                Outcome::done(String::new())
            };
            outcome.ok = failures.is_empty();
            outcome.message = report(&parts, &failures);
            outcome.changed = changed;
            outcome.removed = gone;
            outcome.undo = (!homes.is_empty()).then(|| Record {
                effect: Effect::Trashed(where_trashed(&homes)),
                replaced: Vec::new(),
                stash: None,
            });
            outcome
        },
    );
}

/// Read a `.trashinfo` and take it out of `info/`, keeping what it said so an
/// operation that fails afterwards can put it back.
///
/// A row whose sidecar cannot be read is still a row worth deleting, so the bytes
/// of the record are optional; a sidecar that cannot be *removed* is the failure
/// this returns, because deleting the row around it is what leaves an orphan.
fn take_sidecar(info: &Path) -> std::io::Result<Option<Vec<u8>>> {
    let body = std::fs::read(info).ok();
    match std::fs::remove_file(info) {
        Ok(()) => Ok(body),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Put a sidecar back in `info/` because the bytes it describes are still there.
fn put_back(sidecar: &Option<(PathBuf, Option<Vec<u8>>)>) {
    if let Some((info, Some(body))) = sidecar {
        let _ = std::fs::write(info, body);
    }
}

/// Match rows that went to the trash against the entries holding their bytes.
///
/// One read of the trash's `info/` for the whole batch, which is why this happens
/// here rather than per row when undo runs: the trash is smallest and freshest
/// now, and a batch of forty rows costs one directory read rather than forty.
///
/// A row whose entry is not found keeps its home and loses its entry, which is how
/// a row trashed onto a filesystem with no trash directory this program can see is
/// reported: undo names it and says it is not in the trash, rather than pretending
/// it was never thrown away.
fn where_trashed(homes: &[Location]) -> Vec<Trashed> {
    let mut roots: Vec<std::path::PathBuf> = Vec::new();
    for home in homes {
        if let Some(path) = home.as_path() {
            for root in undo::roots(path) {
                if !roots.contains(&root) {
                    roots.push(root);
                }
            }
        }
    }
    let found = undo::index(&roots);
    homes
        .iter()
        .map(|home| Trashed {
            home: home.clone(),
            entry: home.as_path().and_then(|path| found.get(path)).cloned(),
        })
        .collect()
}

/// Run a planned paste. `transfer` comes from the clipboard the plan came from.
///
/// The paste is a job, and what it counts depends on what the listing already
/// knew. A plan of plain files has a size for every row, so the whole is a byte
/// total and the bar measures; one row that is a folder makes the total
/// unknowable without walking it first, and walking a tree to promise a
/// percentage the user may cancel is a worse trade than a bar that counts rows.
pub fn paste(handle: &Handle, jobs: &Jobs, plan: Plan, transfer: Transfer) {
    // Resolving here rather than running an unanswered plan is what keeps the
    // two callers of this function honest: a window that asked has nothing left
    // to resolve and passes straight through, and a caller with no way to ask
    // gets the rename fallback rather than an overwrite it never promised.
    let Plan {
        mut steps,
        skipped,
        conflicts: _,
    } = resolve(plan, |_| Choose::Rename);
    if steps.is_empty() {
        let message = if skipped.is_empty() {
            crate::tr("Nothing to paste.")
        } else {
            skipped.join("; ")
        };
        handle.send(Event::Operation {
            outcome: Outcome::failed(message),
        });
        return;
    }
    // The worker can switch from rows to bytes once it finishes counting folders.
    let bytes = steps
        .iter()
        .try_fold(0_u64, |n, step| n.checked_add(step.bytes?));
    let rows = u64::try_from(steps.len()).ok();
    let (total, unit) = match bytes {
        Some(sum) if sum > 0 => (Some(sum), Unit::Bytes),
        _ => (rows, Unit::Rows),
    };
    let kind = match transfer {
        Transfer::Copy => Kind::Copy,
        Transfer::Move => Kind::Move,
    };
    // The two folders the dialog's title names. Every step of one plan is written to
    // one folder, and a paste that selected rows out of two folders says so in the
    // count rather than in the source, which would name only one of them.
    let folder = |location: &Location| {
        location
            .parent()
            .map(|folder| folder.display())
            .unwrap_or_default()
    };
    let source = steps
        .first()
        .and_then(|step| step.from.parent())
        .filter(|dir| {
            steps
                .iter()
                .all(|step| step.from.parent().as_ref() == Some(dir))
        });
    let watch = transfer::Watch {
        source: source.as_ref().map(ToString::to_string),
        destination: steps
            .first()
            .and_then(|step| step.to.parent())
            .map(|loc| loc.to_string()),
        kind,
        detail: count(steps.len()),
        from: source.map_or_else(
            || super::window::mark("Multiple folders").into(),
            |s| s.display(),
        ),
        to: steps
            .first()
            .map(|step| folder(&step.to))
            .unwrap_or_default(),
        keep: jobs.liveness(),
    };
    spawn_transfer(handle, jobs, watch, total, unit, move |brake, reporter| {
        paste_all(&mut steps, transfer, kind, &skipped, brake, reporter)
    });
}

/// How much a paste will write, counted before it writes it, or `None` when the
/// count could not be finished.
///
/// A listing carries a size for every file and nothing for a folder, so the rows
/// that need counting are the folders, and the walk that counts them is
/// [`ufm_vfs::du`]'s. It runs here, on the worker, while the job reports itself as
/// preparing, and it stops at [`du::SCAN_BUDGET`] or at the first row the walk
/// could not finish: a paste that cannot know its own total says so by counting
/// rows, which is the honest answer, rather than by quoting a number the rest of
/// the walk is about to overtake.
///
/// Cancel and Pause are honoured inside the walk, so a user who presses either
/// during "Preparing" is not made to wait for a tree to be finished counting.
fn measure(
    steps: &mut [Step],
    brake: &Brake,
    reporter: &mut Reporter,
    rows_total: u64,
    nested: &mut u64,
) -> Option<u64> {
    if steps.iter().all(|step| step.bytes.is_some()) {
        return steps
            .iter()
            .try_fold(0_u64, |n, step| n.checked_add(step.bytes?));
    }
    let deadline = Instant::now() + du::SCAN_BUDGET;
    let mut whole = 0_u64;
    let mut counted = 0_u64;
    for step in steps.iter_mut() {
        brake.wait();
        if brake.pulled() {
            return None;
        }
        if let Some(bytes) = step.bytes {
            whole = whole.saturating_add(bytes);
            counted += 1;
            continue;
        }
        // A row that is not a local path — a container member — has no cheap answer
        // for "how big is this", so the whole scan is abandoned rather than guessed
        // at, and the job falls back to a bar with no fraction.
        let path = step.from.as_path()?;
        let detail = format!("Preparing {}", step.label());
        let tally = du::total_until(path, brake.vfs(), Some(deadline), |so_far| {
            brake.wait();
            reporter.measured(
                &detail,
                whole.saturating_add(so_far.bytes),
                None,
                Unit::Bytes,
                (counted, rows_total),
                true,
            );
        });
        if tally.partial || tally.unreadable > 0 {
            return None;
        }
        counted += 1;
        if path.is_dir() {
            *nested = nested.saturating_add(tally.items());
        }
        step.bytes = Some(tally.bytes);
        whole = whole.saturating_add(tally.bytes);
    }
    Some(whole)
}

fn replace_file(
    step: &Step,
    transfer: Transfer,
    brake: &Brake,
    progress: &mut dyn FnMut(u64, &str, bool),
) -> Result<(), String> {
    let path = step
        .to
        .as_path()
        .ok_or(super::window::mark("Missing destination"))?;
    let parent = path
        .parent()
        .ok_or(super::window::mark("Missing destination directory"))?;
    let temp = tempfile::Builder::new()
        .prefix(".ufm-")
        .tempdir_in(parent)
        .map_err(|e| e.to_string())?;
    let staged = Step::new(step.from.clone(), Location::file(temp.path().join("data")));
    run(&staged, transfer, brake, progress)?;
    let source = file(&staged.to).ok_or(super::window::mark("Missing temporary file"))?;
    if let Err(error) = source.move_(
        &gio::File::for_path(path),
        gio::FileCopyFlags::NONE,
        NO_CANCEL,
        None,
    ) {
        if transfer == Transfer::Move
            && source
                .move_(
                    &file(&step.from).unwrap(),
                    gio::FileCopyFlags::NONE,
                    NO_CANCEL,
                    None,
                )
                .is_err()
        {
            return Err(crate::tr("{error}. Moved file saved in {place}")
                .replace("{error}", &error.to_string())
                .replace("{place}", &temp.keep().display().to_string()));
        }
        return Err(error.to_string());
    }
    Ok(())
}

/// Walk a resolved plan, reporting each row as it lands. Split out of [`paste`]
/// so the worker's bookkeeping can be read on its own.
fn paste_all(
    steps: &mut [Step],
    transfer: Transfer,
    kind: Kind,
    skipped: &[String],
    brake: &Brake,
    reporter: &mut Reporter,
) -> Outcome {
    let mut outcome = Outcome::done(String::new());
    let mut done = 0_usize;
    // Bytes written by the rows already finished, which is where the current
    // row's own count gets added. Only meaningful for a byte job.
    let mut written = 0_u64;
    let mut failures: Vec<String> = Vec::new();
    let mut stopped = false;
    let mut stash = Stash::default();
    // Where each row that landed belongs and stands, for a move; the rows a copy
    // made, which undo takes away rather than moving. One paste is one transfer,
    // so only one of these ever fills.
    let mut landed: Vec<(Location, Location)> = Vec::new();
    let mut made: Vec<Location> = Vec::new();
    // What the job measures itself in, settled once: bytes when every folder was
    // counted inside the budget, rows when one was not. A bar that changed units
    // halfway through would read as a job that had lost weight.
    let rows_total = u64::try_from(steps.len()).unwrap_or(u64::MAX);
    let mut nested = 0;
    let (unit, total) = match measure(steps, brake, reporter, rows_total, &mut nested) {
        Some(bytes) if bytes > 0 => (Unit::Bytes, Some(bytes)),
        _ => (Unit::Rows, Some(rows_total)),
    };
    let count_children = transfer == Transfer::Copy && unit == Unit::Bytes;
    let item_total = if count_children {
        rows_total.saturating_add(nested)
    } else {
        rows_total
    };
    let mut children_done = 0_u64;
    for step in steps {
        brake.wait();
        if brake.pulled() {
            stopped = true;
            break;
        }
        if step.from == step.to {
            failures.push(
                crate::tr("{name}: source and destination are the same")
                    .replace("{name}", &step.label()),
            );
            continue;
        }
        // Only a step the user answered by replacing can destroy anything, and
        // the bytes it destroys are the only ones nothing can invent again later.
        let displaced = if step.replace {
            stash.keep(step, brake)
        } else {
            Displaced::Nothing
        };
        let base = written;
        let rows = (u64::try_from(done).unwrap_or(u64::MAX), rows_total);
        let mut told = |on: u64, name: &str, child_finished: bool| {
            let at = if unit == Unit::Bytes {
                base.saturating_add(on)
            } else {
                rows.0
            };
            if count_children && child_finished {
                children_done = children_done.saturating_add(1);
            }
            reporter.measured(
                name,
                at,
                total,
                unit,
                (rows.0.saturating_add(children_done), item_total),
                false,
            );
        };
        told(0, &step.label(), false);
        // A cancelled direct write can leave a partial file in the original's
        // place. Stage replacements privately and publish only a finished file.
        let result = if displaced == Displaced::File {
            if stash.holds(&step.to) {
                replace_file(step, transfer, brake, &mut told)
            } else {
                Err(super::window::mark("Could not safely back up the existing file").into())
            }
        } else {
            run(step, transfer, brake, &mut told)
        };
        if let Err(message) = result {
            if displaced == Displaced::File {
                stash.return_it(&step.to);
            }
            if brake.pulled() {
                stopped = true;
                break;
            }
            failures.push(format!("{}: {message}", step.label()));
            continue;
        }
        done += 1;
        written = written.saturating_add(step.bytes.unwrap_or(0));
        // A copy that merged into a folder that was already there cannot have its
        // target deleted again: the folder outlives the copy, and the rows inside
        // it that this paste never wrote belong to whoever put them there.
        let keepable = transfer == Transfer::Move || displaced != Displaced::Folder;
        if keepable {
            match transfer {
                // The row stands at `to` now and belongs at `from` again.
                Transfer::Move => landed.push((step.from.clone(), step.to.clone())),
                // A copy left the source where it was, so there is nothing to
                // move back — only the copy itself, which undo removes.
                Transfer::Copy => made.push(step.to.clone()),
            }
        }
        if let Some(parent) = step.to.parent() {
            outcome.note(&parent);
        }
        // A move empties the folder the row came from as well as filling the
        // one it went to, and a column showing the source has to know.
        if transfer == Transfer::Move
            && let Some(parent) = step.from.parent()
        {
            outcome.note(&parent);
        }
        let where_about = match unit {
            Unit::Bytes => written,
            Unit::Rows => u64::try_from(done).unwrap_or(u64::MAX),
        };
        reporter.measured(
            &step.label(),
            where_about,
            total,
            unit,
            ((done as u64).saturating_add(children_done), item_total),
            false,
        );
    }
    let mut parts = Vec::new();
    if stopped {
        parts.push(crate::tr("{verb} stopped").replace("{verb}", &kind.gerund()));
    }
    if done > 0 {
        parts.push(format!("{} {}", crate::tr(transfer.past()), count(done)));
    }
    outcome.ok = failures.is_empty();
    outcome.message = report(&parts, &failures);
    let (replaced, lost, store) = stash.into_parts();
    let effect = match transfer {
        Transfer::Move => Effect::Moved(landed),
        Transfer::Copy => Effect::Created(made),
    };
    let undoable = !replaced.is_empty()
        || matches!(&effect, Effect::Moved(pairs) if !pairs.is_empty())
        || matches!(&effect, Effect::Created(rows) if !rows.is_empty());
    outcome.undo = undoable.then_some(Record {
        effect,
        replaced,
        stash: store,
    });
    // What a replacement gave up on belongs to this banner rather than to a later
    // undo: the operation is the moment the bytes were destroyed, and a record
    // that never gets spent would take the news with it.
    let mut notes = skipped.to_vec();
    notes.extend(lost);
    outcome.with_skipped(&notes)
}

/// Work out what renaming `entry` to `name` means, without touching the disk
/// beyond the one existence check that a refusal needs. Pure enough to test, and
/// it is what keeps the worker from discovering a bad name after the dialog has
/// already been dismissed.
#[must_use]
pub fn plan_rename(entry: &Entry, name: &str) -> RenamePlan {
    let refused = |reason: String| RenamePlan::Refused(format!("{}: {reason}", entry.name));
    let Some(folder) = entry.location.parent() else {
        return refused("nowhere to rename it.".to_string());
    };
    let Ok(to) = folder.join(name) else {
        return RenamePlan::Refused(
            crate::tr("{name}: cannot be used as a name.").replace("{name}", &name),
        );
    };
    if to == entry.location {
        return RenamePlan::Unchanged;
    }
    if exists(&to) {
        return refused(crate::tr("a file named {name} already exists.").replace("{name}", &name));
    }
    RenamePlan::Go {
        from: entry.location.clone(),
        to,
        folder,
        label: entry.name.clone(),
    }
}

/// Rename one row to `name`, in place.
pub fn rename(handle: &Handle, entry: &Entry, name: &str) {
    let (from, to, folder, label) = match plan_rename(entry, name) {
        RenamePlan::Go {
            from,
            to,
            folder,
            label,
        } => (from, to, folder, label),
        RenamePlan::Unchanged => {
            handle.send(Event::Operation {
                outcome: Outcome::done(String::new()),
            });
            return;
        }
        RenamePlan::Refused(message) => {
            handle.send(Event::Operation {
                outcome: Outcome::failed(message),
            });
            return;
        }
    };
    spawn(handle, move || match (file(&from), file(&to)) {
        (Some(source), Some(target)) => {
            // Within one directory `g_file_move` is a `rename(2)`, which is all a
            // rename inside a real folder can be.
            let result = source.move_(&target, gio::FileCopyFlags::NONE, NO_CANCEL, None);
            match result {
                Ok(()) => {
                    let mut renamed = Outcome::done(String::new());
                    renamed.note(&folder);
                    // The name it had before is the whole record: a rename cannot
                    // replace anything, because a taken name is refused earlier.
                    renamed.undo = Some(Record::moved(&from, &to));
                    renamed
                }
                Err(error) => Outcome::failed(format!("{label}: {error}")),
            }
        }
        _ => Outcome::failed(crate::tr("{label}: not a file on disk.").replace("{label}", &label)),
    });
}

/// Create a folder called `name` inside `folder`, growing a counter when that
/// name is already used.
pub fn create_folder(handle: &Handle, folder: &Location, name: &str) {
    let Ok(base) = folder.join(name) else {
        handle.send(Event::Operation {
            outcome: Outcome::failed(
                crate::tr("{name}: cannot be used as a name.").replace("{name}", &name),
            ),
        });
        return;
    };
    let to = accept(&base, exists);
    let label = to.file_name().unwrap_or(name).to_string();
    let place = folder.clone();
    spawn(handle, move || match file(&to) {
        None => {
            Outcome::failed(crate::tr("{label}: not a folder on disk.").replace("{label}", &label))
        }
        Some(target) => match target.make_directory(NO_CANCEL) {
            Ok(()) => {
                let mut created = Outcome::done(format!("Created {label}."));
                created.note(&place);
                // Putting a folder back means removing it, which is why the record
                // names the folder itself rather than the folder holding it.
                created.undo = Some(Record::created(to.clone()));
                created
            }
            Err(error) => Outcome::failed(format!("{label}: {error}")),
        },
    });
}

/// Ask for a new folder inside `folder`, then create it. `parent` is the window
/// the prompt belongs to; it is kept for the session the way [`super::connect`]
/// keeps its dialog, so closing the main window closes the prompt too.
pub fn ask_new_folder(parent: &gtk::ApplicationWindow, handle: &Handle, folder: &Location) {
    let name = folder_name(|candidate| {
        folder
            .join(candidate)
            .is_ok_and(|location| exists(&location))
    });
    let worker = handle.clone();
    let place = folder.clone();
    ask(
        parent,
        "New Folder",
        super::window::mark("Folder name:"),
        &name,
        "_Create",
        None,
        move |typed| create_folder(&worker, &place, &typed),
    );
}

/// Ask for a new name for `entry`, then rename it.
pub fn ask_rename(parent: &gtk::ApplicationWindow, handle: &Handle, entry: &Entry) {
    let worker = handle.clone();
    let picked = entry.clone();
    let (stem, _) = split_name(&entry.name);
    // Select the stem, so typing replaces the part that identifies the file and
    // leaves the extension alone — the reason a rename is usually two keystrokes.
    let end = i32::try_from(stem.chars().count()).unwrap_or(i32::MAX);
    ask(
        parent,
        "Rename",
        super::window::mark("New name:"),
        &entry.name,
        "_Rename",
        Some((0, end)),
        move |typed| rename(&worker, &picked, &typed),
    );
}

/// Ask for the name a sidebar bookmark should show.
///
/// No [`Handle`], unlike every other prompt here: a bookmark's name is a line in a
/// config file the window already holds in memory, so there is no worker to hand
/// the answer to and `on_ok` runs on the main thread the moment the button is
/// pressed. The whole name is selected rather than just a stem, because a bookmark's
/// name is usually a word the user chose and the point of editing it is to replace
/// all of it.
pub fn ask_bookmark_label(
    parent: &gtk::ApplicationWindow,
    current: &str,
    on_ok: impl FnOnce(String) + 'static,
) {
    let end = i32::try_from(current.chars().count()).unwrap_or(i32::MAX);
    ask(
        parent,
        "Rename Bookmark",
        super::window::mark("Name for the shortcut:"),
        current,
        "_Rename",
        Some((0, end)),
        on_ok,
    );
}

/// A modal prompt for one line of text, in the shape [`super::connect`] uses: an
/// `adw::Dialog` with one `adw::EntryRow`, because `GTK4` has no entry dialog of
/// its own and libadwaita's dialog is the one that already knows about Escape,
/// transient-for, and where its buttons go.
///
/// Built before it is presented, and presented over `parent`: that is what makes
/// it transient, and an `AdwDialog` goes away with the window it was presented
/// over, which is what stops a prompt left open from keeping the session alive
/// after the last folder window closes.
///
/// `select` is the region to highlight, in characters.
fn ask(
    parent: &gtk::ApplicationWindow,
    title: &str,
    hint: &str,
    initial: &str,
    ok_label: &str,
    select: Option<(i32, i32)>,
    on_ok: impl FnOnce(String) + 'static,
) {
    ask_checked(
        parent,
        title,
        hint,
        initial,
        ok_label,
        select,
        |_| None,
        on_ok,
    );
}

/// [`ask`], with a check on what was typed.
///
/// `validate` runs on every edit and again before the name is handed over; when
/// it answers with a message, the message is shown under the field and the name
/// is not accepted. The apply button beside the field is insensitive while that
/// is the state of things, so the prompt cannot be confirmed into an invalid
/// name — but the message still has to be spelled out, since a greyed button
/// explains nothing on its own.
#[allow(clippy::too_many_arguments)]
pub(super) fn ask_checked(
    parent: &gtk::ApplicationWindow,
    title: &str,
    hint: &str,
    initial: &str,
    ok_label: &str,
    select: Option<(i32, i32)>,
    validate: impl Fn(&str) -> Option<String> + 'static,
    on_ok: impl FnOnce(String) + 'static,
) {
    let dialog = compose_checked(
        title, hint, initial, ok_label, select, None, validate, on_ok,
    );
    dialog.present(Some(parent));
}

/// [`ask_checked`], with one more row under the field.
///
/// The compress prompt uses it for the archive format: choosing the format in
/// the menu and then finding the name is wrong means reopening the menu, when
/// the dialog that asks for the name is the place the whole decision is made.
/// `validate` runs after the row has moved, so it can reject a choice as well
/// as a name.
#[allow(clippy::too_many_arguments)]
pub(super) fn ask_checked_with_row(
    parent: &gtk::ApplicationWindow,
    title: &str,
    hint: &str,
    initial: &str,
    ok_label: &str,
    select: Option<(i32, i32)>,
    row: &impl IsA<gtk::Widget>,
    validate: impl Fn(&str) -> Option<String> + 'static,
    on_ok: impl FnOnce(String) + 'static,
) {
    let dialog = compose_checked(
        title,
        hint,
        initial,
        ok_label,
        select,
        Some(row.as_ref()),
        validate,
        on_ok,
    );
    dialog.present(Some(parent));
}

/// Build a prompt without showing it, so the widget tests can look inside one
/// without an application to present it against.
#[cfg(test)]
fn compose(
    title: &str,
    hint: &str,
    initial: &str,
    ok_label: &str,
    select: Option<(i32, i32)>,
    on_ok: impl FnOnce(String) + 'static,
) -> adw::Dialog {
    compose_checked(
        title,
        hint,
        initial,
        ok_label,
        select,
        None,
        |_| None,
        on_ok,
    )
}

#[allow(clippy::too_many_arguments)]
fn compose_checked(
    title: &str,
    hint: &str,
    initial: &str,
    ok_label: &str,
    select: Option<(i32, i32)>,
    extra: Option<&gtk::Widget>,
    validate: impl Fn(&str) -> Option<String> + 'static,
    on_ok: impl FnOnce(String) + 'static,
) -> adw::Dialog {
    // The hint is the field's own title rather than a label above it, so the
    // words that name the field are the words drawn inside it.
    let entry = adw::EntryRow::builder().title(hint).build();
    entry.set_widget_name("ufm-prompt-text");
    entry.set_text(initial);
    entry.set_activates_default(true);
    // The tick beside the field is the same action as the button below, and it
    // is greyed out with it, so a name the check rejects cannot be confirmed by
    // either route.
    entry.set_show_apply_button(true);

    let status = gtk::Label::new(None);
    status.set_widget_name("ufm-prompt-status");
    status.set_wrap(true);
    status.set_lines(2);
    status.set_xalign(0.0);
    status.set_max_width_chars(40);
    status.set_visible(false);

    let group = adw::PreferencesGroup::new();
    group.add(&entry);
    if let Some(extra) = extra {
        group.add(extra);
    }
    group.add(&status);
    let page = adw::PreferencesPage::new();
    page.add(&group);

    let cancel = gtk::Button::with_label(&crate::tr("Cancel"));
    cancel.set_widget_name("ufm-prompt-cancel");
    let ok = gtk::Button::with_mnemonic(&crate::tr(ok_label));
    ok.set_widget_name("ufm-prompt-ok");
    ok.add_css_class("suggested-action");

    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    buttons.set_halign(gtk::Align::End);
    buttons.append(&cancel);
    buttons.append(&ok);

    // The bottom bar replaces the hand-rolled box, separator and margins.
    let view = adw::ToolbarView::new();
    view.set_content(Some(&page));
    view.add_bottom_bar(&buttons);

    let window = adw::Dialog::builder()
        .title(title)
        .content_width(400)
        .child(&view)
        .default_widget(&ok)
        .build();
    window.set_widget_name("ufm-prompt");

    cancel.connect_clicked({
        let window = window.clone();
        move |_| {
            window.close();
        }
    });

    // What the check says, as fast as it can be said: the field goes red, the
    // reason appears under it, and the button stops answering. `shown` keeps the
    // reason out of the way until the user has typed something, so a prompt that
    // opens on an unusable initial name does not open already complaining — the
    // greyed button says that, and the words arrive with the first keystroke.
    let validate = Rc::new(validate);
    let shown = Rc::new(Cell::new(false));
    let check = Rc::new({
        let entry = entry.clone();
        let status = status.clone();
        let ok = ok.clone();
        let validate = Rc::clone(&validate);
        let shown = Rc::clone(&shown);
        move || {
            let text = entry.text().trim().to_string();
            let message = if text.is_empty() {
                Some(crate::tr("A name is needed."))
            } else {
                validate(&text)
            };
            if message.is_some() {
                entry.add_css_class("error");
            } else {
                entry.remove_css_class("error");
            }
            ok.set_sensitive(message.is_none());
            match message {
                Some(message) if shown.get() => {
                    status.set_label(&crate::tr(&message));
                    status.set_visible(true);
                }
                _ => status.set_visible(false),
            }
        }
    });
    let _ = &check;
    check();
    entry.connect_changed({
        let check = Rc::clone(&check);
        let shown = Rc::clone(&shown);
        move |_| {
            shown.set(true);
            check();
        }
    });
    entry.connect_apply({
        let ok = ok.clone();
        move |_| {
            ok.emit_clicked();
        }
    });

    // `Cell` rather than a plain capture: `connect_clicked` needs an `Fn`, and
    // the callback it carries is `FnOnce`. Taking it out is what makes the
    // second half of a double-click on the default button a no-op.
    let once = Cell::new(Some(Box::new(on_ok) as Box<dyn FnOnce(String)>));
    ok.connect_clicked({
        let window = window.clone();
        let entry = entry.clone();
        let status = status.clone();
        move |_| {
            let text = entry.text().trim().to_string();
            if text.is_empty() {
                status.set_label(&crate::tr("A name is needed."));
                status.set_visible(true);
                return;
            }
            if let Some(message) = validate(&text) {
                status.set_label(&message);
                status.set_visible(true);
                return;
            }
            window.close();
            if let Some(callback) = once.take() {
                callback(text);
            }
        }
    });

    entry.grab_focus();
    // After focusing, because focusing an entry selects its whole text and a
    // rename prompt exists to make that one keystroke shorter.
    if let Some((start, end)) = select {
        entry.select_region(start, end);
    }

    window
}

/// `N items`, spelled out for one.
pub(crate) fn count(n: usize) -> String {
    crate::trn("{count} item", "{count} items", n)
}

/// Put what happened in front of what went wrong, for the banner.
pub(crate) fn report(parts: &[String], failures: &[String]) -> String {
    let done = parts.join(", ");
    let failed = failures.join("; ");
    if failed.is_empty() {
        done
    } else if done.is_empty() {
        failed
    } else {
        format!("{done}; {failed}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::mpsc;

    use super::super::job::Queue;
    use super::super::undo::Effect;
    use ufm_core::entry::{EntryFlags, EntryKind};

    /// Names a test pretends are already used.
    struct Taken(Vec<String>);

    impl Taken {
        fn of(names: &[&str]) -> Self {
            Self(names.iter().map(|name| (*name).to_string()).collect())
        }

        fn check(&mut self, candidate: &str) -> bool {
            self.0.iter().any(|name| name == candidate)
        }
    }

    fn entry(root: &std::path::Path, name: &str, kind: EntryKind) -> Entry {
        Entry {
            location: Location::file(root.join(name)),
            name: name.to_string(),
            kind,
            flags: EntryFlags::empty(),
            size: 0,
            allocated: None,
            modified: None,
            accessed: None,
            created: None,
            mode: None,
            uid: None,
            gid: None,
            mime: None,
            child_count: None,
            icon_key: kind.icon_name().to_string(),
        }
    }

    fn file(root: &std::path::Path, name: &str) -> Entry {
        entry(root, name, EntryKind::File)
    }

    fn folder(root: &std::path::Path, name: &str) -> Entry {
        entry(root, name, EntryKind::Directory)
    }

    /// A directory holding `notes.txt` and `deep/inner.txt`.
    fn tree(root: &std::path::Path) {
        fs::create_dir_all(root.join("deep")).expect("a test tree");
        fs::write(root.join("notes.txt"), b"one").expect("a test file");
        fs::write(root.join("deep").join("inner.txt"), b"two").expect("a nested file");
    }

    #[test]
    fn a_free_name_is_used_as_it_stands() {
        let mut taken = Taken::of(&["other.txt"]);
        assert_eq!(
            unique_name("notes.txt", |name| taken.check(name)),
            "notes.txt"
        );
    }

    #[test]
    fn a_taken_name_grows_a_counter_before_the_extension() {
        let mut taken = Taken::of(&["report.pdf", "report (2).pdf"]);
        assert_eq!(
            unique_name("report.pdf", |name| taken.check(name)),
            "report (3).pdf"
        );
    }

    #[test]
    fn a_dotfile_grows_its_counter_at_the_end() {
        let mut taken = Taken::of(&[".bashrc"]);
        assert_eq!(
            unique_name(".bashrc", |name| taken.check(name)),
            ".bashrc (2)"
        );
    }

    #[test]
    fn a_name_without_an_extension_is_still_numbered() {
        let mut taken = Taken::of(&["README"]);
        assert_eq!(
            unique_name("README", |name| taken.check(name)),
            "README (2)"
        );
    }

    #[test]
    fn the_counter_stops_growing_at_a_thousand() {
        let mut taken = Taken::of(&["notes.txt"]);
        taken
            .0
            .extend((2..=1000).map(|n| format!("notes ({n}).txt")));
        assert_eq!(
            unique_name("notes.txt", |name| taken.check(name)),
            "notes (1000).txt"
        );
    }

    #[test]
    fn the_folder_suggestion_is_a_plain_series() {
        let mut empty = Taken::of(&[]);
        assert_eq!(folder_name(|name| empty.check(name)), UNTITLED);
        let mut taken = Taken::of(&[UNTITLED, "Untitled folder 2"]);
        assert_eq!(folder_name(|name| taken.check(name)), "Untitled folder 3");
    }

    #[test]
    fn only_the_last_dot_separates_an_extension() {
        assert_eq!(split_name("archive.tar.gz"), ("archive.tar", ".gz"));
        assert_eq!(split_name(".hidden"), (".hidden", ""));
        assert_eq!(split_name("plain"), ("plain", ""));
    }

    #[test]
    fn pasting_into_a_virtual_folder_is_refused_once_for_the_whole_batch() {
        let sources = [file(std::path::Path::new("/tmp"), "a.txt")];
        let plan = plan(&sources, &Location::computer(), Transfer::Copy);
        assert!(plan.steps.is_empty());
        assert_eq!(plan.skipped.len(), 1, "one reason, not one per row");
    }

    #[test]
    fn a_row_that_is_not_on_disk_is_skipped_with_a_reason() {
        let inside = Location::archive("/tmp/box.zip", &["readme.md"]).expect("an archive row");
        let mut row = file(std::path::Path::new("/tmp"), "readme.md");
        row.location = inside;
        let plan = plan(&[row], &Location::file("/tmp"), Transfer::Copy);
        assert!(plan.steps.is_empty());
        assert_eq!(plan.skipped.len(), 1);
    }

    #[test]
    fn a_move_into_the_folder_the_row_is_already_in_is_skipped() {
        let root = std::path::Path::new("/tmp");
        let plan = plan(
            &[file(root, "notes.txt")],
            &Location::file(root),
            Transfer::Move,
        );
        assert!(plan.steps.is_empty());
        assert!(
            plan.skipped[0].contains("already in this folder"),
            "{}",
            plan.skipped[0]
        );
    }

    #[test]
    fn a_copy_into_the_current_folder_is_planned_even_though_a_move_is_not() {
        let root = std::path::Path::new("/tmp");
        let plan = plan(
            &[file(root, "definitely-unique-ufm.txt")],
            &Location::file(root),
            Transfer::Copy,
        );
        assert_eq!(plan.steps.len(), 1);
        assert!(plan.skipped.is_empty());
    }

    #[test]
    fn a_folder_cannot_be_moved_into_itself() {
        let root = std::path::Path::new("/tmp");
        let plan = plan(
            &[folder(root, "projects")],
            &Location::file(root.join("projects").join("notes")),
            Transfer::Move,
        );
        assert!(plan.steps.is_empty());
        assert!(
            plan.skipped[0].contains("into itself"),
            "{}",
            plan.skipped[0]
        );
    }

    #[test]
    fn a_moved_row_lands_beside_the_folder_it_was_pasted_into() {
        let root = std::path::Path::new("/tmp");
        let plan = plan(
            &[file(root, "definitely-unique-ufm.txt")],
            &Location::file(root.join("elsewhere")),
            Transfer::Move,
        );
        assert_eq!(plan.steps.len(), 1);
        assert_eq!(
            plan.steps[0].to,
            Location::file(root.join("elsewhere").join("definitely-unique-ufm.txt"))
        );
    }

    #[test]
    fn a_plan_renames_only_when_the_new_name_is_free() {
        let root = std::path::Path::new("/tmp");
        let row = file(root, "definitely-unique-ufm.txt");
        let RenamePlan::Go { to, folder, .. } = plan_rename(&row, "renamed.txt") else {
            panic!("a free name in a real folder should be planned");
        };
        assert_eq!(to, Location::file(root.join("renamed.txt")));
        assert_eq!(folder, Location::file(root));
    }

    #[test]
    fn renaming_a_row_to_its_own_name_is_not_a_job() {
        let row = file(std::path::Path::new("/tmp"), "notes.txt");
        assert!(matches!(
            plan_rename(&row, "notes.txt"),
            RenamePlan::Unchanged
        ));
    }

    #[test]
    fn a_rename_onto_an_existing_file_is_refused() {
        // A folder we make ourselves: whether a name is taken has to come from a
        // file we put there, not from whatever the machine happens to keep in
        // `/tmp`, which is empty on a headless runner.
        let root = tempfile::tempdir().expect("a folder to rename into");
        tree(root.path());
        let row = file(root.path(), "todo.txt");
        let RenamePlan::Refused(message) = plan_rename(&row, "notes.txt") else {
            panic!("an existing name should be refused");
        };
        assert!(message.contains("already exists"), "{message}");
    }

    #[test]
    fn a_name_with_a_slash_in_it_is_refused_as_a_name() {
        let row = file(std::path::Path::new("/tmp"), "notes.txt");
        let RenamePlan::Refused(message) = plan_rename(&row, "two/names") else {
            panic!("a path is not a name");
        };
        assert!(message.contains("cannot be used as a name"), "{message}");
    }

    #[test]
    fn one_item_is_spelled_out_and_the_rest_are_counted() {
        assert_eq!(count(1), "1 item");
        assert_eq!(count(0), "0 items");
        assert_eq!(count(7), "7 items");
    }

    #[test]
    fn a_report_puts_the_failures_last() {
        let done = vec!["Copied 1 item".to_string()];
        assert_eq!(report(&done, &[]), "Copied 1 item");
        let failed = vec!["notes.txt: read-only".to_string()];
        assert_eq!(
            report(&done, &failed),
            "Copied 1 item; notes.txt: read-only"
        );
        assert_eq!(report(&[], &failed), "notes.txt: read-only");
    }

    #[test]
    fn a_clipboard_carries_the_transfer_it_was_filled_with() {
        let root = std::path::Path::new("/tmp");
        let mut clipboard = Clipboard::default();
        assert!(clipboard.is_empty());
        assert_eq!(clipboard.transfer(), Transfer::Copy);
        clipboard.set(&[file(root, "notes.txt")], Transfer::Move);
        assert_eq!(clipboard.len(), 1);
        assert_eq!(clipboard.transfer(), Transfer::Move);
        // The plan the clipboard makes is the plan for its own transfer.
        let plan = clipboard.plan(&Location::file(root));
        assert!(
            plan.steps.is_empty(),
            "a cut inside its own folder is a no-op"
        );
        clipboard.clear();
        assert!(clipboard.is_empty());
    }

    #[test]
    fn copy_move_and_delete_a_directory_link_leave_its_target_alone() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("original");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("important"), "kept").unwrap();
        let source = dir.path().join("source");
        std::os::unix::fs::symlink("original", &source).unwrap();
        let copy = dir.path().join("copy");
        let brake = Brake::new();
        copy_file(
            &gio::File::for_path(&source),
            &gio::File::for_path(&copy),
            COPY_FLAGS,
            &brake,
            None,
        )
        .unwrap();
        assert_eq!(copy.read_link().unwrap(), PathBuf::from("original"));
        let moved = gio::File::for_path(dir.path().join("renamed"));
        gio::File::for_path(&copy)
            .move_(&moved, COPY_FLAGS, NO_CANCEL, None)
            .unwrap();
        remove_all(&moved, &brake).unwrap();
        assert!(source.is_symlink());
        assert_eq!(fs::read(target.join("important")).unwrap(), b"kept");
    }

    #[test]
    fn copying_a_folder_takes_the_nested_files_with_it() {
        let from = tempfile::tempdir().expect("a source folder");
        let to = tempfile::tempdir().expect("a destination folder");
        tree(from.path());
        let target = to.path().join("copy");
        copy_tree(
            &gio::File::for_path(from.path()),
            &gio::File::for_path(&target),
            false,
            &Brake::new(),
            &mut |_, _, _| {},
        )
        .expect("a folder should copy");
        assert_eq!(
            fs::read(target.join("deep").join("inner.txt")).expect("a copied file"),
            b"two"
        );
        assert!(target.join("notes.txt").exists());
    }

    #[test]
    fn removing_a_folder_takes_what_is_inside_it() {
        let root = tempfile::tempdir().expect("a folder to lose");
        tree(root.path());
        remove_all(&gio::File::for_path(root.path()), &Brake::new())
            .expect("a tree should be removable");
        assert!(!root.path().exists(), "the folder itself should go too");
    }

    #[test]
    fn trash_failure_leaves_the_source_intact() {
        let root = tempfile::tempdir().expect("a source folder");
        tree(root.path());
        for name in ["deep", "notes.txt"] {
            let path = root.path().join(name);
            match discard_one(&gio::File::for_path(&path), &Brake::new()) {
                Ok(Gone::Trashed) => assert!(!path.exists()),
                Ok(Gone::Deleted) => panic!("Trash must never permanently delete"),
                Err(message) => {
                    assert!(path.exists(), "a failed trash must leave the source intact");
                    assert!(message.contains("left in place"));
                }
            }
        }
    }

    #[test]
    fn a_sidecar_goes_before_the_bytes_and_comes_back_if_they_stay() {
        let root = tempfile::tempdir().expect("a trash's info folder");
        let info = root.path().join("notes.txt.trashinfo");
        let record = b"[Trash Info]\nPath=/home/u/notes.txt\nDeletionDate=2026-12-19T10:00:00\n";
        fs::write(&info, record).expect("a sidecar");

        let taken = take_sidecar(&info).expect("a sidecar that can be taken");
        assert!(
            !info.exists(),
            "the record leaves the bin before the bytes, so a delete that fails \
             in between cannot leave an orphan behind"
        );
        assert_eq!(taken.as_deref(), Some(record.as_slice()));

        // The bytes are still in `files/`, so the pair has to be a pair again.
        put_back(&Some((info.clone(), taken)));
        assert_eq!(
            fs::read(&info).expect("the record is back").as_slice(),
            record
        );
    }

    #[test]
    fn a_row_with_no_sidecar_is_still_deleted() {
        let root = tempfile::tempdir().expect("a trash with a half-record");
        let info = root.path().join("notes.txt.trashinfo");
        assert_eq!(
            take_sidecar(&info).expect("a missing record is not a failure"),
            None,
            "a row whose record is already gone is not a row that cannot be deleted"
        );
        put_back(&None);
    }

    #[test]
    fn a_free_name_is_chosen_and_a_taken_one_grows_a_counter() {
        let root = tempfile::tempdir().expect("a folder to name into");
        let base = Location::file(root.path().join("box"));
        assert_eq!(accept(&base, exists), base);
        fs::create_dir(root.path().join("box")).expect("a first folder");
        assert_eq!(
            accept(&base, exists),
            Location::file(root.path().join("box (2)"))
        );
    }

    #[test]
    fn a_pasted_step_reports_the_folder_it_changed() {
        let root = tempfile::tempdir().expect("a folder to work in");
        tree(root.path());
        let queue = Queue::without_source().expect("a pipe can be made");
        let plan = Plan {
            steps: vec![Step::new(
                Location::file(root.path().join("notes.txt")),
                Location::file(root.path().join("copied.txt")),
            )],
            ..Plan::default()
        };
        paste(&queue.handle(), &Jobs::new(), plan, Transfer::Move);
        let outcome = operated(&queue);
        assert!(outcome.ok, "{}", outcome.message);
        assert!(root.path().join("copied.txt").exists());
        assert!(
            !root.path().join("notes.txt").exists(),
            "a move leaves nothing behind"
        );
        assert_eq!(outcome.changed, vec![Location::file(root.path())]);
        assert_eq!(outcome.message, "Moved 1 item");
    }

    #[test]
    fn a_folder_moved_by_a_worker_arrives_with_its_contents() {
        let from = tempfile::tempdir().expect("a folder to move");
        let to = tempfile::tempdir().expect("a folder to move into");
        tree(from.path());
        let queue = Queue::without_source().expect("a pipe can be made");
        let plan = Plan {
            steps: vec![Step::new(
                Location::file(from.path()),
                Location::file(to.path().join("moved")),
            )],
            ..Plan::default()
        };
        paste(&queue.handle(), &Jobs::new(), plan, Transfer::Copy);
        let outcome = operated(&queue);
        assert!(outcome.ok, "{}", outcome.message);
        assert_eq!(
            fs::read(to.path().join("moved").join("deep").join("inner.txt"))
                .expect("a copied file"),
            b"two"
        );
        assert!(
            from.path().join("notes.txt").exists(),
            "a copy leaves the original alone"
        );
    }

    #[test]
    fn a_batch_that_threw_something_away_names_the_folder_once() {
        let root = tempfile::tempdir().expect("a folder to empty");
        tree(root.path());
        let rows = [
            file(root.path(), "notes.txt"),
            folder(root.path(), "deep"),
            file(root.path(), "gone.txt"),
        ];
        let queue = Queue::without_source().expect("a pipe can be made");
        discard(&queue.handle(), &Jobs::new(), &rows, true);
        let outcome = operated(&queue);
        // The third row was never on disk, which is a failure worth reporting —
        // but the two that were must still be counted and the folder still named.
        assert!(!outcome.ok, "a missing row has to be admitted");
        assert!(
            outcome.message.contains("2 items deleted"),
            "{}",
            outcome.message
        );
        assert!(outcome.message.contains("gone.txt"), "{}", outcome.message);
        assert_eq!(outcome.changed, vec![Location::file(root.path())]);
        assert!(!root.path().join("notes.txt").exists());
        assert!(!root.path().join("deep").exists());
    }

    #[test]
    fn an_empty_paste_answers_without_a_worker() {
        let queue = Queue::without_source().expect("a pipe can be made");
        paste(
            &queue.handle(),
            &Jobs::new(),
            Plan::default(),
            Transfer::Copy,
        );
        let outcome = operated(&queue);
        assert!(!outcome.ok);
        assert_eq!(outcome.message, "Nothing to paste.");
        assert!(outcome.changed.is_empty());
    }

    /// Two rows from different folders, pasted into a folder that already holds
    /// both names: the smallest batch with two collisions.
    fn collisions(root: &std::path::Path) -> (Vec<Entry>, Location) {
        for name in ["x", "y", "dest"] {
            fs::create_dir_all(root.join(name)).expect("a folder to paste into");
        }
        fs::write(root.join("x").join("notes.txt"), b"first").expect("a row to paste");
        fs::write(root.join("y").join("todo.txt"), b"second").expect("a row to paste");
        fs::write(root.join("dest").join("notes.txt"), b"old").expect("a row in the way");
        fs::write(root.join("dest").join("todo.txt"), b"older").expect("a second row in the way");
        (
            vec![
                file(&root.join("x"), "notes.txt"),
                file(&root.join("y"), "todo.txt"),
            ],
            Location::file(root.join("dest")),
        )
    }

    #[test]
    fn a_collision_records_both_sides_and_counts_the_ones_behind_it() {
        let root = tempfile::tempdir().expect("a folder to collide in");
        let (sources, into) = collisions(root.path());
        let planned = plan(&sources, &into, Transfer::Copy);
        assert_eq!(planned.steps.len(), 2, "both rows are still planned");
        assert_eq!(planned.conflicts.len(), 2);
        // The first prompt can promise to answer one more collision; the last has
        // nothing left to promise.
        assert_eq!(planned.conflicts[0].more, 1);
        assert_eq!(planned.conflicts[1].more, 0);
        assert_eq!(planned.conflicts[0].at, 0);
        assert_eq!(planned.conflicts[1].at, 1);
        assert_eq!(planned.conflicts[0].name, "notes.txt");
        assert_eq!(planned.conflicts[0].into, into);
        assert_eq!(
            planned.conflicts[0].incoming,
            Side {
                folder: false,
                // The test listing says zero bytes; what matters is that the
                // incoming side is the row as listed, not a fresh `stat`.
                size: 0,
                modified: None,
            },
            "the incoming row is the one the listing reported"
        );
        let existing = planned.conflicts[0]
            .existing
            .as_ref()
            .expect("the row in the way can be read");
        assert!(!existing.folder);
        assert_eq!(
            existing.size, 3,
            "the bytes actually on disk, not the listing"
        );
        assert!(
            existing.modified.is_some(),
            "a file just written has a modification time"
        );
        // Without an answer the plan keeps the fallback name, so a caller with no
        // prompt still cannot overwrite anything.
        assert_eq!(
            planned.steps[0].to,
            Location::file(root.path().join("dest").join("notes (2).txt"))
        );
        assert!(!planned.steps[0].replace);
    }

    #[test]
    fn a_row_that_cannot_be_read_leaves_the_prompt_without_an_existing_side() {
        let root = tempfile::tempdir().expect("a folder to stat in");
        assert!(side_of(&Location::file(root.path().join("absent"))).is_none());
        fs::create_dir(root.path().join("box")).expect("a folder");
        let dir = side_of(&Location::file(root.path().join("box"))).expect("a folder can be read");
        assert!(dir.folder);
        assert_eq!(
            dir.size, 0,
            "a folder is counted by the prompt in another way"
        );
        fs::write(root.path().join("plain"), b"0123456789").expect("a file");
        let plain = side_of(&Location::file(root.path().join("plain"))).expect("a file");
        assert!(!plain.folder);
        assert_eq!(plain.size, 10);
    }

    #[test]
    fn a_timestamp_before_the_epoch_is_still_a_time() {
        let zero = epoch_seconds(0);
        assert_eq!(zero, SystemTime::UNIX_EPOCH);
        let later = epoch_seconds(3_600);
        assert!(later > zero);
        assert_eq!(
            later
                .duration_since(zero)
                .expect("an hour after the epoch")
                .as_secs(),
            3_600
        );
        // Filesystems with a clock set to before 1970 report negative seconds, and
        // a prompt that dropped them would say nothing about the row.
        let earlier = epoch_seconds(-3_600);
        assert!(earlier < zero);
        assert!(
            epoch_seconds(i64::MAX) >= zero,
            "a clock too far ahead is still shown as a date"
        );
        assert!(
            epoch_seconds(i64::MIN) <= zero,
            "the extremes of what a filesystem can report never stop the prompt"
        );
    }

    #[test]
    fn answering_replace_writes_over_the_row_already_there() {
        let root = tempfile::tempdir().expect("a folder to overwrite in");
        let (sources, into) = collisions(root.path());
        let answered = resolve(plan(&sources[..1], &into, Transfer::Copy), |_| {
            Choose::Replace
        });
        assert!(answered.conflicts.is_empty(), "the plan is safe to run");
        assert_eq!(answered.steps.len(), 1);
        assert_eq!(
            answered.steps[0].to,
            Location::file(root.path().join("dest").join("notes.txt")),
            "replace takes the taken name back"
        );
        assert!(answered.steps[0].replace);
        let queue = Queue::without_source().expect("a pipe can be made");
        paste(&queue.handle(), &Jobs::new(), answered, Transfer::Copy);
        let outcome = operated(&queue);
        assert!(outcome.ok, "{}", outcome.message);
        assert_eq!(
            fs::read(root.path().join("dest").join("notes.txt")).expect("the row that was written"),
            b"first",
            "the old bytes are the ones that went"
        );
        assert!(
            !root.path().join("dest").join("notes (2).txt").exists(),
            "replacing does not also leave a copy behind"
        );
    }

    #[test]
    fn answering_rename_keeps_both_rows() {
        let root = tempfile::tempdir().expect("a folder to keep both in");
        let (sources, into) = collisions(root.path());
        let answered = resolve(plan(&sources[..1], &into, Transfer::Copy), |_| {
            Choose::Rename
        });
        assert!(!answered.steps[0].replace);
        assert_eq!(
            answered.steps[0].to,
            Location::file(root.path().join("dest").join("notes (2).txt"))
        );
        let queue = Queue::without_source().expect("a pipe can be made");
        paste(&queue.handle(), &Jobs::new(), answered, Transfer::Copy);
        let outcome = operated(&queue);
        assert!(outcome.ok, "{}", outcome.message);
        assert_eq!(
            fs::read(root.path().join("dest").join("notes.txt")).expect("the old row"),
            b"old"
        );
        assert_eq!(
            fs::read(root.path().join("dest").join("notes (2).txt")).expect("the new row"),
            b"first"
        );
    }

    #[test]
    fn answering_skip_leaves_the_folder_alone_and_says_so() {
        let root = tempfile::tempdir().expect("a folder to skip into");
        let (sources, into) = collisions(root.path());
        let answered = resolve(plan(&sources, &into, Transfer::Copy), |_| Choose::Skip);
        assert!(answered.steps.is_empty(), "nothing was agreed to write");
        assert_eq!(answered.skipped.len(), 2, "one reason per row declined");
        assert!(
            answered.skipped[0].contains("not pasted"),
            "{}",
            answered.skipped[0]
        );
        assert_eq!(
            fs::read(root.path().join("dest").join("notes.txt")).expect("the row left alone"),
            b"old"
        );
    }

    #[test]
    fn a_standing_answer_answers_the_rows_behind_it_without_asking_again() {
        let root = tempfile::tempdir().expect("a folder to answer once in");
        let (sources, into) = collisions(root.path());
        let asked = std::cell::Cell::new(0_usize);
        let answered = resolve(plan(&sources, &into, Transfer::Copy), |_| {
            asked.set(asked.get() + 1);
            Choose::ReplaceAll
        });
        assert_eq!(asked.get(), 1, "one question for a batch answer");
        assert_eq!(answered.steps.len(), 2, "both rows were still written");
        assert!(
            answered.steps.iter().all(|step| step.replace),
            "the standing answer applies to the rows behind the one asked"
        );
    }

    #[test]
    fn a_standing_rename_leaves_the_fallback_names_in_place() {
        let root = tempfile::tempdir().expect("a folder to rename all in");
        let (sources, into) = collisions(root.path());
        let answered = resolve(plan(&sources, &into, Transfer::Copy), |_| Choose::RenameAll);
        assert_eq!(answered.steps.len(), 2);
        assert!(
            answered.steps.iter().all(|step| !step.replace),
            "a rename promises nothing about the row already there"
        );
        let names: Vec<&str> = answered
            .steps
            .iter()
            .map(|step| step.to.file_name().unwrap_or(""))
            .collect();
        assert_eq!(
            names,
            vec!["notes (2).txt", "todo (2).txt"],
            "both rows take a free name beside the folder"
        );
    }

    #[test]
    fn cancelling_abandons_the_whole_paste_and_says_how_much() {
        let root = tempfile::tempdir().expect("a folder to cancel in");
        let (sources, into) = collisions(root.path());
        let answered = resolve(plan(&sources, &into, Transfer::Copy), |_| Choose::Cancel);
        assert!(answered.steps.is_empty(), "a cancel is not a partial paste");
        assert_eq!(answered.skipped.len(), 1, "one message for the whole batch");
        assert!(
            answered.skipped[0].contains("Paste of 2 items"),
            "{}",
            answered.skipped[0]
        );
        assert!(
            answered.skipped[0].contains("cancelled"),
            "{}",
            answered.skipped[0]
        );
        assert_eq!(
            fs::read(root.path().join("dest").join("notes.txt")).expect("nothing was written"),
            b"old"
        );
    }

    #[test]
    fn a_paste_nobody_asked_about_renames_rather_than_overwrites() {
        let root = tempfile::tempdir().expect("a folder nobody asked in");
        let (sources, into) = collisions(root.path());
        let queue = Queue::without_source().expect("a pipe can be made");
        // The plan goes in straight from `plan`, conflicts and all.
        paste(
            &queue.handle(),
            &Jobs::new(),
            plan(&sources, &into, Transfer::Copy),
            Transfer::Copy,
        );
        let outcome = operated(&queue);
        assert!(outcome.ok, "{}", outcome.message);
        assert_eq!(
            fs::read(root.path().join("dest").join("notes.txt")).expect("the old row"),
            b"old",
            "a paste that never asked must not destroy anything"
        );
        assert!(root.path().join("dest").join("notes (2).txt").exists());
        assert!(root.path().join("dest").join("todo (2).txt").exists());
        // A copy leaves the sources alone, so its record names the copies rather
        // than pairs to move: undo takes the new rows away, it does not move the
        // old ones back beside themselves.
        let record = outcome.undo.expect("a paste that wrote rows is undoable");
        assert!(
            matches!(&record.effect, Effect::Created(rows) if rows.len() == 2),
            "{:?}",
            record.effect
        );
    }

    #[test]
    fn replacing_a_folder_merges_into_the_one_already_there() {
        let root = tempfile::tempdir().expect("a folder to merge into");
        let from = root.path().join("src");
        let into = root.path().join("into");
        fs::create_dir_all(from.join("box").join("deep")).expect("a source folder");
        fs::write(from.join("box").join("notes.txt"), b"new").expect("a source file");
        fs::write(from.join("box").join("deep").join("inner.txt"), b"nested")
            .expect("a nested file");
        fs::create_dir_all(into.join("box")).expect("a destination folder");
        fs::write(into.join("box").join("keep.txt"), b"keep").expect("a file to keep");
        fs::write(into.join("box").join("notes.txt"), b"old").expect("a file to lose");
        let answered = resolve(
            plan(
                &[folder(&from, "box")],
                &Location::file(&into),
                Transfer::Copy,
            ),
            |_| Choose::Replace,
        );
        assert!(answered.steps[0].replace);
        let queue = Queue::without_source().expect("a pipe can be made");
        paste(&queue.handle(), &Jobs::new(), answered, Transfer::Copy);
        let outcome = operated(&queue);
        let box_path = into.join("box");
        assert_eq!(
            fs::read(box_path.join("notes.txt")).expect("the replaced file"),
            b"new",
            "the file that was in the way is the one that went"
        );
        assert_eq!(
            fs::read(box_path.join("keep.txt")).expect("the untouched file"),
            b"keep",
            "merging does not empty the folder it merges into"
        );
        assert_eq!(
            fs::read(box_path.join("deep").join("inner.txt")).expect("the nested file"),
            b"nested"
        );
        // The merge wrote what was asked and destroyed a folder's old contents on
        // the way, which is a partial success: the banner has to say what went,
        // and the record is empty because nothing can be put back — the folder it
        // merged into was there before, and its old tree was never kept.
        assert!(
            !outcome.ok,
            "a paste that gave rows up is not a clean success: {}",
            outcome.message
        );
        assert!(
            outcome.message.contains("replaced box"),
            "the banner names what was lost: {}",
            outcome.message
        );
        assert!(
            outcome.undo.is_none(),
            "a merge with nothing kept has nothing to undo"
        );
    }

    /// The first operation event a worker reported, waiting for it to arrive.
    ///
    /// The harness queue has no main-loop source, so the event sits in the
    /// mutex until it is taken out.
    fn operated(queue: &Queue) -> Outcome {
        for _ in 0..2000 {
            for event in queue.take() {
                match event {
                    Event::Operation { outcome } | Event::JobFinished { outcome, .. } => {
                        return outcome;
                    }
                    _ => {}
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("no operation was ever reported");
    }

    #[test]
    fn a_prompt_starts_with_the_suggested_name_and_refuses_an_empty_one() {
        crate::ui::tk::ui(|| {
            let dialog = compose("Rename", "New name:", "notes.txt", "_Rename", None, |_| {
                unreachable!("nothing was accepted")
            });
            let body = dialog.child().expect("the dialog's body");
            let text = find(&body, "ufm-prompt-text")
                .expect("the field is in the prompt")
                .downcast::<adw::EntryRow>()
                .expect("the field is an entry row");
            assert_eq!(text.text(), "notes.txt");
            let status = find(&body, "ufm-prompt-status")
                .expect("there is a status line")
                .downcast::<gtk::Label>()
                .expect("the status line is a label");
            assert!(!status.get_visible(), "nothing has gone wrong yet");
            let ok = find(&body, "ufm-prompt-ok")
                .expect("the button is in the prompt")
                .downcast::<gtk::Button>()
                .expect("the button is a button");
            text.set_text("   ");
            ok.emit_clicked();
            assert!(status.get_visible(), "a blank name has to be explained");
            assert_eq!(status.label().as_str(), "A name is needed.");
        });
    }

    #[test]
    fn a_prompt_hands_the_typed_name_over_once() {
        crate::ui::tk::ui(|| {
            let (tx, rx) = mpsc::channel();
            let dialog = compose(
                "New Folder",
                "Folder name:",
                "",
                "_Create",
                None,
                move |typed| {
                    tx.send(typed).expect("the test is still listening");
                },
            );
            let parent = adw::Window::new();
            parent.present();
            dialog.present(Some(&parent));
            let body = dialog.child().expect("the dialog's body");
            let text = find(&body, "ufm-prompt-text")
                .expect("the field is in the prompt")
                .downcast::<adw::EntryRow>()
                .expect("the field is an entry row");
            text.set_text("Reports");
            find(&body, "ufm-prompt-ok")
                .expect("the button is in the prompt")
                .downcast::<gtk::Button>()
                .expect("the button is a button")
                .emit_clicked();
            assert_eq!(
                rx.recv_timeout(std::time::Duration::from_secs(10))
                    .expect("the callback ran"),
                "Reports"
            );
            parent.close();
        });
    }

    #[test]
    fn a_rename_prompt_selects_the_stem_and_leaves_the_extension() {
        crate::ui::tk::ui(|| {
            let dialog = compose(
                "Rename",
                "New name:",
                "report.pdf",
                "_Rename",
                Some((0, 6)),
                |_| {},
            );
            let body = dialog.child().expect("the dialog's body");
            let text = find(&body, "ufm-prompt-text")
                .expect("the field is in the prompt")
                .downcast::<adw::EntryRow>()
                .expect("the field is an entry row");
            assert_eq!(text.selection_bounds(), Some((0, 6)));
        });
    }

    /// Pull one named widget out of a prompt, the way the `connect` tests reach
    /// their dialog: from the dialog's body, since an `AdwDialog` keeps its child
    /// behind its own layout until it is presented.
    fn find<W: IsA<gtk::Widget>>(root: &W, name: &str) -> Option<gtk::Widget> {
        let root: &gtk::Widget = root.as_ref();
        for child in root.observe_children().snapshot() {
            let Ok(widget) = child.downcast::<gtk::Widget>() else {
                continue;
            };
            if widget.widget_name() == name {
                return Some(widget);
            }
            if let Some(deeper) = find(&widget, name) {
                return Some(deeper);
            }
        }
        None
    }
}
