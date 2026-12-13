//! Archive later uses the exclusion migration's worker claim and paired-tree
//! checks. The archive journal, rather than sync history, owns the cutover.

use sync_core::archive::{ArchiveCandidate, archive_candidate, archive_input_fingerprint};
use sync_core::validation::canonical_case_fold;

use super::*;
use crate::archive_transaction::{ArchiveMoveFile, ArchiveRepairProof, PendingLaterArchive};
use crate::archive_writer::{
    archive_digest, source_content_digests, verify_source_contents, verify_zip_contents,
};
use crate::launcher::EngineMetadata;

pub(in crate::manager) const ARCHIVE_HOLD: &str = "archive_later";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveLaterReview {
    pub mapping_id: MappingId,
    pub candidate: ArchiveCandidate,
    pub holding_path: PathBuf,
    chosen_root: Option<PathBuf>,
    generation: GenerationId,
    fingerprint: String,
    original_bytes: u64,
    pub name_repairs: Vec<NameRename>,
    pub space: crate::ArchiveSpace,
}

fn archive_error(cause: impl Into<String>) -> ManagerError {
    ManagerError::PreflightRejected {
        cause: cause.into(),
        next_step: "Review the folder and try again.".into(),
    }
}

fn changed(folder: &str) -> ManagerError {
    archive_error(format!(
        "{folder} changed while it was being archived — nothing was changed"
    ))
}

fn archive_io(error: io::Error) -> ManagerError {
    archive_error(format!("Could not read or write the archive: {error}"))
}

fn zip_error(folder: &str, error: io::Error) -> ManagerError {
    match error.kind() {
        io::ErrorKind::InvalidData | io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => {
            changed(folder)
        }
        _ => archive_io(error),
    }
}

pub(in crate::manager) fn pending_archive(
    state: &Path,
    id: &MappingId,
) -> Result<bool, ManagerError> {
    Ok(ArchiveJournal::new(state, id).pending_later()?.is_some())
}

pub(in crate::manager) fn resume_archive_kind(
    state: &Path,
    id: &MappingId,
) -> Result<Option<QueuedJobKind>, ManagerError> {
    Ok(ArchiveJournal::new(state, id)
        .pending_later()?
        .map(|archive| {
            QueuedJobKind::FilterChange(FilterJob::Archive {
                restore: archive.data.restoring,
            })
        }))
}

fn eligible(
    guard: &SharedState,
    mapping: &MappingRecord,
) -> Result<ArchiveSuggestionScope, ManagerError> {
    let scope = archive_suggestion_scope(mapping)?;
    if mapping.state.intent != Intent::Enabled
        || !mapping.scheduling_enabled
        || mapping.last_run_outcome != Some(RunOutcome::Success)
        || mapping.unreviewed_conflict_run_id.is_some()
        || !guard
            .store
            .list_open_recovery_cases(&mapping.id)?
            .is_empty()
        || !matches!(
            mapping.remote_endpoint_kind.as_str(),
            "drive_remote" | "local_dir"
        )
    {
        return Err(archive_error(
            "Sync this folder successfully before archiving it.",
        ));
    }
    Ok(scope)
}

fn local_review(
    inner: &ManagerInner,
    mapping: &MappingRecord,
    mappings: &[MappingRecord],
    generation: &GenerationRecord,
    folder: &str,
    chosen: Option<&Path>,
    control: &ProcessControl,
) -> Result<ArchiveLaterReview, ManagerError> {
    check_preview_cancellation(control)?;
    if folder.is_empty()
        || matches!(folder, "." | "..")
        || folder.chars().any(char::is_control)
        || folder.contains(['/', '\\'])
    {
        return Err(archive_error("Choose a top-level folder to archive."));
    }
    let observation = observe_binding(inner.volume_probe.as_ref(), &mapping.local_binding);
    let volume = observation.check(&mapping.id, &mapping.local_binding)?;
    let root = &generation.config.path1;
    let holding = holding_folder(
        &volume.mount_path,
        chosen,
        collection_name(&mapping.collection),
    )?;
    let layout = LayoutCandidate {
        mapping_id: &mapping.id,
        local_binding: &mapping.local_binding,
        remote_endpoint: RemoteEndpoint::from_db_cols(
            &mapping.remote_endpoint_kind,
            &mapping.remote_endpoint_value,
        )?,
        local_recovery_root: mapping.local_recovery_root.clone(),
        cloud_recovery_path: &mapping.cloud_recovery_path,
    };
    validate_archive_layout(inner, &holding, chosen, volume, &layout, mappings)?;
    for old in &mapping.previous_local_recovery_roots {
        if paths_overlap(
            &resolve_archive_layout_path(&holding)?,
            &resolve_archive_layout_path(old)?,
        ) {
            return Err(archive_error(
                "The archived originals folder overlaps an earlier Recovery folder.",
            ));
        }
    }
    let journal = setup_archive_journal(&inner.state_dir, mapping);
    if journal
        .originals()?
        .iter()
        .any(|original| original.subfolder == folder)
    {
        return Err(archive_error("This folder has already been archived."));
    }
    let filters = &generation.config.effective_filters;
    let output =
        crate::archive_setup::check_archive_selection(root, &holding, folder, filters, &[], None)?;
    let names = list_local_endpoint(root, &mut |_| check_preview_cancellation(control))?
        .local_rename_inventory(&mapping.collection, filters, true, None)?;
    let prefix = format!("{folder}/");
    let name_repairs: Vec<_> = names
        .name_renames
        .into_iter()
        .filter(|repair| repair.from.starts_with(&prefix))
        .collect();
    let repairs = ArchiveNameRepairs::for_folder(folder, &name_repairs);
    let inputs = archive_inputs_with_repairs(root, folder, filters, &repairs, &|| {
        control.check().is_err()
    })?;
    let (candidate, fingerprint) =
        review_inputs(folder, &inputs, inner.clock.now_utc().timestamp())?;
    Ok(ArchiveLaterReview {
        mapping_id: mapping.id.clone(),
        candidate,
        holding_path: output,
        chosen_root: chosen.map(Path::to_path_buf),
        generation: generation.id.clone(),
        fingerprint,
        original_bytes: inputs.original_bytes,
        name_repairs,
        space: crate::ArchiveSpace {
            required_bytes: crate::archive_space_required(estimated_zip_size(&inputs.files)),
            free_bytes: volume.space.free_bytes,
            volume_name: volume.display_name.clone(),
        },
    })
}

fn review_inputs(
    folder: &str,
    inputs: &crate::archive_setup::ArchiveInputs,
    now: i64,
) -> Result<(ArchiveCandidate, String), ManagerError> {
    let latest = inputs
        .files
        .iter()
        .map(|file| file.modified_secs)
        .max()
        .ok_or_else(|| archive_error("This folder has no included files to archive."))?;
    let bytes = inputs
        .files
        .iter()
        .map(|file| file.size)
        .fold(0, u64::saturating_add);
    Ok((
        archive_candidate(
            folder.to_owned(),
            inputs.files.len() as u64,
            bytes,
            latest,
            now,
        ),
        archive_input_fingerprint(&inputs.files, inputs.original_bytes),
    ))
}

impl SyncManager {
    pub fn preview_archive_later(
        &self,
        id: &MappingId,
        folder: &str,
        chosen: Option<&Path>,
    ) -> Result<ArchiveLaterReview, ManagerError> {
        self.preview_archive_later_controlled(id, folder, chosen, &ProcessControl::default())
    }

    pub fn preview_archive_later_controlled(
        &self,
        id: &MappingId,
        folder: &str,
        chosen: Option<&Path>,
        control: &ProcessControl,
    ) -> Result<ArchiveLaterReview, ManagerError> {
        let (mapping, generation, mappings) = {
            let guard = self.inner.state.lock().unwrap();
            let mapping = lookup_mapping(&guard.store, id)?;
            eligible(&guard, &mapping)?;
            let generation = active_generation(&guard.store, &mapping)?
                .ok_or_else(|| archive_error("The sync setup is missing."))?;
            (mapping, generation, guard.store.list_mappings()?)
        };
        local_review(
            &self.inner,
            &mapping,
            &mappings,
            &generation,
            folder,
            chosen.or(mapping.archived_originals_root.as_deref()),
            control,
        )
    }

    pub fn archive_later(
        &self,
        review: ArchiveLaterReview,
    ) -> Result<CommandAcceptance, ManagerError> {
        let mut guard = self.inner.state.lock().unwrap();
        require_current_engine(&self.inner, &mut guard)?;
        let mapping = lookup_mapping(&guard.store, &review.mapping_id)?;
        let scope = eligible(&guard, &mapping)?;
        if scope.generation != review.generation || guard.filter_change_running(&mapping.id) {
            return Err(archive_error(
                "The folder setup changed. Review it again before archiving.",
            ));
        }
        if guard.shutdown
            || guard.storage_blocked_mappings.contains(&mapping.id)
            || find_blocking_global_orphan(&guard.store, self.inner.process_inspector.as_ref())?
                .is_some()
        {
            return Err(archive_error(
                "Finish the earlier sync or recovery before archiving.",
            ));
        }
        let journal = setup_archive_journal(&self.inner.state_dir, &mapping);
        journal.record_later(
            &mapping.local_binding.resolved_path(),
            ArchivedOriginal {
                subfolder: review.candidate.name,
                path: review.holding_path,
                bytes: review.original_bytes,
                present: false,
            },
            review.generation,
            review.chosen_root,
            review.fingerprint,
        )?;
        queue(
            &self.inner,
            &mut guard,
            mapping,
            FilterJob::Archive { restore: false },
        )
    }

    pub fn restore_archive_later(&self, id: &MappingId) -> Result<CommandAcceptance, ManagerError> {
        let mut guard = self.inner.state.lock().unwrap();
        require_current_engine(&self.inner, &mut guard)?;
        let mapping = lookup_mapping(&guard.store, id)?;
        if mapping.state.execution != Execution::Idle
            || guard.filter_change_running(id)
            || !guard
                .store
                .list_open_recovery_cases(id)?
                .iter()
                .any(|case| case.reason_kind == ARCHIVE_HOLD)
        {
            return Err(archive_error(
                "There is no stopped archive move to put back.",
            ));
        }
        let journal = setup_archive_journal(&self.inner.state_dir, &mapping);
        let pending = journal
            .pending_later()?
            .ok_or_else(|| archive_error("The archive journal is missing."))?;
        journal.update_later(&pending.original.subfolder, |data| data.restoring = true)?;
        queue(
            &self.inner,
            &mut guard,
            mapping,
            FilterJob::Archive { restore: true },
        )
    }

    pub fn finish_archive_later(&self, id: &MappingId) -> Result<CommandAcceptance, ManagerError> {
        let mut guard = self.inner.state.lock().unwrap();
        let mapping = lookup_mapping(&guard.store, id)?;
        if mapping.state.execution != Execution::Idle
            || !guard
                .store
                .list_open_recovery_cases(id)?
                .iter()
                .any(|case| case.reason_kind == ARCHIVE_HOLD)
        {
            return Err(archive_error("There is no archive waiting for recovery."));
        }
        let journal = setup_archive_journal(&self.inner.state_dir, &mapping);
        let pending = current_pending(&journal)?;
        journal.update_later(&pending.original.subfolder, |data| data.restoring = false)?;
        queue(
            &self.inner,
            &mut guard,
            mapping,
            FilterJob::Archive { restore: false },
        )
    }
}

struct ArchiveRemote<'a> {
    request: &'a LsJsonRequest,
    runner: &'a dyn ProcessRunner,
    data: String,
}

impl ArchiveRemote<'_> {
    fn list(&self, path: &str, depth_one: bool) -> Result<Vec<LsJsonEntry>, ManagerError> {
        let entries = self
            .request
            .list_archive_inventory(path, depth_one, self.runner)
            .map_err(|error| drive_error(error.into()))?;
        let names = entries.iter().map(|entry| &entry.path).collect::<Vec<_>>();
        if let Some(finding) = sync_core::validate_names(&names).into_iter().next() {
            return Err(archive_error(finding.cause));
        }
        Ok(entries)
    }

    fn object_id(&self, root: &str, entry: &LsJsonEntry) -> Result<String, ManagerError> {
        if self.request.is_drive() {
            let id = entry.id.as_deref().unwrap_or("");
            validate_drive_folder_id(id).map_err(|_| {
                archive_error(format!(
                    "{} is a shortcut or has no verified Drive identity.",
                    entry.path
                ))
            })?;
            if entry.orig_id.as_deref().is_some_and(|orig| orig != id) {
                return Err(archive_error(format!("{} is a shortcut.", entry.path)));
            }
            return Ok(id.to_owned());
        }
        let meta = fs::symlink_metadata(Path::new(root).join(&entry.path)).map_err(archive_io)?;
        if !(meta.is_file() || meta.is_dir()) {
            return Err(archive_error(format!(
                "{} is not an ordinary file or folder.",
                entry.path
            )));
        }
        Ok(format!("{}:{}", meta.dev(), meta.ino()))
    }

    fn file(
        &self,
        root: &str,
        entry: &LsJsonEntry,
        path: String,
    ) -> Result<ArchiveMoveFile, ManagerError> {
        let sha256 = entry.hashes.iter().find_map(|(name, hash)| {
            (name == "sha256" && hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
                .then(|| hash.to_ascii_lowercase())
        }).ok_or_else(|| archive_error(format!(
            "{path} is a Google document, shortcut, or file whose contents could not be verified."
        )))?;
        Ok(ArchiveMoveFile {
            path,
            id: self.object_id(root, entry)?,
            sha256,
        })
    }

    fn named(&self, root: &str, name: &str) -> Result<Option<LsJsonEntry>, ManagerError> {
        let key = canonical_case_fold(name);
        let mut named = self
            .list(root, true)?
            .into_iter()
            .filter(|entry| canonical_case_fold(&entry.path) == key);
        match named.next() {
            Some(entry) if entry.path == name && named.next().is_none() => Ok(Some(entry)),
            Some(_) => Err(archive_error(format!(
                "More than one item could match {name}."
            ))),
            None => Ok(None),
        }
    }

    fn folder_files(
        &self,
        root: &str,
        folder: &str,
    ) -> Result<BTreeMap<String, ArchiveMoveFile>, ManagerError> {
        let Some(entry) = self.named(root, folder)? else {
            return Ok(BTreeMap::new());
        };
        if !entry.is_dir {
            return Err(archive_error(format!("{folder} is no longer a folder.")));
        }
        self.object_id(root, &entry)?;
        let subtree = format!("{root}/{folder}");
        let mut files = BTreeMap::new();
        for entry in self.list(&subtree, false)? {
            if entry.is_dir {
                self.object_id(&subtree, &entry)?;
            } else {
                let path = format!("{folder}/{}", entry.path);
                files.insert(path.clone(), self.file(&subtree, &entry, path)?);
            }
        }
        Ok(files)
    }

    /// Read-only evidence for a catch-up that stopped between repairing local
    /// names and reconciling the peer. Validate the projected namespace before
    /// accepting the two inventories as versions of the same reviewed tree.
    fn repair_hashes(
        &self,
        folder: &str,
        projection: &ArchiveNameRepairs<'_>,
    ) -> Result<BTreeMap<String, String>, ManagerError> {
        let subtree = format!("{}/{folder}", self.data);
        let entries = self
            .request
            .list_archive_inventory(&subtree, false, self.runner)
            .map_err(|error| drive_error(error.into()))?;
        let paths: Vec<_> = entries
            .iter()
            .map(|entry| projection.path(format!("{folder}/{}", entry.path)))
            .collect();
        if let Some(finding) = sync_core::validate_names(&paths).into_iter().next() {
            return Err(archive_error(finding.cause));
        }
        let mut hashes = BTreeMap::new();
        for (entry, path) in entries.iter().zip(paths) {
            if entry.is_dir {
                self.object_id(&subtree, entry)?;
            } else {
                let file = self.file(&subtree, entry, path)?;
                hashes.insert(file.path, file.sha256);
            }
        }
        Ok(hashes)
    }
}

fn projected_local_hashes(
    migration: &Migration<'_>,
    pending: &PendingLaterArchive,
    generation: &GenerationRecord,
    repairs: &[NameRename],
) -> Result<BTreeMap<String, String>, ManagerError> {
    let folder = &pending.original.subfolder;
    let projection = ArchiveNameRepairs::for_folder(folder, repairs);
    let cancelled = || migration.control.check().is_err();
    let inputs = archive_inputs(
        &pending.root,
        folder,
        &generation.config.effective_filters,
        &cancelled,
    )?;
    let original = source_content_digests(&pending.root, &inputs.files, cancelled)
        .map_err(|error| zip_error(folder, error))?;
    let mut hashes = BTreeMap::new();
    for (path, digest) in original {
        if hashes.insert(projection.path(path), digest).is_some() {
            return Err(archive_error(
                "Name repairs would give two files the same archive path.",
            ));
        }
    }
    Ok(hashes)
}

fn require_fresh_drive(
    migration: &Migration<'_>,
    drive: Option<&LockedDrive<'_>>,
    prior: Option<i64>,
) -> Result<Option<i64>, ManagerError> {
    let Some(drive) = drive else { return Ok(None) };
    let version = change_detection::observe_remote(migration.inner, drive, migration.mapping_id)
        .ok_or_else(|| {
            archive_error(
                "FolderSync couldn’t confirm that Google Drive is up to date. Sync and try again.",
            )
        })?;
    if prior.is_some_and(|prior| prior != version) {
        return Err(archive_error(
            "Google Drive changed while checking this folder. Sync and try again.",
        ));
    }
    Ok(Some(version))
}

fn original_move_run(
    migration: &Migration<'_>,
    pending: &PendingLaterArchive,
) -> Result<Option<RunRecord>, ManagerError> {
    let Some(id) = &pending.data.move_run else {
        return Ok(None);
    };
    let guard = migration.inner.state.lock().unwrap();
    let run = guard
        .store
        .get_run(id)?
        .filter(|run| {
            run.mapping_id == *migration.mapping_id
                && run.generation_id == pending.data.generation
                && run.mode == "archive_move"
        })
        .ok_or_else(|| archive_error("The original archive move record is missing."))?;
    Ok(Some(run))
}

fn recovery_path<'a>(
    run: &'a RunRecord,
    drive: Option<&LockedDrive<'_>>,
) -> Result<&'a str, ManagerError> {
    if let Some(drive) = drive {
        run.backup_dir2
            .strip_prefix(&format!("{}:", drive.request.remote_name()))
            .ok_or_else(|| archive_error("The cloud Recovery location changed."))
    } else {
        Ok(&run.backup_dir2)
    }
}

fn current_pending(journal: &ArchiveJournal) -> Result<PendingLaterArchive, ManagerError> {
    journal
        .pending_later()?
        .ok_or_else(|| archive_error("The archive journal is missing."))
}

/// Returns the current exact paths and the Recovery digest used to verify a
/// reverse move. A changed revision is allowed only when restoring its ID.
fn plan_moves(
    pending: &PendingLaterArchive,
    live: &BTreeMap<String, ArchiveMoveFile>,
    recovered: &BTreeMap<String, ArchiveMoveFile>,
    restore: bool,
) -> Result<BTreeMap<String, String>, ManagerError> {
    let mut moves = BTreeMap::new();
    let mut mismatched = Vec::new();
    let allowed: BTreeSet<_> = pending
        .data
        .files
        .iter()
        .map(|file| file.path.as_str())
        .collect();
    if let Some(extra) = recovered
        .keys()
        .find(|path| !allowed.contains(path.as_str()))
    {
        return Err(archive_error(format!(
            "An unexpected item appeared in Recovery: {extra}"
        )));
    }
    if !restore && let Some(extra) = live.keys().find(|path| !allowed.contains(path.as_str())) {
        return Err(archive_error(format!(
            "An unlisted file remains in Google Drive: {extra}"
        )));
    }
    for file in &pending.data.files {
        let matches = |entry: &ArchiveMoveFile| {
            entry.id == file.id && (restore || entry.sha256 == file.sha256)
        };
        match (live.get(&file.path), recovered.get(&file.path)) {
            (Some(entry), None) if matches(entry) => {
                if !restore {
                    moves.insert(file.path.clone(), entry.sha256.clone());
                }
            }
            (None, Some(entry)) if matches(entry) => {
                if restore {
                    moves.insert(file.path.clone(), entry.sha256.clone());
                }
            }
            _ => mismatched.push(file.path.as_str()),
        }
    }
    if mismatched.is_empty() {
        Ok(moves)
    } else {
        Err(archive_error(format!(
            "Archive copies could not be verified for {}. Any files moved into Recovery were kept there.",
            mismatched.join(", ")
        )))
    }
}

struct ArchiveRunner<'a> {
    migration: &'a Migration<'a>,
    runner: &'a dyn ProcessRunner,
    request: &'a LsJsonRequest,
    run: &'a RunRecord,
}

impl ProcessRunner for ArchiveRunner<'_> {
    fn spawn(&self, spec: &ProcessSpec, options: SpawnOptions) -> Result<RunHandle, ProcessError> {
        let inner = self.migration.inner;
        let guard = inner.state.lock().unwrap();
        self.migration.control.check()?;
        if launch_cancelled(&guard, &self.run.id) {
            return Err(ProcessError::Canceled);
        }
        let mut spec = spec.clone();
        spec.args
            .extend(["--cache-dir".into(), self.run.run_dir.as_os_str().into()]);
        let handle = self.runner.spawn(&spec, options)?;
        let engine: EngineMetadata = self.request.engine().into();
        if let Err(error) =
            guard
                .store
                .update_run_child_identity(&self.run.id, handle.identity(), &engine)
        {
            drop(guard);
            let _ = handle.stop_handle().force_stop(Duration::ZERO);
            let _ = handle.wait();
            return Err(ProcessError::Spawn {
                program: spec.program,
                source: io::Error::other(error),
            });
        }
        Ok(handle)
    }
}

fn exact_move(
    migration: &Migration<'_>,
    remote: &ArchiveRemote<'_>,
    prepared: &PreparedRun,
    source: &str,
    target: &str,
    paths: impl Iterator<Item = String>,
) -> Result<(), ManagerError> {
    let paths = paths.collect::<Vec<_>>();
    if paths.is_empty() {
        return Ok(());
    }
    for path in &paths {
        if path.chars().any(char::is_control)
            || path
                .split('/')
                .any(|p| p.is_empty() || matches!(p, "." | ".."))
        {
            return Err(archive_error("One archive path cannot be moved safely."));
        }
    }
    let list = prepared
        .run
        .run_dir
        .join(format!("archive-{}.txt", Uuid::new_v4()));
    write_private_file_under(
        "exact archive move list",
        &migration.inner.state_dir,
        &list,
        format!("{}\n", paths.join("\n")).as_bytes(),
    )?;
    let runner = ArchiveRunner {
        migration,
        runner: remote.runner,
        request: remote.request,
        run: &prepared.run,
    };
    remote
        .request
        .move_files(
            source,
            target,
            &list,
            prepared.plan.bandwidth_limit_mib_s,
            &runner,
        )
        .map_err(|err| drive_error(err.into()))
}

fn move_originals(
    migration: &Migration<'_>,
    remote: &ArchiveRemote<'_>,
    journal: &ArchiveJournal,
    pending: &PendingLaterArchive,
    prepared: &PreparedRun,
    recovery: &str,
    restore: bool,
) -> Result<(), ManagerError> {
    let folder = &pending.original.subfolder;
    let parent = recovery
        .rsplit_once('/')
        .map(|(root, _)| root)
        .ok_or_else(|| archive_error("Invalid archive Recovery location."))?;
    let name = recovery.rsplit('/').next().expect("checked recovery");
    remote
        .request
        .mkdir(parent, remote.runner)
        .map_err(|error| drive_error(error.into()))?;
    if let Some(entry) = remote.named(parent, name)? {
        let id = remote.object_id(parent, &entry)?;
        if !entry.is_dir
            || pending
                .data
                .recovery_id
                .as_ref()
                .is_some_and(|saved| *saved != id)
            || (pending.data.recovery_id.is_none() && !remote.list(recovery, true)?.is_empty())
        {
            return Err(archive_error(
                "The archive Recovery folder could not be identified.",
            ));
        }
        if pending.data.recovery_id.is_none() {
            journal.update_later(folder, |data| data.recovery_id = Some(id))?;
        }
    } else if pending.data.recovery_id.is_some() || restore {
        return Err(archive_error(
            "The original archive Recovery folder is missing.",
        ));
    } else {
        remote
            .request
            .mkdir(recovery, remote.runner)
            .map_err(|error| drive_error(error.into()))?;
        let created = remote
            .named(parent, name)?
            .filter(|entry| entry.is_dir)
            .ok_or_else(|| archive_error("Could not identify the archive Recovery folder."))?;
        let id = remote.object_id(parent, &created)?;
        journal.update_later(folder, |data| data.recovery_id = Some(id))?;
    }
    let live = remote.folder_files(&remote.data, folder)?;
    let recovered = remote.folder_files(recovery, folder)?;
    let moves = plan_moves(pending, &live, &recovered, restore)?;
    let (source, target) = if restore {
        (recovery, remote.data.as_str())
    } else {
        (remote.data.as_str(), recovery)
    };
    let transfer = exact_move(
        migration,
        remote,
        prepared,
        source,
        target,
        moves.keys().cloned(),
    );
    migration.check_cancelled()?;
    let live_after = remote.folder_files(&remote.data, folder)?;
    let recovered_after = remote.folder_files(recovery, folder)?;
    let remaining = plan_moves(pending, &live_after, &recovered_after, restore)?;
    if let Some(path) = remaining.keys().next() {
        return Err(archive_error(format!(
            "The archive move did not finish for {path}."
        )));
    }
    transfer?;
    if restore {
        for (path, digest) in moves {
            if live_after
                .get(&path)
                .is_none_or(|file| file.sha256 != digest)
            {
                return Err(archive_error(format!(
                    "The returned bytes could not be verified for {path}."
                )));
            }
        }
    } else {
        journal.update_later(folder, |data| data.remote_verified = true)?;
    }
    Ok(())
}

fn publish_cloud_zip(
    migration: &Migration<'_>,
    remote: &ArchiveRemote<'_>,
    journal: &ArchiveJournal,
    pending: &PendingLaterArchive,
    prepared: &PreparedRun,
    recovery: &str,
    zip: &Path,
) -> Result<(), ManagerError> {
    let folder = &pending.original.subfolder;
    let name = format!("{folder}.zip");
    let sha256 = pending
        .data
        .zip_sha256
        .as_deref()
        .ok_or_else(|| archive_error("No verified ZIP."))?;
    let read = |root| -> Result<Option<ArchiveMoveFile>, ManagerError> {
        let Some(entry) = remote.named(root, &name)? else {
            return Ok(None);
        };
        if entry.is_dir {
            return Err(archive_error(format!(
                "A folder named {name} already exists."
            )));
        }
        let file = remote.file(root, &entry, name.clone())?;
        if file.sha256 != sha256 {
            return Err(archive_error(format!(
                "{name} already exists with different contents."
            )));
        }
        Ok(Some(file))
    };
    if let Some(file) = read(&remote.data)? {
        if pending.data.remote_zip_id.as_ref() == Some(&file.id) {
            return Ok(());
        }
        return Err(archive_error(format!(
            "{name} already exists in Google Drive."
        )));
    }
    let staging = format!("{recovery}/.foldersync-zip");
    remote
        .request
        .mkdir(&staging, remote.runner)
        .map_err(|error| drive_error(error.into()))?;
    let runner = ArchiveRunner {
        migration,
        request: remote.request,
        runner: remote.runner,
        run: &prepared.run,
    };
    remote
        .request
        .stage_archive(
            zip,
            &format!("{staging}/{name}"),
            prepared.plan.bandwidth_limit_mib_s,
            &runner,
        )
        .map_err(|error| drive_error(error.into()))?;
    let staged = read(&staging)?
        .ok_or_else(|| archive_error("The staged Google Drive ZIP could not be verified."))?;
    if pending
        .data
        .remote_zip_id
        .as_ref()
        .is_some_and(|id| *id != staged.id)
    {
        return Err(archive_error("The staged Drive ZIP changed."));
    }
    journal.update_later(folder, |data| data.remote_zip_id = Some(staged.id.clone()))?;
    exact_move(
        migration,
        remote,
        prepared,
        &staging,
        &remote.data,
        std::iter::once(name.clone()),
    )?;
    let final_zip = read(&remote.data)?;
    if read(&staging)?.is_some() || final_zip.is_none_or(|file| file.id != staged.id) {
        return Err(archive_error(format!(
            "FolderSync could not verify the published {name}."
        )));
    }
    Ok(())
}

fn stage_local_zip(
    migration: &Migration<'_>,
    journal: &ArchiveJournal,
    pending: &PendingLaterArchive,
    generation: &GenerationRecord,
    remote: &ArchiveRemote<'_>,
) -> Result<(), ManagerError> {
    let folder = &pending.original.subfolder;
    let zip_name = format!("{folder}.zip");
    if remote.named(&remote.data, &zip_name)?.is_some() {
        return Err(archive_error(format!(
            "{zip_name} already exists in Google Drive."
        )));
    }
    let inputs = archive_inputs(
        &pending.root,
        folder,
        &generation.config.effective_filters,
        &|| migration.control.check().is_err(),
    )?;
    if review_inputs(folder, &inputs, migration.inner.clock.now_utc().timestamp())?.1
        != pending.data.fingerprint
    {
        return Err(changed(folder));
    }
    let drive_files = remote.folder_files(&remote.data, folder)?;
    let selected: BTreeSet<_> = inputs.files.iter().map(|file| file.path.as_str()).collect();
    let drive_names: BTreeSet<_> = drive_files.keys().map(String::as_str).collect();
    if drive_names != selected {
        let path = drive_names
            .symmetric_difference(&selected)
            .next()
            .expect("different sets");
        return Err(archive_error(format!(
            "{path} is excluded, missing, or unsupported. It will stay in place. Sync and review the folder before archiving."
        )));
    }
    let hashes: BTreeMap<_, _> = drive_files
        .iter()
        .map(|(path, file)| (path.clone(), file.sha256.clone()))
        .collect();
    if pending
        .data
        .repair_proof
        .as_ref()
        .is_some_and(|proof| proof.hashes != hashes)
    {
        return Err(archive_error(format!(
            "{folder} changed during name repair. Review it again before archiving."
        )));
    }
    {
        let mut guard = migration.inner.state.lock().unwrap();
        migration.check_cancelled()?;
        guard.archive_progress = Some(ArchiveStatus {
            mapping_id: migration.mapping_id.clone(),
            folder: folder.clone(),
            state: ArchiveState::Creating {
                bytes: 0,
                total: inputs
                    .files
                    .iter()
                    .map(|file| file.size)
                    .fold(0, u64::saturating_add),
            },
            holding_path: None,
            original_bytes: None,
        });
        publish_updated_snapshot(migration.inner, &mut guard)?;
    }
    let cancel_io = |_: u64| migration.control.check().map_err(io::Error::other);
    journal.update_later(folder, |data| data.original_files = inputs.original_files)?;
    journal.stage_later(
        folder,
        estimated_zip_size(&inputs.files),
        drive_files.into_values().collect(),
        &|| migration.control.check().is_err(),
        |out| {
            write_zip(&pending.root, &inputs.files, &mut *out, cancel_io)
                .map_err(|error| zip_error(folder, error))?;
            verify_zip_contents(&mut *out, &inputs.files, Some(&hashes), cancel_io)
                .map_err(|error| zip_error(folder, error))?;
            let after = archive_inputs(
                &pending.root,
                folder,
                &generation.config.effective_filters,
                &|| migration.control.check().is_err(),
            )?;
            if after != inputs {
                return Err(changed(folder));
            }
            out.rewind().map_err(archive_io)?;
            archive_digest(out, || migration.control.check().is_err()).map_err(archive_io)
        },
    )
}

fn preserve_returned_zip(
    migration: &Migration<'_>,
    remote: &ArchiveRemote<'_>,
    pending: &PendingLaterArchive,
    prepared: &PreparedRun,
    recovery: &str,
) -> Result<(), ManagerError> {
    let Some(saved_id) = &pending.data.remote_zip_id else {
        return Ok(());
    };
    let name = format!("{}.zip", pending.original.subfolder);
    let Some(entry) = remote.named(&remote.data, &name)? else {
        return Ok(());
    };
    if entry.is_dir || &remote.object_id(&remote.data, &entry)? != saved_id {
        // A different, independently created item is outside the restore.
        return Ok(());
    }
    let file = remote.file(&remote.data, &entry, name.clone())?;
    let staging = format!("{recovery}/.foldersync-zip");
    if remote.named(&staging, &name)?.is_some() {
        return Err(archive_error(
            "There is already a ZIP in the archive's private Recovery folder.",
        ));
    }
    exact_move(
        migration,
        remote,
        prepared,
        &remote.data,
        &staging,
        std::iter::once(name.clone()),
    )?;
    let returned = remote
        .named(&staging, &name)?
        .ok_or_else(|| archive_error("Could not verify the preserved ZIP."))?;
    let returned = remote.file(&staging, &returned, name.clone())?;
    if returned.id != file.id
        || returned.sha256 != file.sha256
        || remote.named(&remote.data, &name)?.is_some_and(|entry| {
            remote
                .object_id(&remote.data, &entry)
                .is_ok_and(|id| id == *saved_id)
        })
    {
        return Err(archive_error(
            "The ZIP changed while restoring. Review the copies in Recovery.",
        ));
    }
    Ok(())
}

fn complete_move_run(
    migration: &Migration<'_>,
    mut run: RunRecord,
    result: &Result<(), ManagerError>,
) -> Result<(), ManagerError> {
    let stopped = migration.control.check().is_err();
    run.finished_at = Some(migration.inner.clock.now_rfc3339());
    run.status = if stopped {
        "stopped"
    } else if result.is_ok() {
        "completed"
    } else {
        "failed"
    }
    .into();
    run.outcome_kind = Some(
        if stopped {
            "stopped"
        } else if result.is_ok() {
            "success"
        } else {
            "archive_failed"
        }
        .into(),
    );
    run.last_verified_phase = if result.is_ok() {
        "archive_move_verified"
    } else {
        "archive_move_pending"
    }
    .into();
    run.outcome_detail = result.as_ref().err().map(ManagerError::cause);
    let mut guard = migration.inner.state.lock().unwrap();
    if guard
        .active_run
        .as_ref()
        .is_some_and(|active| active.timed_out_during_shutdown)
    {
        return Err(archive_error("The archive stopped during shutdown."));
    }
    // Retain the actual child identity recorded by ArchiveRunner.
    if let Some(child) = guard.store.get_run(&run.id)? {
        run.child_pid = child.child_pid;
        run.child_start_time = child.child_start_time;
        run.child_executable = child.child_executable;
        run.engine_version = child.engine_version;
        run.engine_sha256 = child.engine_sha256;
        run.engine_platform = child.engine_platform;
    }
    write_run_outcome_json(&migration.inner.state_dir, &run);
    guard.store.commit_run_terminal(&run, None, None)?;
    guard.active_run = None;
    Ok(())
}

fn apply_archive(
    migration: &Migration<'_>,
    journal: &ArchiveJournal,
    restore: bool,
    lock: QueuedAccountLock,
) -> Result<Option<(String, u64)>, ManagerError> {
    let mut pending = current_pending(journal)?;
    let folder = pending.original.subfolder.clone();
    let (mapping, generation, mappings) = {
        let guard = migration.inner.state.lock().unwrap();
        let mapping = lookup_mapping(&guard.store, migration.mapping_id)?;
        let generation = guard
            .store
            .get_generation(&pending.data.generation)?
            .ok_or_else(|| archive_error("The archive's original sync setup is missing."))?;
        (mapping, generation, guard.store.list_mappings()?)
    };
    migration
        .inner
        .event_bus
        .publish_event(ManagerEvent::ArchiveStarted {
            mapping_id: mapping.id.clone(),
            folder: folder.clone(),
            timestamp: migration.inner.clock.now_rfc3339(),
        });
    if !restore
        && pending
            .data
            .next_generation
            .as_ref()
            .is_some_and(|next| mapping.active_generation_id.as_ref() == Some(next))
    {
        journal.finish_later(&folder, true)?;
        return Ok(Some((folder, pending.data.original_files)));
    }
    if mapping.active_generation_id.as_ref() != Some(&generation.id) {
        return Err(archive_error(
            "The mapping changed since this archive started.",
        ));
    }
    if restore && pending.data.recovery_id.is_none() {
        // No move can start before the Recovery identity is durable.
        migration.release(None, "Canceled the archive before moving any files.")?;
        journal.finish_later(&folder, false)?;
        return Ok(None);
    }
    let reviewed = if pending.data.zip_sha256.is_none() {
        let reviewed = local_review(
            migration.inner,
            &mapping,
            &mappings,
            &generation,
            &folder,
            pending.data.chosen_root.as_deref(),
            migration.control,
        )?;
        if reviewed.fingerprint != pending.data.fingerprint
            || reviewed.holding_path != pending.original.path
        {
            return Err(changed(&folder));
        }
        if let Some(reason) = reviewed.space.shortage() {
            return Err(archive_error(reason));
        }
        Some(reviewed)
    } else {
        None
    };
    let drive = migration.open_drive(&mapping, &generation, lock)?;
    let local_runner = ControlledProcessRunner {
        runner: migration.inner.accounts.process_runner(),
        control: migration.control,
    };
    let local_request;
    let remote = if let Some(drive) = &drive {
        ArchiveRemote {
            request: &drive.request,
            runner: &drive.runner,
            data: mapping.collection.display_path.clone(),
        }
    } else {
        let engine = qualify_pinned_binary()?
            .ok_or_else(|| archive_error("The pinned sync engine is unavailable."))?;
        let config = {
            let guard = migration.inner.state.lock().unwrap();
            guard
                .store
                .get_account(&mapping.account_id)?
                .ok_or_else(|| archive_error("The mapping account is missing."))?
                .config_path
        };
        local_request =
            LsJsonRequest::local_fixture(engine, config).map_err(|err| drive_error(err.into()))?;
        ArchiveRemote {
            request: &local_request,
            runner: &local_runner,
            data: generation.config.path2.clone(),
        }
    };
    let mut remote_version = if !restore && pending.data.move_run.is_none() {
        require_fresh_drive(migration, drive.as_ref(), None)?
    } else {
        None
    };
    if let Some(reviewed) = reviewed {
        let catch_up = migration.prepare(&generation.id, RunPurpose::Bisync(RunMode::Normal))?;
        let checked = (|| {
            if let Some(proof) = &pending.data.repair_proof {
                let projection = ArchiveNameRepairs::for_folder(&folder, &proof.renames);
                if projected_local_hashes(migration, &pending, &generation, &proof.renames)?
                    != proof.hashes
                    || remote.repair_hashes(&folder, &projection)? != proof.hashes
                {
                    return Err(archive_error(
                        "The reviewed files changed during name repair.",
                    ));
                }
                // The durable projected hashes allow the former and repaired
                // names during replay. The normal catch-up still has its guard.
                return Ok(());
            }
            migration
                .check_trees(
                    catch_up.plan.clone(),
                    &generation.filters_file_path,
                    drive.as_ref(),
                )
                .map_err(|_| archive_error("This folder has changes. Sync it before archiving."))?;
            if !reviewed.name_repairs.is_empty() {
                let projection = ArchiveNameRepairs::for_folder(&folder, &reviewed.name_repairs);
                let hashes = projected_local_hashes(
                    migration,
                    &pending,
                    &generation,
                    &reviewed.name_repairs,
                )?;
                if remote.repair_hashes(&folder, &projection)? != hashes {
                    return Err(archive_error(
                        "The reviewed files changed before name repair.",
                    ));
                }
                let proof = ArchiveRepairProof {
                    renames: reviewed.name_repairs,
                    hashes,
                };
                journal.update_later(&folder, |data| data.repair_proof = Some(proof))?;
                pending = current_pending(journal)?;
            }
            Ok(())
        })();
        if let Err(error) = checked {
            let cause = error.cause();
            complete_move_run(migration, catch_up.run, &Err(error))?;
            return Err(archive_error(cause));
        }
        let plan = catch_up.plan.clone();
        migration.bisync(catch_up, "Sync before archiving", drive.as_ref())?;
        migration.check_trees(plan, &generation.filters_file_path, drive.as_ref())?;
        // Catch-up publishes the repairs. Verify the expected hashes, then
        // require a stable Drive checkpoint through staging and the move.
        let prior = if pending.data.repair_proof.is_some() {
            None
        } else {
            remote_version
        };
        remote_version = require_fresh_drive(migration, drive.as_ref(), prior)?;
        stage_local_zip(migration, journal, &pending, &generation, &remote)?;
        require_fresh_drive(migration, drive.as_ref(), remote_version)?;
        pending = current_pending(journal)?;
    }
    let prepared = migration.prepare(&generation.id, RunPurpose::MoveArchive)?;
    let result = (|| {
        let reference = original_move_run(migration, &pending)?;
        let original = reference.as_ref().unwrap_or(&prepared.run);
        let recovery = recovery_path(original, drive.as_ref())?;
        let (zip, locally_moved) = journal.later_zip(&folder)?;
        let hash = archive_digest(
            fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&zip)
                .map_err(archive_io)?,
            || migration.control.check().is_err(),
        )
        .map_err(archive_io)?;
        if pending.data.zip_sha256.as_ref() != Some(&hash) {
            return Err(archive_error("The verified ZIP changed."));
        }
        if !restore {
            let source = if locally_moved {
                pending
                    .original
                    .path
                    .parent()
                    .ok_or_else(|| archive_error("The archived originals path is invalid."))?
            } else {
                pending.root.as_path()
            };
            let inputs = archive_inputs(
                source,
                &folder,
                &generation.config.effective_filters,
                &|| migration.control.check().is_err(),
            )?;
            let hashes = pending
                .data
                .files
                .iter()
                .map(|file| (file.path.clone(), file.sha256.clone()))
                .collect();
            let mismatched = archive_input_fingerprint(&inputs.files, inputs.original_bytes)
                != pending.data.fingerprint
                || verify_source_contents(source, &inputs.files, &hashes, || {
                    migration.control.check().is_err()
                })
                .is_err();
            if mismatched {
                return Err(if reference.is_none() {
                    changed(&folder)
                } else {
                    archive_error(format!(
                        "{folder} changed while archive was pending. All located copies were preserved."
                    ))
                });
            }
        }
        if reference.is_none() {
            if remote
                .named(&remote.data, &format!("{folder}.zip"))?
                .is_some()
            {
                return Err(archive_error(format!(
                    "{folder}.zip already exists. Nothing was moved."
                )));
            }
            let live = remote.folder_files(&remote.data, &folder)?;
            plan_moves(&pending, &live, &BTreeMap::new(), false)?;
            require_fresh_drive(migration, drive.as_ref(), remote_version)?;
            journal.update_later(&folder, |data| data.move_run = Some(original.id.clone()))?;
        }
        move_originals(
            migration, &remote, journal, &pending, &prepared, recovery, restore,
        )?;
        if restore {
            preserve_returned_zip(migration, &remote, &pending, &prepared, recovery)?;
            journal.restore_later_local(&folder)?;
            return Ok(());
        }
        let latest = current_pending(journal)?;
        publish_cloud_zip(
            migration, &remote, journal, &latest, &prepared, recovery, &zip,
        )?;
        migration.check_cancelled()?;
        if !locally_moved {
            let current = archive_inputs(
                &pending.root,
                &folder,
                &generation.config.effective_filters,
                &|| migration.control.check().is_err(),
            )?;
            if archive_input_fingerprint(&current.files, current.original_bytes)
                != pending.data.fingerprint
            {
                return Err(archive_error(format!(
                    "{folder} changed before the ZIP was published. The original and Recovery copies were kept."
                )));
            }
        }
        journal.publish_later(&folder)?;
        migration.check_trees(
            prepared.plan.clone(),
            &generation.filters_file_path,
            drive.as_ref(),
        )?;
        Ok(())
    })();
    complete_move_run(migration, prepared.run, &result)?;
    result?;
    if restore {
        migration.release(None, "Put the moved archive files back.")?;
        journal.finish_later(&folder, false)?;
        return Ok(None);
    }
    let next = migration.create_generation(
        &generation,
        generation
            .config
            .effective_filters
            .iter()
            .cloned()
            .collect(),
    )?;
    journal.update_later(&folder, |data| data.next_generation = Some(next.id.clone()))?;
    let prepared = migration.prepare(&next.id, RunPurpose::ArchiveRebaseline)?;
    let plan = prepared.plan.clone();
    migration.bisync(prepared, "Verify archived sync setup", drive.as_ref())?;
    migration.verify_base(&mapping, &next)?;
    migration.check_trees(plan, &next.filters_file_path, drive.as_ref())?;
    {
        let mut guard = migration.inner.state.lock().unwrap();
        migration.check_cancelled()?;
        let mut mapping = lookup_mapping(&guard.store, migration.mapping_id)?;
        mapping.active_generation_id = Some(next.id.clone());
        mapping.archived_originals_root = pending.data.chosen_root.clone();
        mapping.state = apply_event(
            mapping.state,
            ObservedEvent::RecoveryCompleted {
                next_readiness: sync_core::PostRecoveryReadiness::Ready,
            },
        )
        .state;
        mapping.updated_at = migration.inner.clock.now_rfc3339();
        guard.store.resolve_recovery_and_update_mapping(
            &mapping,
            &mapping.updated_at,
            "Verified the archived sync setup.",
        )?;
        guard.schedules.remove(migration.mapping_id);
        guard.archive_suggestions = None;
    }
    journal.finish_later(&folder, true)?;
    Ok(Some((folder, pending.data.original_files)))
}

pub(super) fn run(migration: &Migration<'_>, restore: bool, lock: QueuedAccountLock) {
    let inner = migration.inner;
    let id = migration.mapping_id;
    let journal = ArchiveJournal::new(&inner.state_dir, id);
    let result = apply_archive(migration, &journal, restore, lock);
    let stopped = migration.control.check().is_err();
    let now = inner.clock.now_rfc3339();
    let mut guard = inner.state.lock().unwrap();
    let terminal = (|| {
        let mut mapping = lookup_mapping(&guard.store, id)?;
        let pending = journal.pending_later()?;
        mapping.state.execution = Execution::Idle;
        mapping.updated_at = now.clone();
        match result {
            Ok(completed) => {
                mapping.last_run_outcome = Some(RunOutcome::Success);
                guard.store.update_mapping_runtime(&mapping)?;
                if let Some((folder, files)) = completed {
                    inner
                        .event_bus
                        .publish_event(ManagerEvent::ArchiveCompleted {
                            mapping_id: id.clone(),
                            folder,
                            files,
                            timestamp: now.clone(),
                        });
                }
            }
            Err(_) if stopped => {
                mapping.last_run_outcome = Some(RunOutcome::Stopped);
                mapping.last_run_summary_text = Some(STOPPED_DETAIL.into());
                mapping.last_run_completed_at = Some(now.clone());
                if let Some(schedule) = guard.schedules.get_mut(id) {
                    schedule.finish(inner.clock.now_utc(), true, STOPPED_DETAIL);
                    schedule.hint = None;
                }
                guard.store.update_mapping_runtime(&mapping)?;
                inner.event_bus.publish_event(ManagerEvent::ArchiveStopped {
                    mapping_id: id.clone(),
                    timestamp: now.clone(),
                });
            }
            Err(error) => {
                mapping.last_run_summary_text = Some(error.cause());
                let changed_cloud = pending
                    .as_ref()
                    .is_some_and(|pending| pending.data.move_run.is_some());
                if changed_cloud
                    && !guard
                        .store
                        .list_open_recovery_cases(id)?
                        .iter()
                        .any(|case| case.reason_kind == ARCHIVE_HOLD)
                {
                    mapping.state = MappingState::new(
                        Readiness::RecoveryRequired,
                        Execution::Idle,
                        mapping.state.intent,
                    );
                    let original = pending.as_ref().expect("pending archive");
                    let record = original
                        .data
                        .move_run
                        .as_ref()
                        .map(|run| guard.store.get_run(run))
                        .transpose()?
                        .flatten();
                    let case = RecoveryCaseRecord {
                        id: format!("rc-{}", Uuid::new_v4()),
                        mapping_id: id.clone(),
                        run_id: original.data.move_run.clone(),
                        status: "open".into(),
                        reason_kind: ARCHIVE_HOLD.into(),
                        cause: error.cause(),
                        next_step: "Review the preserved copies or put the moved files back."
                            .into(),
                        workdir_path: record.as_ref().map(|run| run.workdir_path.clone()),
                        backup_dir1: None,
                        backup_dir2: record.as_ref().map(|run| run.backup_dir2.clone()),
                        log_path: record.map(|run| run.log_path),
                        orphan_pid: None,
                        created_at: now.clone(),
                        resolved_at: None,
                        resolution_note: None,
                    };
                    guard
                        .store
                        .commit_mapping_and_recovery(&mapping, Some(&case))?;
                    inner.event_bus.publish_event(ManagerEvent::RecoveryOpened {
                        mapping_id: id.clone(),
                        case_id: case.id,
                        reason_kind: ARCHIVE_HOLD.into(),
                        cause: error.cause(),
                        timestamp: now.clone(),
                    });
                } else if !changed_cloud && let Some(pending) = pending {
                    journal.finish_later(&pending.original.subfolder, false)?;
                }
                inner
                    .event_bus
                    .publish_event(ManagerEvent::PreflightFailed {
                        mapping_id: id.clone(),
                        cause: error.cause(),
                        next_step: error.next_step(),
                        timestamp: now.clone(),
                    });
            }
        }
        guard.store.update_mapping_runtime(&mapping)?;
        guard
            .archive_originals
            .insert(id.clone(), journal.originals()?);
        Ok::<_, ManagerError>(())
    })();
    if let Err(error) = terminal {
        record_terminal_db_error_locked(&mut guard, id, error);
    }
    guard.active_filter_change = None;
    guard.archive_progress = None;
    guard.active_run = None;
    guard.worker_busy = false;
    if let Err(error) = publish_updated_snapshot(inner, &mut guard) {
        record_terminal_db_error_locked(&mut guard, id, error);
    }
    inner.idle_cv.notify_all();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_zip_reports_write_errors_as_io_failures() {
        for errno in [libc::ENOSPC, libc::EACCES] {
            let io = io::Error::from_raw_os_error(errno);
            let cause = io.to_string();
            assert!(zip_error("Finished", io).cause().contains(&cause));
        }
        assert_eq!(
            zip_error("Finished", io::Error::from(io::ErrorKind::InvalidData)).cause(),
            changed("Finished").cause()
        );
    }

    #[test]
    fn recovery_replay_rejects_changed_bytes_and_restores_the_observed_revision() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().canonicalize().unwrap();
        let data = root.join("data");
        fs::create_dir_all(data.join("Folder")).unwrap();
        let journal = ArchiveJournal::new(&root, &MappingId::new("archive-fixture"));
        journal
            .record_later(
                &data,
                ArchivedOriginal {
                    subfolder: "Folder".into(),
                    path: root.join("holding/collection/Folder"),
                    bytes: 2,
                    present: false,
                },
                GenerationId::new("original-gen"),
                None,
                "reviewed".into(),
            )
            .unwrap();
        let path = "Folder/a.txt";
        let other = "Folder/b.txt";
        let file = |path: &str, id: &str, sha256: &str| ArchiveMoveFile {
            path: path.into(),
            id: id.into(),
            sha256: sha256.into(),
        };
        let a = file(path, "id-a", "old-a");
        let b = file(other, "id-b", "b");
        journal
            .update_later("Folder", |record| record.files = vec![a.clone(), b.clone()])
            .unwrap();
        let pending = current_pending(&journal).unwrap();

        // Restart after the first file moved. Only the still-live member is
        // authorized for another forward move.
        let live = BTreeMap::from([(other.into(), b)]);
        let recovered = BTreeMap::from([(path.into(), a)]);
        assert_eq!(
            plan_moves(&pending, &live, &recovered, false).unwrap(),
            BTreeMap::from([(other.into(), "b".into())])
        );

        // The original object was edited while the move was in flight. It is
        // kept in Recovery until a verified reverse move puts those bytes back.
        let recovered = BTreeMap::from([(path.into(), file(path, "id-a", "new-a"))]);
        let error = plan_moves(&pending, &live, &recovered, false).unwrap_err();
        assert!(error.cause().contains(path));
        assert_eq!(
            plan_moves(&pending, &live, &recovered, true).unwrap(),
            BTreeMap::from([(path.into(), "new-a".into())])
        );
        let mut collided = live.clone();
        collided.insert(path.into(), file(path, "a-new-object", "unrelated"));
        assert!(plan_moves(&pending, &collided, &recovered, true).is_err());
        let mut unexpected = live;
        unexpected.insert(
            "Folder/extra.txt".into(),
            file("Folder/extra.txt", "extra-id", "extra"),
        );
        assert!(
            plan_moves(&pending, &unexpected, &recovered, false)
                .unwrap_err()
                .cause()
                .contains("Folder/extra.txt")
        );
    }
}
