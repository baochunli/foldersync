use std::time::SystemTime;

use rclone_adapter::{
    ControlledProcessRunner, EngineIdentity, LsJsonEntry, ProcessRunner, qualify_pinned_binary,
};
use sync_core::validation::canonical_case_fold;

use super::*;
use crate::{
    AdoptionChoice, AdoptionComparison, AdoptionGroup,
    accounts::ADOPTION_TREE_TIMEOUT,
    adoption::{Change, Contents, Resolution, Side, adoption_rejected, inventory},
    archive_transaction::{open_absolute_dir, open_child_dir, rename_exclusive},
};

#[cfg(test)]
mod tests;

impl SyncManager {
    pub fn compare_saved_adoption(
        &self,
        mapping_id: &MappingId,
        cancellation: &ProcessControl,
    ) -> Result<AdoptionComparison, ManagerError> {
        let command = {
            let guard = self.inner.state.lock().unwrap();
            let mapping = lookup_mapping(&guard.store, mapping_id)?;
            require_finished(&self.inner.state_dir, &mapping)?;
            saved_command(&mapping)?
        };
        self.compare_for_adoption(&command, cancellation, &mut |_| {})
    }

    /// Check both setup folders without writing to either endpoint.
    pub fn compare_for_adoption(
        &self,
        command: &AddMappingCommand,
        cancellation: &ProcessControl,
        progress: &mut impl FnMut(PreflightPhase),
    ) -> Result<AdoptionComparison, ManagerError> {
        self.compare_for_adoption_with_timeout(
            command,
            cancellation,
            progress,
            DRIVE_COMMAND_TIMEOUT,
        )
        .map_err(|error| match error {
            ManagerError::DriveCommandTimedOut => ManagerError::PreflightRejected {
                cause: "Comparing the folders took too long.".into(),
                next_step: "Choose Check again.".into(),
            },
            error => engine_error(error),
        })
    }

    fn compare_for_adoption_with_timeout(
        &self,
        command: &AddMappingCommand,
        cancellation: &ProcessControl,
        progress: &mut impl FnMut(PreflightPhase),
        timeout: Duration,
    ) -> Result<AdoptionComparison, ManagerError> {
        check_preview_cancellation(cancellation)?;
        let drive = self
            .mapping_drive(command, cancellation)?
            .map(|drive| drive.with_adoption_timeouts(cancellation, timeout));
        let prepared = self.prepare_mapping(command.clone(), drive.as_ref())?;
        compare(
            &self.inner,
            &prepared.command,
            drive.as_ref(),
            cancellation,
            progress,
        )
        .map(|compared| compared.review)
    }

    pub fn start_adoption(
        &self,
        mapping_id: MappingId,
        fingerprint: String,
        choices: BTreeMap<String, AdoptionChoice>,
    ) -> Result<CommandAcceptance, ManagerError> {
        self.queue_adoption(
            mapping_id,
            Some(ReviewedAdoption {
                fingerprint,
                choices,
            }),
        )
    }

    pub fn resume_adoption(
        &self,
        mapping_id: MappingId,
    ) -> Result<CommandAcceptance, ManagerError> {
        self.queue_adoption(mapping_id, None)
    }

    pub fn adoption_pending(&self, mapping_id: &MappingId) -> Result<bool, ManagerError> {
        let guard = self.inner.state.lock().unwrap();
        let mapping = lookup_mapping(&guard.store, mapping_id)?;
        has_pending(&self.inner.state_dir, &mapping)
    }

    fn queue_adoption(
        &self,
        mapping_id: MappingId,
        reviewed: Option<ReviewedAdoption>,
    ) -> Result<CommandAcceptance, ManagerError> {
        let mut guard = self.inner.state.lock().unwrap();
        require_current_engine(&self.inner, &mut guard)?;
        let mut mapping = lookup_mapping(&guard.store, &mapping_id)?;
        let pending = has_pending(&self.inner.state_dir, &mapping)?;
        if guard.shutdown
            || guard.filter_change_running(&mapping_id)
            || guard.preflight_mapping.is_some()
            || guard.active_run.is_some()
            || guard
                .job_queue
                .iter()
                .any(|job| job.mapping_id == mapping_id)
            || guard.storage_blocked_mappings.contains(&mapping_id)
            || mapping.active_generation_id.is_some()
            || mapping.scheduling_enabled
            || !matches!(
                mapping.state.execution,
                Execution::Idle | Execution::Interrupted
            )
            || (reviewed.is_some()
                && (pending || mapping.state.readiness() != Readiness::NeedsInitialization))
            || (reviewed.is_none() && !pending)
            || find_blocking_global_orphan(&guard.store, self.inner.process_inspector.as_ref())?
                .is_some()
        {
            return Err(adoption_rejected(
                "The mapping cannot start adoption while it is busy or held.",
            ));
        }
        mapping.state.execution = Execution::Queued;
        mapping.updated_at = self.inner.clock.now_rfc3339();
        guard.store.update_mapping_runtime(&mapping)?;
        guard.job_queue.push_back(QueuedJob {
            ticket: Uuid::new_v4(),
            automatic: false,
            is_follow_up: false,
            change_cause: None,
            mapping_id: mapping_id.clone(),
            kind: QueuedJobKind::FilterChange(FilterJob::Adopt { reviewed }),
        });
        let snapshot = publish_updated_snapshot(&self.inner, &mut guard)?;
        self.inner.worker_cv.notify_all();
        Ok(CommandAcceptance {
            outcome: CommandOutcome::InitializationPreflightQueued { mapping_id },
            snapshot,
        })
    }
}

#[derive(Debug, Clone)]
pub(super) struct ReviewedAdoption {
    fingerprint: String,
    choices: BTreeMap<String, AdoptionChoice>,
}

struct ComparedFolders {
    review: AdoptionComparison,
    local_listing: EndpointListing,
    repairs: Vec<NameRename>,
}

fn compare(
    inner: &ManagerInner,
    command: &AddMappingCommand,
    drive: Option<&LockedDrive<'_>>,
    cancellation: &ProcessControl,
    progress: &mut impl FnMut(PreflightPhase),
) -> Result<ComparedFolders, ManagerError> {
    let filters = effective_exclusions(&command.extra_exclusions)?;
    let local = validate_local_binding(&command.local_binding, &StdPathResolver)?;
    let root_identity = file_identity(&local)?;
    let scratch = tempfile::tempdir_in(&inner.state_dir).map_err(compare_io)?;
    let filters_path = scratch.path().join("filters.txt");
    let filter_bytes = render_filters_file(&filters);
    write_private_file_under(
        "adoption comparison filters",
        &inner.state_dir,
        &filters_path,
        filter_bytes.as_bytes(),
    )?;

    let (engine, remote) = match (&command.remote_endpoint, drive) {
        (RemoteEndpoint::DriveRemote { path, .. }, Some(drive)) => {
            (drive.request.engine().clone(), path.clone())
        }
        (RemoteEndpoint::LocalDir(root), None) => {
            let engine = qualify_pinned_binary()?
                .ok_or_else(|| adoption_rejected("The pinned sync engine is unavailable."))?;
            (engine, absolute_argument(root)?.into())
        }
        _ => return Err(adoption_rejected("Choose a supported Drive folder.")),
    };
    let local_request = local_request(engine, scratch.path())?;
    let local_runner = ControlledProcessRunner {
        runner: &RealProcessRunner,
        control: cancellation,
    };
    progress(PreflightPhase::Local(0));
    let mut local_listing = list_local_endpoint(&local, &mut |count| {
        progress(PreflightPhase::Local(count));
        check_preview_cancellation(cancellation)
    })?;
    let local_preview =
        local_listing.local_rename_inventory(&command.collection, &filters, true, None)?;
    let repairs = local_preview.name_renames.clone();
    checked_local_inventory(local_preview)?;
    let mac = mac_checksums(
        &local_request,
        &local,
        &filters_path,
        &repairs,
        scratch.path(),
        &local_runner,
        (cancellation, &mut |count| {
            progress(PreflightPhase::MacChecksums(count))
        }),
    )?;

    let destination_identity = if let Some(drive) = drive.as_ref() {
        progress(PreflightPhase::Drive);
        drive
            .verify_collection(&command.collection)
            .map_err(drive_error)?;
        None
    } else {
        progress(PreflightPhase::LocalDestination);
        let root = Path::new(&remote);
        inspect_local_endpoint(root, &command.collection, &filters)?;
        Some(file_identity(root)?)
    };
    let (request, runner): (&LsJsonRequest, &dyn ProcessRunner) = drive.as_ref().map_or(
        (&local_request, &local_runner as &dyn ProcessRunner),
        |drive| (&drive.request, &drive.runner as &dyn ProcessRunner),
    );
    let drive_files = list_with_progress(request, &remote, &filters_path, runner, &mut |count| {
        progress(PreflightPhase::DriveChecksums(count))
    })?;
    check_preview_cancellation(cancellation)?;
    if file_identity(&local)? != root_identity
        || destination_identity
            .is_some_and(|identity| file_identity(Path::new(&remote)).ok() != Some(identity))
    {
        return Err(adoption_rejected(
            "A folder changed while it was being compared.",
        ));
    }
    let mut comparison = AdoptionComparison::new(mac, drive_files)?;
    comparison.bind_to((
        &command.id,
        &command.account_id,
        &command.collection,
        &command.local_binding,
        &command.local_recovery_root,
        &command.cloud_recovery_path,
        root_identity,
        destination_identity,
        &remote,
        &filter_bytes,
        &repairs,
        drive
            .as_ref()
            .map(|drive| &drive.account.remote_root_folder_id),
    ))?;
    Ok(ComparedFolders {
        review: comparison,
        local_listing,
        repairs,
    })
}

fn saved_command(mapping: &MappingRecord) -> Result<AddMappingCommand, ManagerError> {
    Ok(AddMappingCommand {
        id: mapping.id.clone(),
        account_id: mapping.account_id.clone(),
        collection: mapping.collection.clone(),
        local_binding: mapping.local_binding.clone(),
        remote_endpoint: RemoteEndpoint::from_db_cols(
            &mapping.remote_endpoint_kind,
            &mapping.remote_endpoint_value,
        )?,
        local_recovery_root: mapping.local_recovery_root.clone(),
        cloud_recovery_path: mapping.cloud_recovery_path.clone(),
        extra_exclusions: mapping.exclusions.iter().cloned().collect(),
        archived_originals_root: None,
        max_delete_percent: mapping.max_delete_percent,
        schedule_interval: Duration::from_secs(mapping.schedule_interval_secs),
    })
}

fn file_identity(path: &Path) -> Result<(u64, u64), ManagerError> {
    let info = fs::symlink_metadata(path).map_err(compare_io)?;
    if !info.is_dir() {
        return Err(adoption_rejected("A folder could no longer be identified."));
    }
    Ok((info.dev(), info.ino()))
}

fn mac_checksums(
    request: &LsJsonRequest,
    root: &Path,
    filters: &Path,
    repairs: &[NameRename],
    scratch: &Path,
    runner: &dyn ProcessRunner,
    (cancellation, progress): (&ProcessControl, &mut impl FnMut(usize)),
) -> Result<Vec<LsJsonEntry>, ManagerError> {
    let files = list_with_progress(request, absolute_argument(root)?, filters, runner, progress)?;
    if repairs.is_empty() {
        return Ok(files);
    }

    // Let the pinned engine evaluate actual filters after projecting a rename.
    // An empty private file represents each included path. No user bytes enter this tree.
    let projected = scratch.join("projected");
    fs::create_dir(&projected).map_err(compare_io)?;
    let repairs = ArchiveNameRepairs::all(repairs);
    let mut by_projected_name = BTreeMap::new();
    for (original, mut file) in inventory(files)? {
        check_preview_cancellation(cancellation)?;
        file.path = repairs.path(original);
        let placeholder = projected.join(&file.path);
        fs::create_dir_all(placeholder.parent().expect("path contains filename"))
            .map_err(compare_io)?;
        fs::File::create_new(&placeholder).map_err(compare_io)?;
        file.name = file
            .path
            .rsplit('/')
            .next()
            .expect("path contains filename")
            .into();
        by_projected_name.insert(file.path.clone(), file);
    }
    let included = request
        .list_adoption_files(absolute_argument(&projected)?, Some(filters), runner)
        .map_err(compare_engine)?;
    included
        .into_iter()
        .map(|file| {
            by_projected_name
                .remove(&file.path)
                .ok_or_else(|| adoption_rejected("A repaired filename could not be identified."))
        })
        .collect()
}

fn list_with_progress(
    request: &LsJsonRequest,
    root: &str,
    filters: &Path,
    runner: &dyn ProcessRunner,
    progress: &mut impl FnMut(usize),
) -> Result<Vec<LsJsonEntry>, ManagerError> {
    progress(0);
    thread::scope(|scope| {
        let (sender, receiver) = mpsc::sync_channel(64);
        let listing = scope.spawn(move || {
            request.list_adoption_files(root, Some(filters), &ListingProgress { runner, sender })
        });
        let mut count = 0usize;
        for line in receiver {
            if line.stream == StreamKind::Stdout && line.text.trim_start().starts_with('{') {
                count += 1;
                if count.is_multiple_of(256) {
                    progress(count);
                }
            }
        }
        let files = listing
            .join()
            .map_err(|_| adoption_rejected("The folder comparison stopped unexpectedly."))?
            .map_err(compare_engine)?;
        progress(files.len());
        Ok(files)
    })
}

struct ListingProgress<'a> {
    runner: &'a dyn ProcessRunner,
    sender: mpsc::SyncSender<OutputLine>,
}

impl ProcessRunner for ListingProgress<'_> {
    fn spawn(
        &self,
        spec: &rclone_adapter::ProcessSpec,
        mut options: SpawnOptions,
    ) -> Result<rclone_adapter::RunHandle, rclone_adapter::ProcessError> {
        options.line_observer = Some(self.sender.clone());
        self.runner.spawn(spec, options)
    }
}

fn absolute_argument(path: &Path) -> Result<&str, ManagerError> {
    path.to_str()
        .ok_or_else(|| adoption_rejected("A folder name could not be read."))
}

fn local_request(engine: EngineIdentity, scratch: &Path) -> Result<LsJsonRequest, ManagerError> {
    let config = scratch.join("rclone.conf");
    fs::File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&config)
        .map_err(compare_io)?;
    LsJsonRequest::local_fixture(engine, config).map_err(compare_engine)
}

fn compare_io(error: io::Error) -> ManagerError {
    adoption_rejected(format!("Could not compare the folders: {error}."))
}

fn compare_engine(error: rclone_adapter::LsJsonError) -> ManagerError {
    drive_error(error.into())
}

pub(super) fn config_decryption_failed(diagnostic: &str) -> bool {
    diagnostic
        .to_ascii_lowercase()
        .contains("unable to decrypt configuration")
}

fn config_decryption_error() -> ManagerError {
    ManagerError::Engine {
        cause: "The sync engine was unable to decrypt its configuration.".into(),
        next_step: "Retry folder setup. If the error persists, open diagnostics.".into(),
    }
}

pub(super) fn engine_error(error: ManagerError) -> ManagerError {
    let diagnostic = match &error {
        ManagerError::PreflightRejected { cause, .. } => Some(cause.as_str()),
        ManagerError::GoogleSignIn(failure) => failure.details(),
        _ => None,
    };
    if diagnostic.is_some_and(config_decryption_failed) {
        config_decryption_error()
    } else {
        error
    }
}

#[derive(Serialize, Deserialize)]
struct Journal {
    id: String,
    roots: FolderIdentities,
    resolution: Resolution,
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
struct FolderIdentities {
    mac: (u64, u64),
    fixture_drive: Option<(u64, u64)>,
}

impl FolderIdentities {
    fn check(command: &AddMappingCommand) -> Result<Self, ManagerError> {
        let local = validate_local_binding(&command.local_binding, &StdPathResolver)?;
        Ok(Self {
            mac: file_identity(&local)?,
            fixture_drive: match &command.remote_endpoint {
                RemoteEndpoint::LocalDir(path) => Some(file_identity(path)?),
                _ => None,
            },
        })
    }
}

fn journal_path(state: &Path, mapping: &MappingRecord) -> Result<PathBuf, ManagerError> {
    validate_safe_path_id("mapping_id", mapping.id.as_str())?;
    reject_symlinks_under_root(
        "adoption journal",
        state,
        &state
            .join("mappings")
            .join(mapping.id.as_str())
            .join("adoption.json"),
    )
}

fn load_journal(state: &Path, mapping: &MappingRecord) -> Result<Option<Journal>, ManagerError> {
    let file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(journal_path(state, mapping)?)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(compare_io(error)),
    };
    if !file.metadata().map_err(compare_io)?.is_file() {
        return Err(adoption_rejected(
            "The saved adoption journal is unavailable.",
        ));
    }
    let journal: Journal = serde_json::from_reader(file).map_err(|error| {
        adoption_rejected(format!(
            "Could not read the saved adoption journal: {error}."
        ))
    })?;
    Uuid::parse_str(&journal.id)
        .map_err(|_| adoption_rejected("The saved adoption ID is invalid."))?;
    Ok(Some(journal))
}

fn save_journal(
    state: &Path,
    mapping: &MappingRecord,
    journal: &Journal,
) -> Result<(), ManagerError> {
    let path = journal_path(state, mapping)?;
    let dir = path.parent().expect("journal is in the mapping directory");
    ensure_private_dir_under("adoption journal directory", state, dir)?;
    let data = serde_json::to_vec(journal).map_err(|error| {
        adoption_rejected(format!("Could not save the adoption journal: {error}."))
    })?;
    write_private_file_atomic_under("adoption journal", state, &path, &data)?;
    for directory in dir.ancestors().take(3) {
        crate::archive_transaction::open_absolute_dir(directory)?
            .sync_all()
            .map_err(compare_io)?;
    }
    Ok(())
}

pub(super) fn has_pending(state: &Path, mapping: &MappingRecord) -> Result<bool, ManagerError> {
    if mapping.active_generation_id.is_some() || mapping.scheduling_enabled {
        return Ok(false);
    }
    match fs::symlink_metadata(journal_path(state, mapping)?) {
        Ok(info) if info.is_file() => Ok(true),
        Ok(_) => Err(adoption_rejected(
            "The saved adoption journal is unavailable.",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(compare_io(error)),
    }
}

pub(super) fn require_finished(state: &Path, mapping: &MappingRecord) -> Result<(), ManagerError> {
    if has_pending(state, mapping)? {
        return Err(ManagerError::PreflightRejected {
            cause: "The earlier folder setup is still in progress.".into(),
            next_step: "Continue the saved folder setup before making other changes.".into(),
        });
    }
    Ok(())
}

pub(super) fn forget_completed(state: &Path, mapping: &MappingRecord) -> Result<(), ManagerError> {
    require_finished(state, mapping)?;
    let Some(journal) = load_journal(state, mapping)? else {
        return Ok(());
    };
    remove_completed_artifacts(state, mapping, &journal.id)
}

fn remove_completed_artifacts(
    state: &Path,
    mapping: &MappingRecord,
    id: &str,
) -> Result<(), ManagerError> {
    let staging = staging_path(state, mapping, id)?;
    let path = journal_path(state, mapping)?;
    let parent = open_absolute_dir(path.parent().expect("journal is in the mapping directory"))?;
    match fs::remove_dir_all(staging) {
        Ok(()) => parent.sync_all().map_err(compare_io)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(compare_io(error)),
    }
    // Keep the journal's pointer until its private staging directory is gone.
    fs::remove_file(path).map_err(compare_io)?;
    parent.sync_all().map_err(compare_io)
}

fn staging_path(state: &Path, mapping: &MappingRecord, id: &str) -> Result<PathBuf, ManagerError> {
    let path = journal_path(state, mapping)?.with_file_name(format!("adopt-{id}"));
    reject_symlinks_under_root("adoption staging", state, &path)
}

pub(super) fn require_unclaimed(
    state: &Path,
    guard: &SharedState,
    mapping: &MappingRecord,
) -> Result<(), ManagerError> {
    if guard
        .active_filter_change
        .as_ref()
        .is_some_and(|active| active.adoption && active.mapping_id == mapping.id)
        || guard.job_queue.iter().any(|job| {
            job.mapping_id == mapping.id
                && matches!(
                    job.kind,
                    QueuedJobKind::FilterChange(FilterJob::Adopt { .. })
                )
        })
    {
        return Err(ManagerError::PreflightRejected {
            cause: "FolderSync is setting up these folders.".into(),
            next_step: "Wait for folder setup to finish before making other changes.".into(),
        });
    }
    require_finished(state, mapping)
}

pub(super) fn invalid_archives() -> ManagerError {
    adoption_rejected("Archives cannot be prepared while combining two folders.")
}

pub(super) fn run(
    inner: &Arc<ManagerInner>,
    mapping_id: &MappingId,
    reviewed: Option<ReviewedAdoption>,
    control: &ProcessControl,
    queued_lock: QueuedAccountLock,
) -> Result<(), ManagerError> {
    let (mapping, account, all_mappings, gen_num) = {
        let guard = inner.state.lock().unwrap();
        let mapping = lookup_mapping(&guard.store, mapping_id)?;
        let account = guard
            .store
            .get_account(&mapping.account_id)?
            .ok_or_else(|| adoption_rejected("The selected account is missing."))?;
        (
            mapping,
            account,
            guard.store.list_mappings()?,
            guard.store.next_generation_number(mapping_id)?,
        )
    };
    if has_selected_archives(&mapping.archive_folders) {
        return Err(invalid_archives());
    }
    check_preview_cancellation(control)?;
    let lock = queued_lock.map_err(drive_error)?;
    let drive = if mapping.remote_endpoint_kind == "drive_remote" {
        let drive = initialization_drive(inner, &account, control, lock.as_ref())?
            .with_adoption_timeouts(control, DRIVE_COMMAND_TIMEOUT);
        drive_mapping_configuration_matches(&drive, &mapping, &account.remote_root_folder_id)?;
        Some(drive)
    } else {
        None
    };
    let command = saved_command(&mapping)?;
    let roots = FolderIdentities::check(&command)?;
    let journal = match reviewed {
        Some(reviewed) => {
            let comparison = compare(inner, &command, drive.as_ref(), control, &mut |_| {})?;
            if comparison.review.fingerprint() != reviewed.fingerprint {
                return Err(adoption_rejected(
                    "The folders changed after they were compared.",
                ));
            }
            let free = writable_directory_space(&mapping.local_binding.resolved_path())?.free_bytes;
            let bytes = comparison.review.mac_download_bytes(&reviewed.choices)?;
            if free < bytes.saturating_add(MIN_FREE_BYTES) {
                return Err(adoption_rejected(
                    "The Mac folder does not have enough free space for these choices.",
                ));
            }
            let reserved = conflict_siblings(
                &comparison,
                &reviewed.choices,
                &command,
                drive.as_ref(),
                control,
            )?;
            let resolution = comparison.review.resolve(&reviewed.choices, &reserved)?;
            validate_conflict_names(inner, &command, &resolution, control)?;
            let journal = Journal {
                id: Uuid::new_v4().to_string(),
                roots,
                resolution,
            };
            check_preview_cancellation(control)?;
            save_journal(&inner.state_dir, &mapping, &journal)?;
            journal
        }
        None => {
            let journal = load_journal(&inner.state_dir, &mapping)?
                .ok_or_else(|| adoption_rejected("There is no saved setup to continue."))?;
            if journal.roots != roots {
                return Err(adoption_rejected(
                    "A folder was replaced during the earlier setup.",
                ));
            }
            journal
        }
    };
    {
        let guard = inner.state.lock().unwrap();
        check_preview_cancellation(control)?;
        let mut current = lookup_mapping(&guard.store, mapping_id)?;
        current.state.execution = Execution::Running;
        current.updated_at = inner.clock.now_rfc3339();
        guard.store.update_mapping_runtime(&current)?;
    }

    let setup = run_init_preflight_unlocked(
        inner,
        &mapping,
        (&account, lock.as_ref()),
        &all_mappings,
        gen_num,
        InitialSetup::Adoption(control),
        &|| control.check().is_err(),
    )?
    .ok_or_else(|| adoption_rejected("The setup stopped."))?;
    let generation = setup.gen_record;
    write_binding_marker(&inner.state_dir, &generation)?;
    {
        let guard = inner.state.lock().unwrap();
        guard.store.insert_generation(&generation)?;
    }

    let scratch = tempfile::tempdir_in(&inner.state_dir).map_err(compare_io)?;
    let execution =
        AdoptionExecution::new(inner, &mapping, &generation, scratch.path(), drive, control)?;
    execution.apply(&journal)?;
    let mac = execution.verify_live(&journal.resolution, true)?;

    let prepared = {
        let mut guard = inner.state.lock().unwrap();
        prepare_run_locked(
            inner,
            &mut guard,
            mapping.clone(),
            &generation.id,
            RunPurpose::Bisync(RunMode::Adopt),
            None,
            AdmissionCause::Manual,
        )?
    };
    let run_id = prepared.run.id.clone();
    execute_prepared_job(inner, prepared, execution.drive.as_ref(), false, Ok(None));
    check_preview_cancellation(control)?;
    let run = inner
        .state
        .lock()
        .unwrap()
        .store
        .get_run(&run_id)?
        .ok_or_else(|| adoption_rejected("The baseline could not be checked."))?;
    if run.outcome_kind.as_deref() == Some("invalid_config")
        && run
            .outcome_detail
            .as_deref()
            .is_some_and(config_decryption_failed)
    {
        return Err(config_decryption_error());
    }
    if run.outcome_kind.as_deref() != Some("success")
        || run.files_transferred != 0
        || run.bytes_transferred != 0
    {
        return Err(adoption_rejected(
            "The folders could not be verified without a transfer.",
        ));
    }
    execution.verify_baseline_log(&run)?;
    if mac != execution.verify_live(&journal.resolution, false)? {
        return Err(adoption_rejected("A folder changed during the baseline."));
    }
    let mut guard = inner.state.lock().unwrap();
    check_preview_cancellation(control)?;
    let mut mapping = lookup_mapping(&guard.store, mapping_id)?;
    mapping.active_generation_id = Some(generation.id);
    mapping.state = apply_event(
        mapping.state,
        ObservedEvent::RecoveryCompleted {
            next_readiness: sync_core::PostRecoveryReadiness::NeedsInitialization,
        },
    )
    .state;
    mapping.state = apply_event(mapping.state, ObservedEvent::InitializationCompleted).state;
    mapping.state.execution = Execution::Idle;
    mapping.scheduling_enabled = true;
    let now = inner.clock.now_rfc3339();
    mapping.updated_at = now.clone();
    guard.store.resolve_recovery_and_update_mapping(
        &mapping,
        &now,
        "Verified the adopted folders.",
    )?;
    if let Err(error) = remove_completed_artifacts(&inner.state_dir, &mapping, &journal.id) {
        eprintln!(
            "Could not remove completed adoption state for {}: {error}",
            mapping.id
        );
    }
    guard.schedules.remove(mapping_id);
    Ok(())
}

fn conflict_siblings(
    comparison: &ComparedFolders,
    choices: &BTreeMap<String, AdoptionChoice>,
    command: &AddMappingCommand,
    drive: Option<&LockedDrive<'_>>,
    control: &ProcessControl,
) -> Result<BTreeSet<String>, ManagerError> {
    fn parent(path: &str) -> &str {
        path.rsplit_once('/').map_or("", |(parent, _)| parent)
    }

    let parents: BTreeSet<_> = comparison
        .review
        .differences()
        .iter()
        .filter(|row| row.group == AdoptionGroup::Different)
        .filter(|row| {
            choices
                .get(&row.path)
                .copied()
                .unwrap_or_else(|| row.default_choice())
                == AdoptionChoice::KeepBoth
        })
        .map(|row| parent(&row.path))
        .collect();
    let mut names = BTreeSet::new();
    if parents.is_empty() {
        return Ok(names);
    }

    // Project the names that will be present after Mac repairs, including excluded siblings.
    let repairs = ArchiveNameRepairs::all(&comparison.repairs);
    for raw in comparison.local_listing.entry_paths() {
        check_preview_cancellation(control)?;
        let path = repairs.path(raw.to_owned());
        if parents.contains(parent(&path)) {
            names.insert(path);
        }
    }

    for parent in parents {
        check_preview_cancellation(control)?;
        let prefix = if parent.is_empty() {
            String::new()
        } else {
            format!("{parent}/")
        };
        match (&command.remote_endpoint, drive) {
            (RemoteEndpoint::LocalDir(root), None) => {
                let directory = reject_symlinks_under_root(
                    "conflict siblings",
                    Path::new("/"),
                    &root.join(parent),
                )?;
                for entry in fs::read_dir(directory).map_err(compare_io)? {
                    check_preview_cancellation(control)?;
                    let name = entry.map_err(compare_io)?.file_name();
                    names.insert(format!("{prefix}{}", name.to_string_lossy()));
                }
            }
            (RemoteEndpoint::DriveRemote { path, .. }, Some(drive)) => {
                let directory = if parent.is_empty() {
                    path.clone()
                } else {
                    format!("{path}/{parent}")
                };
                for name in drive
                    .request
                    .list_sibling_names(&directory, &drive.runner)
                    .map_err(compare_engine)?
                {
                    names.insert(format!("{prefix}{name}"));
                }
            }
            _ => return Err(adoption_rejected("Choose a supported Drive folder.")),
        }
    }
    Ok(names)
}

fn validate_conflict_names(
    inner: &ManagerInner,
    command: &AddMappingCommand,
    resolution: &Resolution,
    control: &ProcessControl,
) -> Result<(), ManagerError> {
    let paths = resolution
        .changes
        .iter()
        .filter(|change| change.literal_move && change.source != change.target)
        .map(|change| change.target.as_str())
        .collect::<Vec<_>>();
    if paths.is_empty() {
        return Ok(());
    }
    let scratch = tempfile::tempdir_in(&inner.state_dir).map_err(compare_io)?;
    let data = scratch.path().join("names");
    for path in &paths {
        check_preview_cancellation(control)?;
        let file = data.join(path);
        fs::create_dir_all(file.parent().expect("path contains filename")).map_err(compare_io)?;
        fs::File::create_new(file).map_err(compare_io)?;
    }
    let filters = scratch.path().join("filters.txt");
    let frozen = render_filters_file(&effective_exclusions(&command.extra_exclusions)?);
    write_private_file_under(
        "adoption filters",
        &inner.state_dir,
        &filters,
        frozen.as_bytes(),
    )?;
    let engine = qualify_pinned_binary()?
        .ok_or_else(|| adoption_rejected("The pinned sync engine is unavailable."))?;
    let request = local_request(engine, scratch.path())?;
    let runner = ControlledProcessRunner {
        runner: &RealProcessRunner,
        control,
    };
    let included = request
        .list_adoption_files(absolute_argument(&data)?, Some(&filters), &runner)
        .map_err(compare_engine)?;
    if included.len() != paths.len() {
        return Err(ManagerError::PreflightRejected {
            cause: "An exclusion would leave a conflict copy out of sync.".into(),
            next_step:
                "Change the exclusion or choose which version should keep the original name.".into(),
        });
    }
    Ok(())
}

struct AdoptionExecution<'a> {
    inner: &'a ManagerInner,
    mapping: &'a MappingRecord,
    generation: &'a GenerationRecord,
    drive: Option<LockedDrive<'a>>,
    local: LsJsonRequest,
    runner: ControlledProcessRunner<'a>,
    control: &'a ProcessControl,
    limit: Option<u32>,
}

impl<'a> AdoptionExecution<'a> {
    fn new(
        inner: &'a ManagerInner,
        mapping: &'a MappingRecord,
        generation: &'a GenerationRecord,
        scratch: &Path,
        drive: Option<LockedDrive<'a>>,
        control: &'a ProcessControl,
    ) -> Result<Self, ManagerError> {
        let engine = if let Some(drive) = &drive {
            drive.request.engine().clone()
        } else {
            qualify_pinned_binary()?
                .ok_or_else(|| adoption_rejected("The pinned sync engine is unavailable."))?
        };
        let local = local_request(engine, scratch)?;
        let limit = inner.state.lock().unwrap().bandwidth_limit_mib_s;
        let drive = drive.map(|drive| drive.with_adoption_timeouts(control, DRIVE_COMMAND_TIMEOUT));
        Ok(Self {
            inner,
            mapping,
            generation,
            drive,
            local,
            runner: ControlledProcessRunner {
                runner: &RealProcessRunner,
                control,
            },
            control,
            limit,
        })
    }

    fn root(&self, side: Side, id: &str) -> String {
        match side {
            Side::Mac => self.generation.config.path1.to_string_lossy().into_owned(),
            Side::Drive if self.drive.is_some() => self.mapping.collection.display_path.clone(),
            Side::Drive => self.generation.config.path2.clone(),
            Side::MacRecovery => format!(
                "{}/{}/adopt-{id}",
                self.mapping.local_recovery_root.display(),
                self.mapping.id
            ),
            Side::DriveRecovery => {
                let root = if self.drive.is_some() {
                    self.mapping
                        .cloud_recovery_path
                        .split_once(':')
                        .expect("verified Drive path")
                        .1
                } else {
                    &self.mapping.cloud_recovery_path
                };
                format!("{root}/{}/adopt-{id}", self.mapping.device_id)
            }
        }
    }

    fn request(&self, side: Side) -> (&LsJsonRequest, &dyn ProcessRunner) {
        if let Some(drive) = &self.drive
            && matches!(side, Side::Drive | Side::DriveRecovery)
        {
            (&drive.request, &drive.runner)
        } else {
            (&self.local, &self.runner)
        }
    }

    fn lookup(
        &self,
        side: Side,
        root: &str,
        file: &str,
    ) -> Result<Option<LsJsonEntry>, ManagerError> {
        let (request, runner) = self.request(side);
        let path = format!("{root}/{file}");
        if request.is_drive() {
            let (parent, name) = path.rsplit_once('/').expect("root and filename");
            // Include objects hidden by normal filters when deciding vacancy.
            // A missing parent means this target does not exist.
            if request
                .adoption_file(parent, runner)
                .map_err(compare_engine)?
                .is_none()
            {
                return Ok(None);
            }
            let siblings = request
                .list_sibling_names(parent, runner)
                .map_err(compare_engine)?;
            let name_key = canonical_case_fold(name);
            let related = siblings
                .iter()
                .filter(|item| canonical_case_fold(item) == name_key)
                .collect::<Vec<_>>();
            if related.is_empty() {
                return Ok(None);
            }
            if related.len() != 1 || related[0] != name {
                return Err(adoption_rejected(format!(
                    "The Drive item {file} has an ambiguous name."
                )));
            }
            return request
                .adoption_file(&path, runner)
                .map_err(compare_engine)?
                .map(Some)
                .ok_or_else(|| adoption_rejected(format!("An unsupported item occupies {file}.")));
        }
        reject_symlinks_under_root("adoption file", Path::new("/"), Path::new(&path))?;
        request.adoption_file(&path, runner).map_err(compare_engine)
    }

    fn apply(&self, journal: &Journal) -> Result<(), ManagerError> {
        let staging = staging_path(&self.inner.state_dir, self.mapping, &journal.id)?;
        let staging =
            ensure_private_dir_under("adoption staging", &self.inner.state_dir, &staging)?;
        if !self
            .inner
            .process_inspector
            .find_processes_referencing_workdir(&staging)
            .is_some_and(|pids| pids.is_empty())
        {
            return Err(adoption_rejected(
                "A previous copy process could still be running.",
            ));
        }
        let checkpoint = staging.join("progress.json");
        let staging_directory = open_absolute_dir(&staging)?;
        let next_change = load_checkpoint(&self.inner.state_dir, &checkpoint)?;
        if next_change > journal.resolution.changes.len() {
            return Err(adoption_rejected(
                "The saved folder setup could not be verified.",
            ));
        }
        for (index, change) in journal
            .resolution
            .changes
            .iter()
            .enumerate()
            .skip(next_change)
        {
            check_preview_cancellation(self.control)?;
            observe_binding(
                self.inner.volume_probe.as_ref(),
                &self.mapping.local_binding,
            )
            .check(&self.mapping.id, &self.mapping.local_binding)?;
            self.apply_change(change, &journal.id, index, &staging)?;
            write_private_file_atomic_under(
                "adoption checkpoint",
                &self.inner.state_dir,
                &checkpoint,
                (index + 1).to_string().as_bytes(),
            )?;
            staging_directory.sync_all().map_err(compare_io)?;
        }
        Ok(())
    }

    fn apply_change(
        &self,
        change: &Change,
        id: &str,
        index: usize,
        staging: &Path,
    ) -> Result<(), ManagerError> {
        let source_root = self.root(change.from, id);
        let target_root = self.root(change.to, id);
        let source_path = format!("{source_root}/{}", change.source);
        let target_path = format!("{target_root}/{}", change.target);
        let (source_request, source_runner) = self.request(change.from);
        let (target_request, target_runner) = self.request(change.to);
        if change.literal_move && !source_request.is_drive() {
            let runner = AdoptionRunner {
                runner: source_runner,
                staging,
                state: &self.inner.state_dir,
            };
            return self.move_local_change(
                change,
                Path::new(&source_path),
                Path::new(&target_path),
                &runner,
                (id, index),
            );
        }
        let source = || self.lookup(change.from, &source_root, &change.source);
        let target = || self.lookup(change.to, &target_root, &change.target);
        let source_before = source()?;
        let source_matches = version_matches(source_before.as_ref(), change, true)?;
        if let Some(existing) = target()? {
            if version_matches(Some(&existing), change, change.literal_move)?
                && if change.literal_move {
                    source_before.is_none()
                } else {
                    source_matches
                }
            {
                if !target_request.is_drive() {
                    remove_empty_stage(&local_stage_path(Path::new(&target_path), (id, index)))?;
                }
                return Ok(());
            }
            return Err(adoption_rejected(format!(
                "An unexpected copy occupies {}.",
                change.target
            )));
        }
        if !source_matches {
            return Err(adoption_rejected(format!(
                "The reviewed copy of {} could not be found.",
                change.source
            )));
        }
        let transfer_runner = self.drive.as_ref().map(|drive| {
            // Give the reviewed file time to transfer even at the lowest cap.
            let bytes = u64::try_from(change.expected.size).unwrap_or_default();
            let bytes_per_second = u64::from(self.limit.unwrap_or(1).max(1)) * 1024 * 1024;
            let seconds = bytes.div_ceil(bytes_per_second).min(u64::from(u32::MAX));
            drive
                .runner
                .with_command_timeout(ADOPTION_TREE_TIMEOUT + Duration::from_secs(seconds))
        });
        if change.literal_move {
            let tracked = AdoptionRunner {
                runner: source_runner,
                staging,
                state: &self.inner.state_dir,
            };
            source_request
                .move_adoption_file(&source_path, &target_path, &tracked)
                .map_err(compare_engine)?;
        } else if target_request.is_drive() {
            reject_symlinks_under_root("adoption source", Path::new("/"), Path::new(&source_path))?;
            let cloud_stage = format!("{}-staging/{index}", self.root(Side::DriveRecovery, id));
            let tracked = AdoptionRunner {
                runner: transfer_runner.as_ref().expect("Drive staging runner"),
                staging,
                state: &self.inner.state_dir,
            };
            target_request
                .stage_archive(Path::new(&source_path), &cloud_stage, self.limit, &tracked)
                .map_err(compare_engine)?;
            let uploaded = target_request
                .adoption_file(&cloud_stage, target_runner)
                .map_err(compare_engine)?;
            if !version_matches(uploaded.as_ref(), change, false)? {
                return Err(adoption_rejected("The uploaded copy failed verification."));
            }
            target_request
                .move_adoption_file(
                    &cloud_stage,
                    &target_path,
                    &AdoptionRunner {
                        runner: target_runner,
                        ..tracked
                    },
                )
                .map_err(compare_engine)?;
        } else {
            let tracked = AdoptionRunner {
                runner: transfer_runner
                    .as_ref()
                    .filter(|_| source_request.is_drive())
                    .map_or(source_runner, |runner| runner),
                staging,
                state: &self.inner.state_dir,
            };
            self.copy_to_local(
                (source_request, &tracked),
                &source_path,
                Path::new(&target_path),
                (id, index),
                change,
            )?;
        }
        if !version_matches(target()?.as_ref(), change, change.literal_move)?
            || (change.literal_move && source()?.is_some())
        {
            return Err(adoption_rejected(format!(
                "FolderSync stopped while checking {}.",
                change.target
            )));
        }
        Ok(())
    }

    fn local_item(&self, path: &Path) -> Result<Option<LsJsonEntry>, ManagerError> {
        reject_symlinks_under_root("adoption file", Path::new("/"), path)?;
        self.local
            .adoption_file(absolute_argument(path)?, &self.runner)
            .map_err(compare_engine)
    }

    fn copy_to_local(
        &self,
        (request, runner): (&LsJsonRequest, &dyn ProcessRunner),
        source: &str,
        target: &Path,
        step: (&str, usize),
        change: &Change,
    ) -> Result<(), ManagerError> {
        let stage = local_staging(target, step)?;
        let payload = stage.join("payload");
        if self.local_item(&payload)?.is_none() {
            request
                .stage_adoption_download(source, &payload, self.limit, runner)
                .map_err(compare_engine)?;
        }
        if !version_matches(self.local_item(&payload)?.as_ref(), change, false)? {
            return Err(adoption_rejected("The staged copy failed verification."));
        }
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&payload)
            .map_err(compare_io)?
            .sync_all()
            .map_err(compare_io)?;
        move_local_without_overwrite(&payload, target)?;
        remove_empty_stage(&stage)
    }

    fn move_local_change(
        &self,
        change: &Change,
        source: &Path,
        target: &Path,
        runner: &dyn ProcessRunner,
        (id, index): (&str, usize),
    ) -> Result<(), ManagerError> {
        let holding_id = format!("{id}-original");
        let holding_dir = local_stage_path(source, (&holding_id, index));
        let holding = holding_dir.join("payload");
        let mut held = self.local_item(&holding)?;
        let live = self.local_item(source)?;
        let recovery = self.local_item(target)?;
        if recovery.is_none() {
            if held.is_none() && version_matches(live.as_ref(), change, true)? {
                let (from, _) = checked_parent(source, false)?;
                let (to, _) = checked_parent(target, true)?;
                if from.metadata().map_err(compare_io)?.dev()
                    == to.metadata().map_err(compare_io)?.dev()
                {
                    move_local_without_overwrite(source, target)?;
                } else {
                    // Preserve the original on its own volume until the other
                    // volume has an independently verified Recovery copy.
                    let parent = target.parent().expect("checked parent");
                    let free = writable_directory_space(parent)?.free_bytes;
                    if free < (change.expected.size as u64).saturating_add(MIN_FREE_BYTES) {
                        return Err(adoption_rejected(
                            "There is not enough space on the Recovery drive.",
                        ));
                    }
                    local_staging(source, (&holding_id, index))?;
                    move_local_without_overwrite(source, &holding)?;
                    held = self.local_item(&holding)?;
                }
            } else if live.is_some() || held.is_none() {
                return Err(adoption_rejected(format!(
                    "The reviewed copy of {} could not be found.",
                    change.source
                )));
            }
            if let Some(entry) = &held {
                if !version_matches(Some(entry), change, false)? {
                    return Err(adoption_rejected(
                        "The original awaiting Recovery could not be verified.",
                    ));
                }
                self.copy_to_local(
                    (&self.local, runner),
                    absolute_argument(&holding)?,
                    target,
                    (id, index),
                    change,
                )?;
            }
        }
        if !version_matches(self.local_item(target)?.as_ref(), change, true)?
            || self.local_item(source)?.is_some()
        {
            return Err(adoption_rejected(format!(
                "FolderSync could not verify the move of {}.",
                change.source
            )));
        }
        remove_empty_stage(&local_stage_path(target, (id, index)))?;
        if let Some(entry) = held {
            if !version_matches(Some(&entry), change, false)? {
                return Err(adoption_rejected(
                    "The original awaiting Recovery could not be verified.",
                ));
            }
            fs::remove_file(holding).map_err(compare_io)?;
        }
        remove_empty_stage(&holding_dir)
    }

    fn verify_live(
        &self,
        resolution: &Resolution,
        align_times: bool,
    ) -> Result<(Vec<LsJsonEntry>, Vec<LsJsonEntry>), ManagerError> {
        let read = |side| {
            let (request, runner) = self.request(side);
            request
                .list_adoption_files(
                    &self.root(side, ""),
                    Some(&self.generation.filters_file_path),
                    runner,
                )
                .map_err(compare_engine)
        };
        let mac = inventory(read(Side::Mac)?)?;
        let drive = inventory(read(Side::Drive)?)?;
        for entries in [&mac, &drive] {
            let expected = entries
                .iter()
                .filter(|(path, _)| *path != ACCESS_MARKER_FILENAME)
                .map(|(path, entry)| Ok((path.clone(), Contents::of(entry)?)))
                .collect::<Result<BTreeMap<_, _>, ManagerError>>()?;
            if expected != resolution.expected {
                return Err(adoption_rejected(
                    "The folders changed before they could be verified.",
                ));
            }
        }
        if let Some(drive) = &self.drive {
            verify_drive_generation(drive, self.mapping, self.generation)
                .map_err(|(_, error)| *error)?;
        }
        if align_times {
            if !mac.contains_key(ACCESS_MARKER_FILENAME)
                || !drive.contains_key(ACCESS_MARKER_FILENAME)
            {
                return Err(adoption_rejected(
                    "The sync access markers could not be checked.",
                ));
            }
            for (name, file) in mac {
                check_preview_cancellation(self.control)?;
                let paired = drive
                    .get(&name)
                    .ok_or_else(|| adoption_rejected("A matching file could not be checked."))?;
                let target_time = DateTime::parse_from_rfc3339(&paired.mod_time)
                    .map_err(|_| adoption_rejected("A file date could not be read."))?;
                let current_time = DateTime::parse_from_rfc3339(&file.mod_time)
                    .map_err(|_| adoption_rejected("A file date could not be read."))?;
                if target_time != current_time {
                    let path = self.generation.config.path1.join(name);
                    reject_symlinks_under_root(
                        "adoption file",
                        &self.generation.config.path1,
                        &path,
                    )?;
                    let opened = fs::OpenOptions::new()
                        .read(true)
                        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                        .open(path)
                        .map_err(compare_io)?;
                    let metadata = opened.metadata().map_err(compare_io)?;
                    if !metadata.is_file()
                        || metadata.nlink() != 1
                        || metadata.len() as i64 != file.size
                        || DateTime::<Utc>::from(metadata.modified().map_err(compare_io)?)
                            != current_time
                    {
                        return Err(adoption_rejected(
                            "A file changed while its date was being checked.",
                        ));
                    }
                    opened
                        .set_modified(SystemTime::from(target_time))
                        .map_err(compare_io)?;
                }
            }
            return self.verify_live(resolution, false);
        }
        Ok((mac.into_values().collect(), drive.into_values().collect()))
    }

    fn verify_baseline_log(&self, run: &RunRecord) -> Result<(), ManagerError> {
        let path = reject_symlinks_under_root(
            "adoption baseline log",
            &self.inner.state_dir,
            &run.log_path,
        )?;
        let log = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
            .map_err(compare_io)?;
        let mut stats = None;
        for line in BufReader::new(log).lines() {
            if let LogEvent::Structured(event) = parse_log_line(&line.map_err(compare_io)?)
                && event.stats.is_some()
            {
                stats = event.stats;
            }
        }
        if stats.is_none_or(|stats| {
            stats.transfers != 0
                || stats.bytes != 0
                || stats.deletes != 0
                || stats.deleted_dirs != 0
                || stats.renames != 0
        }) {
            return Err(adoption_rejected(
                "The baseline did not confirm zero transfers and deletions.",
            ));
        }
        Ok(())
    }
}

fn load_checkpoint(state: &Path, path: &Path) -> Result<usize, ManagerError> {
    let path = reject_symlinks_under_root("adoption checkpoint", state, path)?;
    let file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(compare_io(error)),
    };
    if !file.metadata().map_err(compare_io)?.is_file() {
        return Err(adoption_rejected(
            "The saved adoption checkpoint is unavailable.",
        ));
    }
    serde_json::from_reader(file.take(64)).map_err(|error| {
        adoption_rejected(format!(
            "Could not read the saved adoption checkpoint: {error}."
        ))
    })
}

fn checked_parent(path: &Path, create: bool) -> Result<(fs::File, &str), ManagerError> {
    let parent = path
        .parent()
        .ok_or_else(|| adoption_rejected("A file has no parent folder."))?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| adoption_rejected("A filename could not be read."))?;
    if !create {
        return Ok((open_absolute_dir(parent)?, name));
    }
    let mut directory = open_absolute_dir(Path::new("/"))?;
    for component in parent.components().skip(1) {
        let std::path::Component::Normal(leaf) = component else {
            return Err(adoption_rejected(
                "A destination has an invalid folder name.",
            ));
        };
        create_directory_at(&directory, leaf, 0o755)?;
        directory = open_child_dir(&directory, leaf)?;
    }
    Ok((directory, name))
}

fn create_directory_at(
    dir: &fs::File,
    name: &std::ffi::OsStr,
    mode: libc::mode_t,
) -> Result<(), ManagerError> {
    use std::os::fd::AsRawFd;
    let name = std::ffi::CString::new(name.as_encoded_bytes())
        .map_err(|_| adoption_rejected("A destination has an invalid folder name."))?;
    // SAFETY: mkdirat receives a live directory descriptor and one validated name.
    if unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), mode) } == 0 {
        return dir.sync_all().map_err(compare_io);
    }
    let error = io::Error::last_os_error();
    if error.kind() == io::ErrorKind::AlreadyExists {
        Ok(())
    } else {
        Err(compare_io(error))
    }
}

fn move_local_without_overwrite(source: &Path, target: &Path) -> Result<(), ManagerError> {
    let (from, source_name) = checked_parent(source, false)?;
    let (to, target_name) = checked_parent(target, true)?;
    rename_exclusive(&from, source_name, &to, target_name)?;
    from.sync_all().map_err(compare_io)?;
    to.sync_all().map_err(compare_io)
}

fn local_staging(target: &Path, step: (&str, usize)) -> Result<PathBuf, ManagerError> {
    let (parent, _) = checked_parent(target, true)?;
    let path = local_stage_path(target, step);
    let name = path.file_name().expect("stage is named");
    create_directory_at(&parent, name, 0o700)?;
    let info = open_child_dir(&parent, name)?
        .metadata()
        .map_err(compare_io)?;
    if info.mode() & 0o777 != 0o700 {
        return Err(adoption_rejected(
            "The private copy folder could not be verified.",
        ));
    }
    Ok(path)
}

fn local_stage_path(target: &Path, (id, index): (&str, usize)) -> PathBuf {
    target.with_file_name(format!(".foldersync-adoption-{id}-{index}"))
}

fn remove_empty_stage(path: &Path) -> Result<(), ManagerError> {
    reject_symlinks_under_root("adoption staging", Path::new("/"), path)?;
    match fs::remove_dir(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(compare_io(error)),
    }
}

fn version_matches(
    entry: Option<&LsJsonEntry>,
    change: &Change,
    identity: bool,
) -> Result<bool, ManagerError> {
    let Some(entry) = entry else {
        return Ok(false);
    };
    Ok(!entry.is_dir
        && Contents::of(entry)? == change.expected
        && (!identity || change.source_id.is_none() || entry.id == change.source_id))
}

struct AdoptionRunner<'a> {
    runner: &'a dyn ProcessRunner,
    staging: &'a Path,
    state: &'a Path,
}

impl ProcessRunner for AdoptionRunner<'_> {
    fn spawn(
        &self,
        spec: &rclone_adapter::ProcessSpec,
        options: SpawnOptions,
    ) -> Result<rclone_adapter::RunHandle, rclone_adapter::ProcessError> {
        let mut spec = spec.clone();
        spec.args
            .extend(["--cache-dir".into(), self.staging.as_os_str().into()]);
        let saved = |evidence: serde_json::Value| {
            write_private_file_atomic_under(
                "adoption child",
                self.state,
                &self.staging.join("child.json"),
                evidence.to_string().as_bytes(),
            )
            .and_then(|()| {
                open_absolute_dir(self.staging)?
                    .sync_all()
                    .map_err(compare_io)
            })
            .map_err(|error| rclone_adapter::ProcessError::Spawn {
                program: spec.program.clone(),
                source: io::Error::other(error),
            })
        };
        saved(serde_json::json!({ "phase": "starting", "program": spec.program }))?;
        let handle = self.runner.spawn(&spec, options)?;
        let identity = handle.identity();
        let evidence = serde_json::json!({
            "phase": "spawned",
            "pid": identity.pid,
            "process_start": identity.start_time.map(|start| format!("{start:?}")),
            "program": identity.executable,
        });
        if let Err(error) = saved(evidence) {
            let _ = handle.stop_handle().force_stop(Duration::ZERO);
            let _ = handle.wait();
            return Err(error);
        }
        Ok(handle)
    }
}
