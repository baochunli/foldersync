//! Local archive publication and restart recovery. The durable intent precedes
//! both exclusive renames, so a restart can identify every object it may move.

use std::{
    collections::BTreeMap,
    ffi::{CString, OsStr},
    fs::{self, File, OpenOptions},
    io,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt},
        },
    },
    path::{Component, Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use sync_core::{GenerationId, MappingId, RunId};

use crate::{
    ManagerError,
    name_transaction::NameRename,
    platform::{
        ensure_private_dir_under, reject_symlinks_under_root, write_private_file_atomic_under,
    },
};

#[cfg(test)]
mod tests;

const HOLDING_FOLDER: &str = "FolderSync Archived Originals";
pub(crate) const ARCHIVE_PARTIAL_SUFFIX: &str = ".zip.foldersync-partial";
const SPACE_MARGIN: u64 = 64 * 1024 * 1024;
const NEXT_STEP: &str = "Check the mapping and holding folder, then try again.";

/// A previously archived original and its current availability for Reveal in Finder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchivedOriginal {
    pub subfolder: String,
    pub path: PathBuf,
    pub bytes: u64,
    pub present: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Identity {
    pub(crate) device: u64,
    pub(crate) inode: u64,
}

impl Identity {
    pub(crate) fn for_file(file: &File) -> io::Result<Self> {
        let metadata = file.metadata()?;
        Ok(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Stamp {
    id: Identity,
    bytes: u64,
    modified_seconds: i64,
    modified_nanos: i64,
}

impl Stamp {
    fn for_file(file: &File) -> io::Result<Self> {
        let metadata = file.metadata()?;
        Ok(Self {
            id: Identity {
                device: metadata.dev(),
                inode: metadata.ino(),
            },
            bytes: metadata.len(),
            modified_seconds: metadata.mtime(),
            modified_nanos: metadata.mtime_nsec(),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ArchiveTimestamp {
    pub(crate) seconds: i64,
    pub(crate) nanos: u32,
}

impl ArchiveTimestamp {
    fn choose(source: Stamp, newest_file: Option<Self>) -> Result<Self, ManagerError> {
        match u32::try_from(source.modified_nanos)
            .ok()
            .filter(|&nanos| nanos < 1_000_000_000)
        {
            Some(nanos) => Ok(Self {
                seconds: source.modified_seconds,
                nanos,
            }),
            None => {
                newest_file.ok_or_else(|| reject("No readable modification time for the archive"))
            }
        }
    }
}

pub(crate) struct Entry {
    stamp: Stamp,
    pub(crate) is_dir: bool,
    pub(crate) is_file: bool,
}

impl Entry {
    pub(crate) fn identity(&self) -> Identity {
        self.stamp.id
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum Phase {
    Writing {
        partial: Identity,
    },
    Verified {
        partial: Stamp,
        holding_parent: Identity,
    },
    Completed,
    // Older readers fail closed on this variant. A finished later archive is
    // written as the original Completed variant.
    Later(Box<LaterArchive>),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ArchiveMoveFile {
    pub path: String,
    pub id: String,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ArchiveRepairProof {
    pub renames: Vec<NameRename>,
    pub hashes: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct LaterArchive {
    pub generation: GenerationId,
    pub chosen_root: Option<PathBuf>,
    pub fingerprint: String,
    stage: String,
    stage_id: Option<Identity>,
    holding_id: Option<Identity>,
    zip: Option<Stamp>,
    pub zip_sha256: Option<String>,
    pub files: Vec<ArchiveMoveFile>,
    pub original_files: u64,
    pub move_run: Option<RunId>,
    pub recovery_id: Option<String>,
    pub remote_verified: bool,
    pub remote_zip_id: Option<String>,
    pub next_generation: Option<GenerationId>,
    #[serde(default)]
    pub restoring: bool,
    #[serde(default)]
    pub repair_proof: Option<ArchiveRepairProof>,
}

#[derive(Debug, Clone)]
pub(crate) struct PendingLaterArchive {
    pub original: ArchivedOriginal,
    pub root: PathBuf,
    pub data: LaterArchive,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Record {
    original: ArchivedOriginal,
    root: PathBuf,
    root_id: Identity,
    source: Identity,
    #[serde(default)]
    timestamp: Option<ArchiveTimestamp>,
    phase: Phase,
}

type Records = BTreeMap<String, Record>;

pub(crate) struct ArchiveJournal {
    state_dir: PathBuf,
    mapping_id: MappingId,
}

impl ArchiveJournal {
    pub(crate) fn new(state_dir: &Path, mapping_id: &MappingId) -> Self {
        Self {
            state_dir: state_dir.to_owned(),
            mapping_id: mapping_id.clone(),
        }
    }

    fn path(&self) -> Result<PathBuf, ManagerError> {
        component(self.mapping_id.as_str())?;
        Ok(self
            .state_dir
            .join("mappings")
            .join(self.mapping_id.as_str())
            .join("archive-journal.json"))
    }

    fn load(&self) -> Result<Records, ManagerError> {
        let path = reject_symlinks_under_root("archive journal", &self.state_dir, &self.path()?)?;
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Records::new()),
            Err(error) => return Err(io_error("read the archive journal", error)),
        };
        if !file
            .metadata()
            .map_err(|e| io_error("inspect the archive journal", e))?
            .is_file()
        {
            return Err(reject("The archive journal is not an ordinary file"));
        }
        serde_json::from_reader(file)
            .map_err(|error| reject(format!("The archive journal could not be decoded: {error}")))
    }

    fn save(&self, records: &Records) -> Result<(), ManagerError> {
        let path = self.path()?;
        let parent = path.parent().expect("journal has a mapping directory");
        let parent =
            ensure_private_dir_under("archive journal directory", &self.state_dir, parent)?;
        let bytes = serde_json::to_vec(records)
            .map_err(|error| reject(format!("Could not encode the archive journal: {error}")))?;
        write_private_file_atomic_under("archive journal", &self.state_dir, &path, &bytes)?;
        // The mapping directory may have been created by this operation. Persist
        // the journal name and each new ancestor name before moving user data.
        for dir in parent.ancestors().take(3) {
            sync_dir(&open_absolute_dir(dir)?)?;
        }
        Ok(())
    }

    pub(crate) fn has_pending(&self) -> Result<bool, ManagerError> {
        Ok(self
            .load()?
            .values()
            .any(|row| !matches!(row.phase, Phase::Completed)))
    }

    pub(crate) fn forget_completed(&self) -> Result<(), ManagerError> {
        let records = self.load()?;
        if records
            .values()
            .any(|row| !matches!(row.phase, Phase::Completed))
        {
            return Err(reject("An archive transaction is still pending recovery"));
        }
        if !records.is_empty() {
            self.save(&Records::new())?;
        }
        Ok(())
    }

    pub(crate) fn originals(&self) -> Result<Vec<ArchivedOriginal>, ManagerError> {
        let mut originals = Vec::new();
        for mut row in self.load()?.into_values() {
            if !matches!(row.phase, Phase::Completed) {
                continue;
            }
            component(&row.original.subfolder)?;
            row.original.present = false;
            if let Some(parent) = row.original.path.parent()
                && let Ok(dir) = open_absolute_dir(parent)
            {
                row.original.present = entry(&dir, &row.original.subfolder)?
                    .is_some_and(|item| item.is_dir && item.stamp.id == row.source);
            }
            originals.push(row.original);
        }
        Ok(originals)
    }

    pub(crate) fn pending_later(&self) -> Result<Option<PendingLaterArchive>, ManagerError> {
        let mut pending = None;
        for (folder, row) in self.load()? {
            if let Phase::Later(data) = row.phase {
                if pending.is_some() || folder != row.original.subfolder {
                    return Err(reject("The archive journal has conflicting operations"));
                }
                Names::new(&folder)?;
                component(&data.stage)?;
                pending = Some(PendingLaterArchive {
                    original: row.original,
                    root: row.root,
                    data: *data,
                });
            }
        }
        Ok(pending)
    }

    pub(crate) fn record_later(
        &self,
        root: &Path,
        original: ArchivedOriginal,
        generation: GenerationId,
        chosen_root: Option<PathBuf>,
        fingerprint: String,
    ) -> Result<(), ManagerError> {
        let mut records = self.load()?;
        let folder = &original.subfolder;
        if records.contains_key(folder)
            || records
                .values()
                .any(|row| !matches!(row.phase, Phase::Completed))
        {
            return Err(reject("An archive already exists or is still in progress"));
        }
        let (root, dir) = checked_root(root)?;
        let source = check_source(&dir, folder)?.id;
        records.insert(
            folder.clone(),
            Record {
                original,
                root,
                root_id: identity(&dir)?,
                source,
                timestamp: None,
                phase: Phase::Later(Box::new(LaterArchive {
                    generation,
                    chosen_root,
                    fingerprint,
                    stage: format!(".foldersync-archive-{}", uuid::Uuid::new_v4()),
                    stage_id: None,
                    holding_id: None,
                    zip: None,
                    zip_sha256: None,
                    files: Vec::new(),
                    original_files: 0,
                    move_run: None,
                    recovery_id: None,
                    remote_verified: false,
                    remote_zip_id: None,
                    next_generation: None,
                    restoring: false,
                    repair_proof: None,
                })),
            },
        );
        self.save(&records)
    }

    pub(crate) fn update_later(
        &self,
        folder: &str,
        update: impl FnOnce(&mut LaterArchive),
    ) -> Result<(), ManagerError> {
        let mut records = self.load()?;
        let row = records
            .get_mut(folder)
            .ok_or_else(|| reject("The pending archive is missing"))?;
        let Phase::Later(later) = &mut row.phase else {
            return Err(reject("The archive is already complete"));
        };
        update(later);
        self.save(&records)
    }

    /// Builds a private ZIP on the mapping volume and records the verified file
    /// identity before letting the worker move anything in Drive.
    pub(crate) fn stage_later(
        &self,
        folder: &str,
        estimated_bytes: u64,
        files: Vec<ArchiveMoveFile>,
        cancel: &dyn Fn() -> bool,
        build: impl FnOnce(&mut File) -> Result<String, ManagerError>,
    ) -> Result<(), ManagerError> {
        let records = self.load()?;
        let (row, later) = later_row(&records, folder)?;
        if later.zip.is_some() || later.move_run.is_some() {
            return Err(reject("The archive already has a verified ZIP"));
        }
        let root = verified_later_root(row)?;
        let names = Names::new(folder)?;
        let source = check_source(&root, folder)?;
        if source.id != row.source {
            return Err(reject(
                "The folder changed while it was being archived — nothing was changed",
            ));
        }
        ensure_vacant(&root, &names.final_name)?;
        check_space(&row.root, estimated_bytes, "the sync disk")?;
        check_stop(cancel)?;
        let holding = checked_holding(&row.root, &root, &row.original.path, folder, true)?
            .ok_or_else(|| reject("Could not create the archived originals folder"))?;
        ensure_vacant(&holding, folder)?;
        let holding_id = identity(&holding)?;
        let stage_name = later.stage.clone();
        let stage = if let Some(stage_id) = later.stage_id {
            if later.holding_id != Some(holding_id) {
                return Err(reject("The archived originals folder changed"));
            }
            let stage = open_child_dir(&holding, OsStr::new(&stage_name))?;
            if identity(&stage)? != stage_id {
                return Err(reject("The private archive folder changed"));
            }
            if let Some(owned) = entry(&stage, &names.final_name)? {
                remove_partial(&stage, &names.final_name, owned.identity())?;
            }
            stage
        } else {
            mkdir(&holding, OsStr::new(&stage_name))?;
            sync_dir(&holding)?;
            open_child_dir(&holding, OsStr::new(&stage_name))?
        };
        let stage_id = identity(&stage)?;
        self.update_later(folder, |later| {
            later.stage_id = Some(stage_id);
            later.holding_id = Some(holding_id);
        })?;
        let mut file = create_partial(&stage, &names.final_name)?;
        let digest = build(&mut file)?;
        check_stop(cancel)?;
        set_verified_zip_metadata(&file, Some(ArchiveTimestamp::choose(source, None)?))?;
        let zip =
            Stamp::for_file(&file).map_err(|err| io_error("identify the verified ZIP", err))?;
        sync_dir(&stage)?;
        self.update_later(folder, |later| {
            later.zip = Some(zip);
            later.zip_sha256 = Some(digest);
            later.files = files;
            later.repair_proof = None;
        })
    }

    /// Verifies the local source and returns the private or published ZIP.
    pub(crate) fn later_zip(&self, folder: &str) -> Result<(PathBuf, bool), ManagerError> {
        self.with_verified_later(folder, |row, data, root, holding, stage, names| {
            let source = entry(root, folder)?;
            let held = entry(holding, folder)?;
            let original = |value: &Option<Entry>| {
                value
                    .as_ref()
                    .is_some_and(|object| object.is_dir && object.identity() == row.source)
            };
            let final_zip = entry(root, &names.final_name)?;
            let staged = entry(stage, &names.final_name)?;
            let zip = |e: &Option<Entry>| {
                e.as_ref()
                    .is_some_and(|object| object.is_file && Some(object.stamp) == data.zip)
            };
            if original(&source) && held.is_none() && final_zip.is_none() && zip(&staged) {
                Ok((
                    row.original
                        .path
                        .with_file_name(&data.stage)
                        .join(&names.final_name),
                    false,
                ))
            } else if source.is_none() && original(&held) && final_zip.is_none() && zip(&staged) {
                Ok((
                    row.original
                        .path
                        .with_file_name(&data.stage)
                        .join(&names.final_name),
                    true,
                ))
            } else if source.is_none() && original(&held) && staged.is_none() && zip(&final_zip) {
                Ok((row.root.join(&names.final_name), true))
            } else {
                Err(reject(
                    "The original or ZIP could not be identified for archive recovery",
                ))
            }
        })
    }

    pub(crate) fn publish_later(&self, folder: &str) -> Result<(), ManagerError> {
        self.later_zip(folder)?;
        self.with_verified_later(folder, |row, data, root, holding, stage, names| {
            if !data.remote_verified {
                return Err(reject(
                    "The Drive originals have not been verified in Recovery",
                ));
            }
            if let Some(source) = entry(root, folder)? {
                if !source.is_dir || source.identity() != row.source {
                    return Err(reject("The original changed before moving"));
                }
                rename_exclusive(root, folder, holding, folder)?;
                sync_dir(holding)?;
                sync_dir(root)?;
            }
            if entry(root, &names.final_name)?.is_none() {
                rename_exclusive(stage, &names.final_name, root, &names.final_name)?;
                sync_dir(stage)?;
                sync_dir(root)?;
            }
            Ok(())
        })?;
        self.later_zip(folder)?;
        Ok(())
    }

    pub(crate) fn restore_later_local(&self, folder: &str) -> Result<(), ManagerError> {
        self.later_zip(folder)?;
        self.with_verified_later(folder, |row, data, root, holding, stage, names| {
            if let Some(final_zip) = entry(root, &names.final_name)? {
                if !final_zip.is_file || Some(final_zip.stamp) != data.zip {
                    return Err(reject("The published ZIP changed and was left in place"));
                }
                rename_exclusive(root, &names.final_name, stage, &names.final_name)?;
                sync_dir(stage)?;
                sync_dir(root)?;
            }
            if let Some(held) = entry(holding, folder)? {
                if !held.is_dir || held.identity() != row.source {
                    return Err(reject(
                        "The original folder could not be identified for restoration",
                    ));
                }
                rename_exclusive(holding, folder, root, folder)?;
                sync_dir(root)?;
                sync_dir(holding)?;
            }
            Ok(())
        })
    }

    fn with_verified_later<T>(
        &self,
        folder: &str,
        f: impl FnOnce(&Record, &LaterArchive, &File, &File, &File, &Names) -> Result<T, ManagerError>,
    ) -> Result<T, ManagerError> {
        let records = self.load()?;
        let (row, data) = later_row(&records, folder)?;
        let root = verified_later_root(row)?;
        let holding = checked_holding(&row.root, &root, &row.original.path, folder, false)?
            .ok_or_else(|| reject("The archived originals folder is missing"))?;
        let stage = open_child_dir(&holding, OsStr::new(&data.stage))?;
        if data.holding_id != Some(identity(&holding)?)
            || data.stage_id != Some(identity(&stage)?)
            || data.zip.is_none()
        {
            return Err(reject("The archive staging folder or ZIP changed"));
        }
        f(row, data, &root, &holding, &stage, &Names::new(folder)?)
    }

    pub(crate) fn finish_later(&self, folder: &str, completed: bool) -> Result<(), ManagerError> {
        let mut records = self.load()?;
        let (row, data) = later_row(&records, folder)?;
        let row = row.clone();
        let data = data.clone();
        if completed {
            self.later_zip(folder)?;
            records.get_mut(folder).expect("checked row").phase = Phase::Completed;
            self.save(&records)?;
        }
        let root = verified_later_root(&row)?;
        // Before remote verification the source was never moved into holding.
        // The owned stage can be discarded even when the source has vanished.
        if !completed && data.remote_verified && check_source(&root, folder)?.id != row.source {
            return Err(reject(
                "The original folder changed while restoring the archive",
            ));
        }
        if let Some(stage_id) = data.stage_id {
            let holding = checked_holding(&row.root, &root, &row.original.path, folder, false)?
                .ok_or_else(|| reject("The archive staging folder is missing"))?;
            if data.holding_id != Some(identity(&holding)?) {
                return Err(reject("The archive staging parent changed"));
            }
            if let Some(existing) = entry(&holding, &data.stage)? {
                if !existing.is_dir || existing.identity() != stage_id {
                    return Err(reject("The archive staging folder changed"));
                }
                let stage = open_child_dir(&holding, OsStr::new(&data.stage))?;
                let zip_name = Names::new(folder)?.final_name;
                if let Some(owned) = entry(&stage, &zip_name)? {
                    remove_partial(
                        &stage,
                        &zip_name,
                        data.zip.map_or(owned.identity(), |zip| zip.id),
                    )?;
                }
                let name = cstr(OsStr::new(&data.stage))?;
                // SAFETY: the directory descriptor and checked owned component are valid.
                if unsafe { libc::unlinkat(holding.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR) }
                    != 0
                {
                    return Err(io_error(
                        "remove the empty private archive folder",
                        io::Error::last_os_error(),
                    ));
                }
                sync_dir(&holding)?;
            }
        }
        if !completed {
            records.remove(folder);
            self.save(&records)?;
        }
        Ok(())
    }

    pub(crate) fn recover(&self, root: &Path) -> Result<(), ManagerError> {
        let mut records = self.load()?;
        if records
            .values()
            .all(|row| matches!(row.phase, Phase::Completed | Phase::Later(_)))
        {
            return Ok(());
        }
        let (root_path, root) = checked_root(root)?;
        let root_id = identity(&root)?;
        let mut remove = Vec::new();
        for (subfolder, row) in &mut records {
            if matches!(row.phase, Phase::Completed | Phase::Later(_)) {
                continue;
            }
            if row.root != root_path
                || row.root_id != root_id
                || subfolder != &row.original.subfolder
            {
                return Err(reject(
                    "The archive journal belongs to a different mapping folder or volume",
                ));
            }
            let names = Names::new(subfolder)?;
            let source = entry(&root, subfolder)?;
            if source
                .as_ref()
                .is_some_and(|item| item.is_dir && item.stamp.id == row.source)
            {
                let partial = match row.phase {
                    Phase::Writing { partial } => partial,
                    Phase::Verified { partial, .. } => partial.id,
                    Phase::Completed | Phase::Later(_) => unreachable!(),
                };
                // The original was never moved, or has already been rolled back.
                remove_partial(&root, &names.partial, partial)?;
                remove.push(subfolder.clone());
                continue;
            }
            let Phase::Verified {
                partial,
                holding_parent,
            } = row.phase
            else {
                return Err(reject(
                    "The original folder changed while an archive was being written",
                ));
            };
            if source.is_some() {
                return Err(reject(
                    "The original folder's former name is occupied during archive recovery",
                ));
            }
            let holding = checked_holding(&root_path, &root, &row.original.path, subfolder, false)?
                .ok_or_else(|| reject("The archive holding directory is missing"))?;
            if identity(&holding)? != holding_parent
                || !entry(&holding, subfolder)?
                    .is_some_and(|item| item.is_dir && item.stamp.id == row.source)
            {
                return Err(reject(
                    "The original in the archive holding directory could not be identified",
                ));
            }
            let final_entry = entry(&root, &names.final_name)?;
            if final_entry
                .as_ref()
                .is_some_and(|item| item.is_file && item.stamp == partial)
            {
                // A crash occurred after both renames.
                replay_zip_metadata(&root, &names.final_name, partial, row.timestamp)?;
                sync_dir(&root)?;
                sync_dir(&holding)?;
                row.phase = Phase::Completed;
            } else if final_entry.is_none()
                && entry(&root, &names.partial)?
                    .is_some_and(|item| item.is_file && item.stamp == partial)
            {
                // A crash occurred after the original was moved but before publication.
                replay_zip_metadata(&root, &names.partial, partial, row.timestamp)?;
                sync_dir(&holding)?;
                rename_exclusive(&root, &names.partial, &root, &names.final_name)?;
                sync_dir(&root)?;
                row.phase = Phase::Completed;
            } else {
                // A foreign ZIP or damaged partial prevents publication. Restore only
                // into the vacant original name.
                rename_exclusive(&holding, subfolder, &root, subfolder)?;
                sync_dir(&holding)?;
                sync_dir(&root)?;
                remove_partial(&root, &names.partial, partial.id)?;
                remove.push(subfolder.clone());
            }
        }
        for subfolder in remove {
            records.remove(&subfolder);
        }
        self.save(&records)
    }

    pub(crate) fn archive(
        &self,
        root: &Path,
        holding_path: &Path,
        subfolder: &str,
        estimated_bytes: u64,
        cancel: &dyn Fn() -> bool,
        build: impl FnOnce(&mut File) -> Result<(u64, Option<ArchiveTimestamp>), ManagerError>,
    ) -> Result<(), ManagerError> {
        check_stop(cancel)?;
        self.recover(root)?;
        let (root_path, root) = checked_root(root)?;
        let root_id = identity(&root)?;
        let names = Names::new(subfolder)?;
        let source_stamp = check_source(&root, subfolder)?;
        let source = source_stamp.id;
        ensure_vacant(&root, &names.final_name)?;
        ensure_vacant(&root, &names.partial)?;
        if let Some(holding) = checked_holding(&root_path, &root, holding_path, subfolder, false)? {
            ensure_vacant(&holding, subfolder)?;
        }
        check_space(&root_path, estimated_bytes, "the sync disk")?;
        let mut records = self.load()?;
        if records.contains_key(subfolder) {
            return Err(reject(format!(
                "The archive journal already contains an original for {subfolder}"
            )));
        }
        check_stop(cancel)?;
        let mut out = create_partial(&root, &names.partial)?;
        let partial_id = identity(&out)?;
        let mut moved = false;
        let operation = (|| {
            records.insert(
                subfolder.to_owned(),
                Record {
                    original: ArchivedOriginal {
                        subfolder: subfolder.to_owned(),
                        path: holding_path.to_owned(),
                        bytes: 0,
                        present: false,
                    },
                    root: root_path.clone(),
                    root_id,
                    source,
                    timestamp: None,
                    phase: Phase::Writing {
                        partial: partial_id,
                    },
                },
            );
            self.save(&records)?;
            let (original_bytes, newest_file) = build(&mut out)?;
            check_stop(cancel)?;
            out.sync_all()
                .map_err(|e| io_error("flush the verified ZIP", e))?;
            let timestamp = ArchiveTimestamp::choose(source_stamp, newest_file)?;
            set_verified_zip_metadata(&out, Some(timestamp))?;
            let partial =
                Stamp::for_file(&out).map_err(|e| io_error("identify the verified ZIP", e))?;
            sync_dir(&root)?;
            let holding = checked_holding(&root_path, &root, holding_path, subfolder, true)?
                .ok_or_else(|| reject("The archive holding directory could not be created"))?;
            ensure_vacant(&holding, subfolder)?;
            let holding_parent = identity(&holding)?;
            let row = records
                .get_mut(subfolder)
                .expect("archive intent was inserted");
            row.original.bytes = original_bytes;
            row.timestamp = Some(timestamp);
            row.phase = Phase::Verified {
                partial,
                holding_parent,
            };
            self.save(&records)?;

            ensure_vacant(&root, &names.final_name)?;
            if identity(&open_absolute_dir(&root_path)?)? != root_id
                || check_source(&root, subfolder)?.id != source
                || !entry(&root, &names.partial)?
                    .is_some_and(|item| item.is_file && item.stamp == partial)
                || identity(&open_absolute_dir(
                    holding_path.parent().expect("checked holding directory"),
                )?)? != holding_parent
            {
                return Err(reject("An archive path changed during preparation"));
            }
            check_stop(cancel)?;
            rename_exclusive(&root, subfolder, &holding, subfolder)?;
            moved = true;
            sync_dir(&root)?;
            sync_dir(&holding)?;
            if !entry(&holding, subfolder)?
                .is_some_and(|item| item.is_dir && item.stamp.id == source)
            {
                return Err(reject(
                    "The original changed while being moved into the holding directory",
                ));
            }
            if !entry(&root, &names.partial)?
                .is_some_and(|item| item.is_file && item.stamp == partial)
            {
                return Err(reject("The verified ZIP changed before publication"));
            }
            // Once the original moves, complete this short commit section. On an
            // error the journal lets the next startup finish or roll it back.
            rename_exclusive(&root, &names.partial, &root, &names.final_name)?;
            sync_dir(&root)?;
            if !entry(&root, &names.final_name)?
                .is_some_and(|item| item.is_file && item.stamp == partial)
            {
                return Err(reject("The verified ZIP changed during publication"));
            }
            records
                .get_mut(subfolder)
                .expect("archive intent was inserted")
                .phase = Phase::Completed;
            self.save(&records)
        })();
        if operation.is_err() && !moved {
            remove_partial(&root, &names.partial, partial_id)?;
            records.remove(subfolder);
            self.save(&records)?;
        }
        operation
    }
}

fn later_row<'a>(
    records: &'a Records,
    folder: &str,
) -> Result<(&'a Record, &'a LaterArchive), ManagerError> {
    let row = records
        .get(folder)
        .ok_or_else(|| reject("The pending archive is missing"))?;
    let Phase::Later(data) = &row.phase else {
        return Err(reject("The archive is already complete"));
    };
    Ok((row, data))
}

fn verified_later_root(row: &Record) -> Result<File, ManagerError> {
    let (path, root) = checked_root(&row.root)?;
    if path != row.root || identity(&root)? != row.root_id {
        return Err(reject(
            "The archive belongs to a different local folder or volume",
        ));
    }
    Ok(root)
}

struct Names {
    final_name: String,
    partial: String,
}

impl Names {
    fn new(subfolder: &str) -> Result<Self, ManagerError> {
        component(subfolder)?;
        Ok(Self {
            final_name: format!("{subfolder}.zip"),
            partial: format!("{subfolder}{ARCHIVE_PARTIAL_SUFFIX}"),
        })
    }
}

pub(crate) fn holding_folder(
    volume: &Path,
    chosen: Option<&Path>,
    collection: &str,
) -> Result<PathBuf, ManagerError> {
    component(collection)?;
    Ok(chosen
        .map(Path::to_path_buf)
        .unwrap_or_else(|| volume.join(HOLDING_FOLDER))
        .join(collection))
}

pub(crate) fn check_archive_paths(
    root: &Path,
    holding_folder: &Path,
    subfolder: &str,
) -> Result<PathBuf, ManagerError> {
    let names = Names::new(subfolder)?;
    let (root_path, root) = checked_root(root)?;
    check_source(&root, subfolder)?;
    ensure_vacant(&root, &names.final_name)?;
    ensure_vacant(&root, &names.partial)?;
    let holding = holding_folder.join(subfolder);
    if let Some(parent) = checked_holding(&root_path, &root, &holding, subfolder, false)? {
        ensure_vacant(&parent, subfolder)?;
    }
    Ok(holding)
}

fn checked_root(path: &Path) -> Result<(PathBuf, File), ManagerError> {
    let metadata =
        fs::symlink_metadata(path).map_err(|e| io_error("inspect the mapping folder", e))?;
    if !metadata.is_dir() {
        return Err(reject("The mapping folder must be an ordinary directory"));
    }
    let canonical = path
        .canonicalize()
        .map_err(|e| io_error("resolve the mapping folder", e))?;
    let root = open_absolute_dir(&canonical)?;
    let initial = Identity {
        device: metadata.dev(),
        inode: metadata.ino(),
    };
    if identity(&root)? != initial {
        return Err(reject(
            "The mapping folder changed while opening the archive paths",
        ));
    }
    Ok((canonical, root))
}

fn check_source(root: &File, name: &str) -> Result<Stamp, ManagerError> {
    let root_id = identity(root)?;
    let source = entry(root, name)?
        .filter(|item| item.is_dir)
        .ok_or_else(|| {
            reject(format!(
                "The archive source {name} is missing or is not an ordinary folder"
            ))
        })?;
    same_volume(root_id, source.stamp.id)?;
    Ok(source.stamp)
}

fn checked_holding(
    root_path: &Path,
    root: &File,
    holding: &Path,
    subfolder: &str,
    create: bool,
) -> Result<Option<File>, ManagerError> {
    let parent = holding
        .parent()
        .ok_or_else(|| reject("Invalid archive holding path"))?;
    let base = parent
        .parent()
        .ok_or_else(|| reject("Invalid archive holding path"))?;
    let collection = parent
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(|| reject("Invalid collection name in archive holding path"))?;
    component(collection)?;
    if holding.file_name().and_then(OsStr::to_str) != Some(subfolder)
        || holding.starts_with(root_path)
        || root_path.starts_with(base)
    {
        return Err(reject(
            "The archive holding folder must be outside the mapping folder",
        ));
    }
    let root_id = identity(root)?;
    let mut existing = parent;
    let mut missing = Vec::new();
    while let Err(error) = fs::symlink_metadata(existing) {
        if error.kind() != io::ErrorKind::NotFound {
            return Err(io_error("inspect an archive directory", error));
        }
        missing.push(
            existing
                .file_name()
                .ok_or_else(|| reject("Invalid archive holding path"))?,
        );
        existing = existing
            .parent()
            .ok_or_else(|| reject("Invalid archive holding path"))?;
    }
    let mut dir = open_absolute_dir(existing)?;
    let dir_id = identity(&dir)?;
    same_volume(root_id, dir_id)?;
    if dir_id == root_id {
        return Err(reject(
            "The archive holding folder overlaps the mapping folder",
        ));
    }
    if !writable(&dir)? {
        return Err(reject(format!(
            "The archive holding folder {} is not writable",
            parent.display()
        )));
    }
    if !create && !missing.is_empty() {
        return Ok(None);
    }
    for name in missing.into_iter().rev() {
        mkdir(&dir, name)?;
        sync_dir(&dir)?;
        dir = open_child_dir(&dir, name)?;
        same_volume(root_id, identity(&dir)?)?;
    }
    Ok(Some(dir))
}

fn same_volume(root: Identity, other: Identity) -> Result<(), ManagerError> {
    if root.device != other.device {
        return Err(reject(
            "The original can only be moved into holding on the same volume",
        ));
    }
    Ok(())
}

/// Estimated temporary space needed and free space observed on the archive volume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveSpace {
    pub required_bytes: u64,
    pub free_bytes: u64,
    pub volume_name: String,
}

impl ArchiveSpace {
    pub fn shortage(&self) -> Option<String> {
        (self.required_bytes > self.free_bytes).then(|| {
            format!(
                "Not enough space on {}: needs about {}, {} free.",
                self.volume_name,
                format_bytes(self.required_bytes),
                format_bytes(self.free_bytes)
            )
        })
    }
}

/// One safety margin covers the private ZIP and staging overhead for the batch.
pub fn archive_space_required(zip_bytes: u64) -> u64 {
    zip_bytes.saturating_add(SPACE_MARGIN)
}

pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1_000.0;
    const MB: f64 = 1_000_000.0;
    const GB: f64 = 1_000_000_000.0;
    const TB: f64 = 1_000_000_000_000.0;
    let b = bytes as f64;
    if b >= TB {
        format!("{:.2} TB", b / TB)
    } else if b >= GB {
        format!("{:.1} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

pub(crate) fn check_space(
    root: &Path,
    estimate: u64,
    volume_name: &str,
) -> Result<(), ManagerError> {
    let (space, _) = crate::platform::space_and_writability(root)
        .map_err(|e| io_error("check space for the archive", e))?;
    let budget = ArchiveSpace {
        required_bytes: archive_space_required(estimate),
        free_bytes: space.free_bytes,
        volume_name: volume_name.into(),
    };
    if let Some(reason) = budget.shortage() {
        return Err(reject(reason));
    }
    Ok(())
}

fn check_stop(cancel: &dyn Fn() -> bool) -> Result<(), ManagerError> {
    if cancel() {
        Err(reject("Stopped before moving the original folder"))
    } else {
        Ok(())
    }
}

fn component(name: &str) -> Result<(), ManagerError> {
    if name.is_empty() || matches!(name, "." | "..") || name.contains(['/', '\\', '\0', '\r', '\n'])
    {
        return Err(reject(format!("Unsafe archive name: {name:?}")));
    }
    Ok(())
}

fn cstr(name: &OsStr) -> Result<CString, ManagerError> {
    CString::new(name.as_bytes()).map_err(|_| path_rejected("A path component contains a NUL byte"))
}

pub(crate) fn open_absolute_dir(path: &Path) -> Result<File, ManagerError> {
    let mut components = path.components();
    if components.next() != Some(Component::RootDir) {
        return Err(path_rejected("Paths must be absolute"));
    }
    let mut dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open("/")
        .map_err(|e| path_io_error("open the filesystem root", e))?;
    for component in components {
        let Component::Normal(name) = component else {
            return Err(path_rejected("Paths must not contain traversal components"));
        };
        dir = open_child_dir(&dir, name)?;
    }
    Ok(dir)
}

pub(crate) fn open_child_dir(dir: &File, name: &OsStr) -> Result<File, ManagerError> {
    let name = cstr(name)?;
    // SAFETY: Valid, open directory descriptor and NUL-terminated single path component.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    file_from_fd(fd).map_err(|e| path_io_error("open the folder", e))
}

fn file_from_fd(fd: i32) -> io::Result<File> {
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: Successful open returned an owned descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn identity(file: &File) -> Result<Identity, ManagerError> {
    Identity::for_file(file).map_err(|e| io_error("identify an archive path", e))
}

fn entry(dir: &File, name: &str) -> Result<Option<Entry>, ManagerError> {
    path_entry(dir, OsStr::new(name))
}

#[allow(clippy::unnecessary_cast)] // libc field widths differ by target.
pub(crate) fn path_entry(dir: &File, name: &OsStr) -> Result<Option<Entry>, ManagerError> {
    let name = cstr(name)?;
    // SAFETY: Valid directory descriptor, NUL-terminated path, and writable stat buffer.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    let result = unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            &mut stat,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if result != 0 {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::NotFound {
            return Ok(None);
        }
        return Err(path_io_error("inspect the item", error));
    }
    let mode = stat.st_mode & libc::S_IFMT;
    Ok(Some(Entry {
        stamp: Stamp {
            // The underlying libc types differ across supported platforms.
            id: Identity {
                device: stat.st_dev as u64,
                inode: stat.st_ino as u64,
            },
            bytes: stat.st_size.max(0) as u64,
            modified_seconds: stat.st_mtime as i64,
            modified_nanos: stat.st_mtime_nsec as i64,
        },
        is_dir: mode == libc::S_IFDIR,
        is_file: mode == libc::S_IFREG,
    }))
}

fn replay_zip_metadata(
    dir: &File,
    name: &str,
    expected: Stamp,
    timestamp: Option<ArchiveTimestamp>,
) -> Result<(), ManagerError> {
    let name = cstr(OsStr::new(name))?;
    // SAFETY: Valid directory descriptor and a NUL-terminated single component.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    let zip = file_from_fd(fd).map_err(|e| io_error("open the verified archive", e))?;
    if !zip
        .metadata()
        .map_err(|e| io_error("inspect the verified archive", e))?
        .is_file()
        || Stamp::for_file(&zip).map_err(|e| io_error("identify the verified archive", e))?
            != expected
    {
        return Err(reject(
            "The verified archive changed before its metadata could be recovered",
        ));
    }
    set_verified_zip_metadata(&zip, timestamp)
}

fn set_verified_zip_metadata(
    file: &File,
    timestamp: Option<ArchiveTimestamp>,
) -> Result<(), ManagerError> {
    if let Some(timestamp) = timestamp {
        set_zip_date(file, timestamp)?;
    }
    // SAFETY: The descriptor is open on the verified ZIP.
    if unsafe { libc::fchmod(file.as_raw_fd(), 0o644) } != 0 {
        return Err(io_error(
            "set the verified archive permissions",
            io::Error::last_os_error(),
        ));
    }
    file.sync_all()
        .map_err(|error| io_error("flush the archive metadata", error))
}

fn set_zip_date(file: &File, timestamp: ArchiveTimestamp) -> Result<(), ManagerError> {
    #[cfg(target_os = "macos")]
    {
        use std::{
            fs::FileTimes,
            os::macos::fs::FileTimesExt,
            time::{Duration, UNIX_EPOCH},
        };
        let seconds = Duration::from_secs(timestamp.seconds.unsigned_abs());
        let time = if timestamp.seconds < 0 {
            UNIX_EPOCH.checked_sub(seconds)
        } else {
            UNIX_EPOCH.checked_add(seconds)
        };
        let date = time
            .and_then(|time| time.checked_add(Duration::from_nanos(u64::from(timestamp.nanos))))
            .ok_or_else(|| reject("The archive modification time is out of range"))?;
        if let Err(error) = file.set_times(FileTimes::new().set_created(date))
            && error.raw_os_error() != Some(libc::EOPNOTSUPP)
            && error.raw_os_error() != Some(libc::ENOTSUP)
        {
            return Err(io_error("set the archive creation date", error));
        }
    }
    let time = libc::timespec {
        tv_sec: timestamp.seconds as libc::time_t,
        tv_nsec: timestamp.nanos.into(),
    };
    // SAFETY: A valid file descriptor and two initialized timespecs.
    if unsafe { libc::futimens(file.as_raw_fd(), [time, time].as_ptr()) } != 0 {
        return Err(io_error(
            "set the archive modification and access dates",
            io::Error::last_os_error(),
        ));
    }
    Ok(())
}

fn ensure_vacant(dir: &File, name: &str) -> Result<(), ManagerError> {
    if entry(dir, name)?.is_some() {
        return Err(reject(format!(
            "An item named {name} already exists at an archive destination"
        )));
    }
    Ok(())
}

fn create_partial(dir: &File, name: &str) -> Result<File, ManagerError> {
    let name = cstr(OsStr::new(name))?;
    // SAFETY: Valid directory fd and NUL-terminated name. O_EXCL and O_NOFOLLOW protect other objects.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    file_from_fd(fd).map_err(|e| io_error("create the archive partial", e))
}

fn remove_partial(dir: &File, name: &str, expected: Identity) -> Result<(), ManagerError> {
    let Some(object) = entry(dir, name)? else {
        return Ok(());
    };
    if !object.is_file || object.stamp.id != expected {
        return Err(reject(
            "The archive partial changed ownership and was left in place",
        ));
    }
    let name = cstr(OsStr::new(name))?;
    // SAFETY: Valid directory descriptor and NUL-terminated path for the recorded partial.
    let result = unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) };
    if result != 0 {
        return Err(io_error(
            "remove the owned archive partial",
            io::Error::last_os_error(),
        ));
    }
    sync_dir(dir)
}

fn mkdir(dir: &File, name: &OsStr) -> Result<(), ManagerError> {
    let name = cstr(name)?;
    // SAFETY: Valid directory descriptor and NUL-terminated name.
    let result = unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o700) };
    if result != 0 {
        return Err(io_error(
            "create the archive holding directory",
            io::Error::last_os_error(),
        ));
    }
    Ok(())
}

fn writable(dir: &File) -> Result<bool, ManagerError> {
    // SAFETY: Valid directory descriptor and NUL-terminated path.
    let result = unsafe {
        libc::faccessat(
            dir.as_raw_fd(),
            c".".as_ptr(),
            libc::W_OK | libc::X_OK,
            libc::AT_EACCESS,
        )
    };
    if result == 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    if error.kind() == io::ErrorKind::PermissionDenied || error.raw_os_error() == Some(libc::EROFS)
    {
        return Ok(false);
    }
    Err(io_error("check holding directory permissions", error))
}

fn sync_dir(dir: &File) -> Result<(), ManagerError> {
    dir.sync_all()
        .map_err(|e| io_error("flush an archive directory", e))
}

pub(crate) fn rename_exclusive(
    source: &File,
    source_name: &str,
    target: &File,
    target_name: &str,
) -> Result<(), ManagerError> {
    let source_name = cstr(OsStr::new(source_name))?;
    let target_name = cstr(OsStr::new(target_name))?;
    // SAFETY: Both descriptors remain open and both single-component names are NUL-terminated.
    #[cfg(target_os = "macos")]
    let result = unsafe {
        libc::renameatx_np(
            source.as_raw_fd(),
            source_name.as_ptr(),
            target.as_raw_fd(),
            target_name.as_ptr(),
            libc::RENAME_EXCL,
        )
    };
    #[cfg(target_os = "linux")]
    let result = unsafe {
        libc::renameat2(
            source.as_raw_fd(),
            source_name.as_ptr(),
            target.as_raw_fd(),
            target_name.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let result = return Err(path_rejected(
        "This platform does not support exclusive renames",
    ));
    if result != 0 {
        return Err(path_io_error(
            "move the item without replacing existing data",
            io::Error::last_os_error(),
        ));
    }
    Ok(())
}

fn path_rejected(cause: impl Into<String>) -> ManagerError {
    ManagerError::PreflightRejected {
        cause: cause.into(),
        next_step: "Check folder access and permissions, then try again.".to_owned(),
    }
}

fn path_io_error(action: &str, error: io::Error) -> ManagerError {
    path_rejected(format!("Could not {action}: {error}"))
}

fn reject(cause: impl Into<String>) -> ManagerError {
    ManagerError::PreflightRejected {
        cause: cause.into(),
        next_step: NEXT_STEP.to_owned(),
    }
}

fn io_error(action: &str, error: io::Error) -> ManagerError {
    reject(format!("Could not {action}: {error}"))
}
