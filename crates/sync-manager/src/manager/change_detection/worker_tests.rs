use super::*;
use crate::{
    FixedClock,
    drive_changes::tests::{fake_server, server},
    platform::{DiskSpaceInfo, FakeProcessInspector},
    secrets::{InMemorySecretStore, SecretStore, SecretString, scoped_credential_key},
    store::RunHistoryEntry,
};
use rclone_adapter::{
    FakeProcessRunner, FakeRunScript, ImportRemoteSpec, PasswordCommand, ProcessError,
    ProcessRunner, ProcessSpec, RunHandle, import_single_remote_into_encrypted_config,
    pinned_binary_path, qualify_binary,
};
use std::{
    os::unix::fs::PermissionsExt,
    sync::atomic::{AtomicU64, AtomicUsize},
};
use sync_core::{AccessMarker, VolumeIdentity, VolumeKind};

const ROOT: &str =
    r#"{"id":"test-root","mimeType":"application/vnd.google-apps.folder","trashed":false}"#;
const START: &str = r#"{"startPageToken":"frontier"}"#;
const CLEAN: &str = r#"{"newStartPageToken":"frontier","changes":[]}"#;
const CHANGED: &str =
    r#"{"newStartPageToken":"changed","changes":[{"fileId":"moved","removed":true}]}"#;
const LATER: &str = "2099-01-01T00:00:00Z";
const FIXTURE_DRIVE_FOLDERS: usize = 15;

struct ParkedWatcher(mpsc::Receiver<()>);

impl LocalChangeWatcher for ParkedWatcher {
    fn set_roots(&mut self, _: &BTreeSet<PathBuf>) {}

    fn take_changed_roots(&mut self) -> BTreeSet<PathBuf> {
        let _ = self.0.recv();
        BTreeSet::new()
    }
}

struct TestVolume {
    volume: MountedVolume,
    external: Option<MountedVolume>,
    present: AtomicBool,
    probes: AtomicUsize,
}

impl VolumeProbe for TestVolume {
    fn probe(&self, path: &Path) -> io::Result<MountedVolume> {
        if std::thread::current().name() == Some("foldersync-worker") {
            self.probes.fetch_add(1, Ordering::SeqCst);
        }
        self.present
            .load(Ordering::SeqCst)
            .then(|| {
                self.external
                    .as_ref()
                    .filter(|v| path.starts_with(&v.mount_path))
                    .unwrap_or(&self.volume)
                    .clone()
            })
            .ok_or(io::ErrorKind::NotFound.into())
    }

    fn find(&self, binding: &LocalBinding) -> io::Result<Option<MountedVolume>> {
        Ok(self.present.load(Ordering::SeqCst).then(|| {
            self.external
                .as_ref()
                .filter(|v| v.identity == binding.volume)
                .unwrap_or(&self.volume)
                .clone()
        }))
    }
}

#[derive(Default)]
struct TestJournal {
    tree: AtomicU64,
    revision: AtomicU64,
    edited_root: Mutex<Option<PathBuf>>,
    available: AtomicBool,
    checkpoints: AtomicUsize,
    gate: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
}

impl TestJournal {
    fn hold_next(&self) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (started, wait) = mpsc::channel();
        let (release, proceed) = mpsc::channel();
        *self.gate.lock().unwrap() = Some((started, proceed));
        (wait, release)
    }
}

impl LocalJournal for Arc<TestJournal> {
    fn checkpoint(&self, path: &Path, volume: &MountedVolume) -> Option<LocalCheckpoint> {
        self.checkpoints.fetch_add(1, Ordering::SeqCst);
        let pending = self.gate.lock().unwrap().take();
        if let Some((started, proceed)) = pending {
            started.send(()).unwrap();
            proceed.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        self.available.load(Ordering::SeqCst).then(|| {
            let mut point = LocalCheckpoint::fixture(
                Uuid::from_u128(self.tree.load(Ordering::SeqCst).into()),
                if self
                    .edited_root
                    .lock()
                    .unwrap()
                    .as_deref()
                    .is_none_or(|root| root == path)
                {
                    self.revision.load(Ordering::SeqCst)
                } else {
                    0
                },
            );
            point.journal_id.clone_from(&volume.identity.stable_id);
            point
        })
    }
}

struct TestRunner {
    config: PathBuf,
    marker: String,
    runs: AtomicUsize,
    root_lists: AtomicUsize,
    drive_calls: AtomicUsize,
    marker_gate: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
    next_token_config: Mutex<Option<Vec<u8>>>,
    bisync_gate: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
}

impl ProcessRunner for TestRunner {
    fn spawn(&self, spec: &ProcessSpec, options: SpawnOptions) -> Result<RunHandle, ProcessError> {
        let args = &spec.args;
        let mut script = FakeRunScript::default();
        match args[0].to_str().unwrap() {
            // Qualification uses only the pinned local version probe.
            "version" => return RealProcessRunner.spawn(spec, options),
            "lsjson" => {
                self.drive_calls.fetch_add(1, Ordering::SeqCst);
                let directory = |name: &str, id: &str| serde_json::json!({"Name":name,"Path":name,"IsDir":true,"ID":id,"Size":0});
                let remote = args
                    .iter()
                    .find_map(|arg| arg.to_str().filter(|text| text.starts_with("household:")))
                    .unwrap();
                let entries = match remote {
                    "household:" => {
                        self.root_lists.fetch_add(1, Ordering::SeqCst);
                        if let Some(bytes) = self.next_token_config.lock().unwrap().take() {
                            fs::write(&self.config, bytes).unwrap();
                        }
                        vec![
                            directory("Data", "data-id"),
                            directory("Recovery", "recovery-id"),
                        ]
                    }
                    "household:Data" => (0..=FIXTURE_DRIVE_FOLDERS)
                        .map(|i| {
                            let suffix = if i == 0 { String::new() } else { i.to_string() };
                            directory(
                                &format!("Research{suffix}"),
                                &format!("research-id{suffix}"),
                            )
                        })
                        .collect(),
                    "household:Recovery" => (0..=FIXTURE_DRIVE_FOLDERS)
                        .map(|i| {
                            let suffix = if i == 0 { String::new() } else { i.to_string() };
                            directory(
                                &format!("research-id{suffix}"),
                                &format!("collection-recovery-id{suffix}"),
                            )
                        })
                        .collect(),
                    path if path.starts_with("household:Recovery/research-id") => {
                        vec![directory("test-device", "device-recovery-id")]
                    }
                    path if path.starts_with("household:Data/Research") => {
                        vec![serde_json::json!({
                            "Name": ACCESS_MARKER_FILENAME, "Path": ACCESS_MARKER_FILENAME,
                            "IsDir": false, "ID": "marker-id", "Size": self.marker.len() + 2 * path.trim_start_matches("household:Data/Research").len(),
                        })]
                    }
                    path => panic!("Unexpected fixture listing: {path}"),
                };
                script.lines.push(OutputLine {
                    stream: StreamKind::Stdout,
                    text: serde_json::to_string(&entries).unwrap(),
                    truncated: false,
                });
            }
            "copyto" => {
                self.drive_calls.fetch_add(1, Ordering::SeqCst);
                if let Some((started, proceed)) = self.marker_gate.lock().unwrap().take() {
                    started.send(()).unwrap();
                    proceed.recv_timeout(Duration::from_secs(5)).unwrap();
                }
                let source = args
                    .iter()
                    .position(|arg| {
                        arg.to_str().is_some_and(|arg| {
                            arg.starts_with("household:Data/Research")
                                && arg.ends_with("/RCLONE_TEST")
                        })
                    })
                    .unwrap();
                let folder = args[source].to_str().unwrap();
                let suffix = folder
                    .trim_start_matches("household:Data/Research")
                    .trim_end_matches("/RCLONE_TEST");
                fs::write(
                    &args[source + 1],
                    self.marker
                        .replace("research-id", &format!("research-id{suffix}"))
                        .replace("Data/Research", &format!("Data/Research{suffix}")),
                )
                .unwrap();
            }
            "bisync" => {
                let flag_path = |flag: &str| {
                    PathBuf::from(&args[args.iter().position(|arg| arg == flag).unwrap() + 1])
                };
                if let Some((started, proceed)) = self.bisync_gate.lock().unwrap().take() {
                    started.send(()).unwrap();
                    proceed.recv_timeout(Duration::from_secs(5)).unwrap();
                }
                let workdir = flag_path("--workdir");
                for side in ["path1", "path2"] {
                    fs::write(
                        workdir.join(format!("fixture.{side}.lst")),
                        "# bisync listing v1 from 2026-01-01T00:00:00.000000000+0000\n",
                    )
                    .unwrap();
                }
                fs::write(
                    flag_path("--filters-file").with_extension("txt.md5"),
                    "fixture",
                )
                .unwrap();
                self.runs.fetch_add(1, Ordering::SeqCst);
                script.identity.executable = spec.program.clone();
            }
            other => panic!("Unexpected fixture command: {other}"),
        }
        let runner = FakeProcessRunner::new();
        runner.push_run(script);
        runner.spawn(spec, options)
    }
}

struct Fixture {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    state: PathBuf,
    binary: PathBuf,
    helper: PasswordCommand,
    clock: Arc<FixedClock>,
    runner: Arc<TestRunner>,
    secrets: Arc<InMemorySecretStore>,
    volume: Arc<TestVolume>,
    journal: Arc<TestJournal>,
    mapping: MappingId,
    account: AccountId,
    parked_watcher: Option<mpsc::Sender<()>>,
    manager: Option<SyncManager>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.close();
    }
}

impl Fixture {
    fn new() -> Option<Self> {
        let binary = pinned_binary_path()?;
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let state = root.join("state");
        let store = SqliteStateStore::open(&state.join("state.sqlite")).unwrap();
        let account = AccountId::new("fixture-account");
        let mapping_id = MappingId::new("fixture-mapping");
        let generation_id = GenerationId::new("fixture-generation");
        let now = "2026-01-01T00:00:00Z";
        let device = DeviceRecord {
            id: DeviceId::new("test-device"),
            name: "Fixture".into(),
            created_at: now.into(),
        };
        store.ensure_device(&device).unwrap();
        let collection = CloudCollection {
            display_path: "Data/Research".into(),
            folder_id: "research-id".into(),
            ancestor_ids: vec!["test-root".into(), "data-id".into()],
        };
        let marker = AccessMarker::from_collection(&collection).format();
        let identity = VolumeIdentity::new(VolumeKind::Internal, "fixture-volume");
        let binding = LocalBinding {
            volume: identity.clone(),
            mount_path: root.clone(),
            relative_dir: "local".into(),
        };
        let local = binding.resolved_path();
        let recovery = root.join("recovery");
        let generation_root = state.join("mappings/fixture-mapping/generation-1");
        let workdir = generation_root.join("bisync");
        for dir in [&local, &recovery, &workdir] {
            fs::create_dir_all(dir).unwrap();
        }
        let config_path = state.join("accounts/fixture-account/rclone.conf");
        store
            .upsert_account(&AccountRecord {
                id: account.clone(),
                display_name: "Fixture Drive".into(),
                kind: "drive".into(),
                remote_name: "household".into(),
                remote_root_folder_id: "test-root".into(),
                config_path: config_path.clone(),
                auth_status: "ready".into(),
                created_at: now.into(),
                updated_at: now.into(),
            })
            .unwrap();
        let password_helper = root.join("fixture-helper");
        fs::write(
            &password_helper,
            "#!/bin/sh\nprintf '%s\\n' fixture-passphrase\n",
        )
        .unwrap();
        fs::set_permissions(&password_helper, fs::Permissions::from_mode(0o700)).unwrap();
        let helper = PasswordCommand::new(password_helper, vec![]).unwrap();
        fs::write(local.join(ACCESS_MARKER_FILENAME), &marker).unwrap();
        let config = ConfigGeneration {
            path1: local,
            path2: "household:Data/Research".into(),
            remote_root_folder_id: "test-root".into(),
            selected_folder_id: collection.folder_id.clone(),
            local_binding: binding.clone(),
            effective_filters: BTreeSet::new(),
            compare_policy: ComparePolicy::SizeModtime,
            supported_types: SupportedTypesPolicy::default(),
            conflict_policy: ConflictPolicy::default(),
            recovery_policy: RecoveryPolicy::default(),
            engine_compatibility: EngineCompatibility {
                engine_name: "rclone".into(),
                engine_version: "1.76.0".into(),
                profile_version: ENGINE_PROFILE_VERSION.into(),
            },
        };
        let mapping = MappingRecord {
            id: mapping_id.clone(),
            device_id: device.id.clone(),
            account_id: account.clone(),
            collection,
            local_binding: binding,
            remote_endpoint_kind: "drive_remote".into(),
            remote_endpoint_value: config.path2.clone(),
            local_recovery_root: recovery,
            cloud_recovery_path: "household:Recovery/research-id".into(),
            previous_local_recovery_roots: vec![],
            schedule_interval_secs: 60,
            scheduling_enabled: true,
            state: MappingState::new(Readiness::Ready, Execution::Idle, Intent::Enabled),
            active_generation_id: Some(generation_id.clone()),
            exclusions: vec![],
            archive_folders: ArchiveChoices::new(),
            archived_originals_root: None,
            max_delete_percent: 10,
            last_run_id: None,
            last_run_outcome: None,
            last_run_completed_at: None,
            last_run_summary_text: None,
            unreviewed_conflict_run_id: None,
            created_at: now.into(),
            updated_at: now.into(),
        };
        store.insert_mapping(&mapping).unwrap();
        let generation = GenerationRecord {
            id: generation_id,
            mapping_id: mapping_id.clone(),
            generation_number: 1,
            fingerprint: config.fingerprint().to_hex(),
            config,
            initial_direction: Some("path1".into()),
            workdir_path: workdir,
            filters_file_path: generation_root.join("filters.txt"),
            created_at: now.into(),
        };
        store.insert_generation(&generation).unwrap();
        fs::write(&generation.filters_file_path, "").unwrap();
        write_binding_marker(&state, &generation).unwrap();
        let secrets = Arc::new(InMemorySecretStore::new());
        secrets
            .create_secret(
                &scoped_credential_key(device.id.as_str(), account.as_str()).unwrap(),
                &SecretString::new("fixture-passphrase"),
            )
            .unwrap();
        let fixture = Self {
            _tmp: tmp,
            state,
            root: root.clone(),
            binary,
            helper,
            clock: Arc::new(FixedClock::new(now.parse().unwrap())),
            runner: Arc::new(TestRunner {
                config: config_path,
                marker,
                runs: AtomicUsize::new(0),
                root_lists: AtomicUsize::new(0),
                drive_calls: AtomicUsize::new(0),
                marker_gate: Mutex::new(None),
                next_token_config: Mutex::new(None),
                bisync_gate: Mutex::new(None),
            }),
            secrets,
            volume: Arc::new(TestVolume {
                volume: MountedVolume {
                    identity,
                    mount_path: root,
                    display_name: "Fixture volume".into(),
                    filesystem: "APFS".into(),
                    space: DiskSpaceInfo {
                        total_bytes: 20_000_000_000,
                        free_bytes: 10_000_000_000,
                    },
                },
                external: None,
                present: AtomicBool::new(true),
                probes: AtomicUsize::new(0),
            }),
            journal: Arc::new(TestJournal {
                available: AtomicBool::new(true),
                ..TestJournal::default()
            }),
            mapping: mapping_id,
            account,
            manager: None,
            parked_watcher: None,
        };
        let token_config = fixture.encrypted_bearer("initial-bearer", LATER);
        fs::create_dir_all(fixture.runner.config.parent().unwrap()).unwrap();
        fs::write(&fixture.runner.config, token_config).unwrap();
        fs::set_permissions(&fixture.runner.config, fs::Permissions::from_mode(0o600)).unwrap();
        Some(fixture)
    }

    fn encrypted_bearer(&self, bearer: &str, expiry: &str) -> Vec<u8> {
        // Local config encryption only. The mock handles every Drive operation.
        let temp = tempfile::tempdir_in(&self.root).unwrap();
        let source = temp.path().join("source.conf");
        let encrypted = temp.path().join("private/rclone.conf");
        fs::write(&source, format!(
            "[household]\ntype = drive\nroot_folder_id = test-root\ntoken = {{\"access_token\":\"{bearer}\",\"expiry\":\"{expiry}\"}}\n",
        )).unwrap();
        import_single_remote_into_encrypted_config(
            &qualify_binary(&self.binary).unwrap(),
            &RealProcessRunner,
            &ImportRemoteSpec {
                source_config_path: source,
                source_remote_name: "household".into(),
                target_remote_name: "household".into(),
                target_config_path: encrypted.clone(),
                lock_path: encrypted.with_file_name("config.lock"),
                password_command: self.helper.clone(),
                override_root_folder_id: None,
                allow_global_default_source: false,
            },
        )
        .unwrap();
        fs::read(encrypted).unwrap()
    }

    fn add_mappings(&self, count: usize) -> Vec<MappingId> {
        let store = SqliteStateStore::open(&self.state.join("state.sqlite")).unwrap();
        let template = store.get_mapping(&self.mapping).unwrap().unwrap();
        let generation_template = active_generation(&store, &template).unwrap().unwrap();
        let mut ids = vec![self.mapping.clone()];
        for i in 1..count {
            let mut mapping = template.clone();
            let mut generation = generation_template.clone();
            mapping.id = MappingId::new(format!("fixture-mapping-{i}"));
            mapping.collection.display_path = format!("Data/Research{i}");
            mapping.collection.folder_id = format!("research-id{i}");
            mapping.local_binding.relative_dir = format!("local-{i}").into();
            if let Some(volume) = &self.volume.external {
                mapping.local_binding.volume.clone_from(&volume.identity);
                mapping
                    .local_binding
                    .mount_path
                    .clone_from(&volume.mount_path);
            }
            mapping.local_recovery_root = mapping
                .local_binding
                .mount_path
                .join(format!("recovery-{i}"));
            mapping.remote_endpoint_value = format!("household:Data/Research{i}");
            mapping.cloud_recovery_path = format!("household:Recovery/research-id{i}");
            generation.id = GenerationId::new(format!("fixture-generation-{i}"));
            generation.mapping_id = mapping.id.clone();
            mapping.active_generation_id = Some(generation.id.clone());
            generation.config.path1 = mapping.local_binding.resolved_path();
            generation.config.path2 = mapping.remote_endpoint_value.clone();
            generation.config.selected_folder_id = mapping.collection.folder_id.clone();
            generation.config.local_binding = mapping.local_binding.clone();
            generation.fingerprint = generation.config.fingerprint().to_hex();
            let generation_root = self
                .state
                .join("mappings")
                .join(mapping.id.as_str())
                .join("generation-1");
            generation.workdir_path = generation_root.join("bisync");
            generation.filters_file_path = generation_root.join("filters.txt");
            for dir in [
                &generation.config.path1,
                &mapping.local_recovery_root,
                &generation.workdir_path,
            ] {
                fs::create_dir_all(dir).unwrap();
            }
            fs::write(&generation.filters_file_path, "").unwrap();
            fs::write(
                generation.config.path1.join(ACCESS_MARKER_FILENAME),
                AccessMarker::from_collection(&mapping.collection).format(),
            )
            .unwrap();
            store.insert_mapping(&mapping).unwrap();
            store.insert_generation(&generation).unwrap();
            write_binding_marker(&self.state, &generation).unwrap();
            ids.push(mapping.id);
        }
        ids
    }

    fn open(&mut self, drive_feed: DriveFeed) {
        let launcher = Arc::new(RealBisyncLauncher::with_process_runner(
            Some(self.binary.clone()),
            self.runner.clone(),
        ));
        self.open_with_launcher(drive_feed, launcher);
    }

    fn open_with_launcher(&mut self, drive_feed: DriveFeed, launcher: Arc<dyn BisyncLauncher>) {
        let mut cfg = ManagerConfig::with_state_dir(&self.state);
        cfg.clock = self.clock.clone();
        cfg.process_inspector = Arc::new(FakeProcessInspector::default());
        cfg.launcher = launcher;
        let mut accounts = AccountServiceConfig::with_state_dir(&self.state);
        accounts.secret_store = self.secrets.clone();
        accounts.process_runner = self.runner.clone();
        accounts.rclone_binary_override = Some(self.binary.clone());
        let helper = self.helper.clone();
        accounts.password_command_factory = Some(Arc::new(move |_| Ok(helper.clone())));
        let (sender, receiver) = mpsc::channel();
        self.parked_watcher = Some(sender);
        self.manager = Some(
            SyncManager::open_inner(
                cfg,
                self.volume.clone(),
                Box::new(ParkedWatcher(receiver)),
                Some(accounts),
                ChangeCheckSources {
                    drive_feed,
                    local_journal: Box::new(self.journal.clone()),
                },
            )
            .unwrap(),
        );
        self.manager().inner.state.lock().unwrap().live_online = true;
    }

    fn close(&mut self) {
        self.parked_watcher.take();
        self.manager.take();
    }

    fn manager(&self) -> &SyncManager {
        self.manager.as_ref().unwrap()
    }

    fn advance(&self, delta: TimeDelta) {
        self.clock.set(self.clock.now_utc() + delta);
    }

    fn tick(&self) {
        let inner = &self.manager().inner;
        schedule_tick(inner, &mut inner.state.lock().unwrap(), &BTreeSet::new()).unwrap();
    }

    fn seed_live(&self) {
        self.manager()
            .set_schedule_interval(self.mapping.clone(), 3600)
            .unwrap();
        self.seed_drive_cursor();
    }

    fn seed_drive_cursor(&self) {
        let mut guard = self.manager().inner.state.lock().unwrap();
        let account = guard.store.get_account(&self.account).unwrap().unwrap();
        assert!(
            guard
                .store
                .commit_drive_changes(
                    &account,
                    None,
                    Some("frontier"),
                    &DirtyMappings::Known(BTreeSet::new())
                )
                .unwrap()
        );
    }

    fn poll_live(&self) -> bool {
        let inner = &self.manager().inner;
        let account = next_account_poll(inner, &mut inner.state.lock().unwrap()).unwrap();
        account.is_some_and(|account| {
            watch_account(
                inner,
                &account,
                &ProcessControl::with_timeout(UNCHANGED_CHECK_TIMEOUT),
            )
            .unwrap()
        })
    }

    fn back_off_live_poll(&self) {
        // Model a prior poll failure so tests of inline observations exercise
        // fallback rather than waiting on a due background poll.
        let mut guard = self.manager().inner.state.lock().unwrap();
        let account = guard.store.get_account(&self.account).unwrap().unwrap();
        let mut watch = DriveWatch::new(account);
        watch.failures = 3;
        watch.finish(self.clock.now_utc(), &Err(FeedError::Unavailable));
        guard.drive_watches.insert(self.account.clone(), watch);
    }

    fn sample_local(&self) {
        let inner = &self.manager().inner;
        let candidates = local_watch_candidates(&inner.state.lock().unwrap()).unwrap();
        for (mapping, volume) in candidates {
            let point = self
                .journal
                .live_checkpoint(&mapping.local_binding.resolved_path(), &volume);
            record_local_watch(
                &mut inner.state.lock().unwrap(),
                mapping,
                point,
                self.clock.now_utc(),
            )
            .unwrap();
        }
    }

    fn idle(&self) {
        self.manager()
            .wait_until_idle(Duration::from_secs(10))
            .unwrap();
    }

    fn automatic(&self) {
        self.advance(TimeDelta::seconds(61));
        self.tick();
        self.idle();
    }

    fn runs(&self) -> usize {
        self.runner.runs.load(Ordering::SeqCst)
    }

    fn artifacts(&self) -> BTreeSet<std::ffi::OsString> {
        fs::read_dir(self.state.join("runs"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect()
    }

    fn skips(&self) -> usize {
        self.manager()
            .list_recent_run_history(&self.mapping, 30)
            .unwrap()
            .iter()
            .filter(|entry| matches!(entry, RunHistoryEntry::Skipped(_)))
            .count()
    }

    fn open_recovery_case(&self) {
        let guard = self.manager().inner.state.lock().unwrap();
        guard
            .store
            .insert_recovery_case(&RecoveryCaseRecord {
                id: "test-recovery".into(),
                mapping_id: self.mapping.clone(),
                run_id: None,
                status: "open".into(),
                reason_kind: "fixture-recovery".into(),
                cause: "Fixture evidence needs review.".into(),
                next_step: "Check the fixture.".into(),
                workdir_path: None,
                backup_dir1: None,
                backup_dir2: None,
                log_path: None,
                orphan_pid: None,
                created_at: self.clock.now_rfc3339(),
                resolved_at: None,
                resolution_note: None,
            })
            .unwrap();
    }
}

#[test]
fn configured_check_survives_bearer_renewal() {
    let Some(mut fx) = Fixture::new() else { return };
    let issued = fx.clock.now_utc();
    let expires = issued + TimeDelta::hours(1) + TimeDelta::seconds(61);
    let expiry = expires.to_rfc3339();
    fs::write(
        &fx.runner.config,
        fx.encrypted_bearer("one-hour-bearer", &expiry),
    )
    .unwrap();
    let (feed, requests) = server(&[
        (200, ROOT),
        (200, CLEAN),
        (200, ROOT),
        (200, CLEAN),
        (200, CLEAN),
    ]);
    fx.open(feed);
    fx.seed_live();
    fx.manager()
        .set_schedule_interval(fx.mapping.clone(), 60)
        .unwrap();
    assert!(fx.poll_live());
    fx.automatic();
    assert_eq!(fx.runs(), 1);
    let check_at = expires;
    fx.manager()
        .set_schedule_interval(fx.mapping.clone(), 3600)
        .unwrap();

    // The ordinary poll 28 seconds before expiry would land inside FolderSync's request
    // margin, before a pinned rclone listing can actually renew the bearer.
    fx.clock
        .set(expires - TimeDelta::minutes(2) + TimeDelta::seconds(2));
    assert!(fx.poll_live());
    fx.clock.set(expires - TimeDelta::seconds(28));
    let inner = &fx.manager().inner;
    let snapshot = {
        let guard = inner.state.lock().unwrap();
        build_snapshot(&guard, fx.clock.as_ref()).unwrap()
    };
    assert_eq!(snapshot.mappings[0].next_poll_at, Some(check_at));
    fx.tick();
    fx.idle();
    assert!(!fx.poll_live());
    assert_eq!(fx.skips(), 0);

    // Model rclone replacing the token only once the real expiry is close.
    fx.clock.set(expires - TimeDelta::seconds(5));
    *fx.runner.next_token_config.lock().unwrap() = Some(fx.encrypted_bearer(
        "renewed-bearer",
        &(fx.clock.now_utc() + TimeDelta::hours(1)).to_rfc3339(),
    ));
    assert!(fx.poll_live());
    let calls = fx.runner.drive_calls.load(Ordering::SeqCst);
    fx.clock.set(check_at);
    fx.tick();
    fx.idle();
    assert_eq!(fx.runs(), 1);
    assert_eq!(fx.skips(), 1);
    assert_eq!(fx.runner.drive_calls.load(Ordering::SeqCst), calls);
    let requests = requests.join().unwrap();
    assert_eq!(requests.len(), 5);
    assert!(
        requests[3]
            .to_ascii_lowercase()
            .contains("bearer one-hour-bearer")
    );
    assert!(
        requests[4]
            .to_ascii_lowercase()
            .contains("bearer renewed-bearer")
    );
}

#[test]
fn review1_two_accounts_can_renew_across_tick_and_poll_delays() {
    let Some(mut fx) = Fixture::new() else { return };
    let (feed, requests) = server(&[
        (200, ROOT),
        (200, CLEAN),
        (200, ROOT),
        (200, CLEAN),
        (200, CLEAN),
        (200, CLEAN),
        (200, CLEAN),
    ]);
    fx.open(feed);
    fx.seed_live();
    fx.manager()
        .set_schedule_interval(fx.mapping.clone(), 60)
        .unwrap();
    assert!(fx.poll_live());
    fx.automatic();
    assert_eq!(fx.runs(), 1);
    fx.manager()
        .set_schedule_interval(fx.mapping.clone(), 3600)
        .unwrap();
    let other_account = AccountId::new("second-account");
    let other_mapping = MappingId::new("second-mapping");
    let inner = &fx.manager().inner;
    {
        let mut guard = inner.state.lock().unwrap();
        let mut mapping = guard.store.get_mapping(&fx.mapping).unwrap().unwrap();
        let mut account = guard.store.get_account(&fx.account).unwrap().unwrap();
        account.id = other_account.clone();
        account.config_path = fx.state.join("accounts/second-account/rclone.conf");
        fs::create_dir_all(account.config_path.parent().unwrap()).unwrap();
        fs::write(
            &account.config_path,
            fx.encrypted_bearer("other-bearer", LATER),
        )
        .unwrap();
        fs::set_permissions(&account.config_path, fs::Permissions::from_mode(0o600)).unwrap();
        fx.secrets
            .create_secret(
                &scoped_credential_key(mapping.device_id.as_str(), other_account.as_str()).unwrap(),
                &SecretString::new("fixture-passphrase"),
            )
            .unwrap();
        guard.store.upsert_account(&account).unwrap();
        assert!(
            guard
                .store
                .commit_drive_changes(
                    &account,
                    None,
                    Some("frontier"),
                    &DirtyMappings::Known(BTreeSet::new()),
                )
                .unwrap()
        );
        mapping.id = other_mapping.clone();
        mapping.account_id = other_account.clone();
        guard.store.insert_mapping(&mapping).unwrap();
        let baseline = guard.skip_baselines[&fx.mapping].clone();
        let volume = guard.volumes[&fx.mapping].clone();
        let mut schedule = Schedule::new(baseline.generation_id.clone(), baseline.finished_at);
        schedule.local = Some(baseline.local.clone());
        schedule.synced_local = schedule.local.clone();
        schedule.local_checked_at = Some(baseline.finished_at);
        guard.schedules.insert(other_mapping.clone(), schedule);
        guard.skip_baselines.insert(other_mapping.clone(), baseline);
        guard.volumes.insert(other_mapping, volume);
    }
    fx.advance(TimeDelta::minutes(10));
    assert!(fx.poll_live(), "new account has first priority");
    fx.advance(TimeDelta::seconds(1));
    assert!(fx.poll_live(), "original account also polls");

    let tick = || {
        let mut guard = inner.state.lock().unwrap();
        schedule_tick(inner, &mut guard, &BTreeSet::new()).unwrap();
        guard.job_queue.len()
    };
    fx.advance(WATCH_POLL_INTERVAL + TimeDelta::seconds(3));
    assert_eq!(tick(), 0, "normal tick overhead must leave a renewal turn");
    assert!(fx.poll_live());
    fx.advance(TimeDelta::seconds(26));
    assert_eq!(tick(), 0, "the second account waited for one bounded poll");
    assert!(fx.poll_live());
    fx.idle();
    assert_eq!(fx.runs(), 1);
    assert_eq!(fx.skips(), 0);
    let requests = requests.join().unwrap();
    assert_eq!(requests.len(), 7);
    assert!(
        requests[5]
            .to_ascii_lowercase()
            .contains("bearer other-bearer")
    );
    assert!(
        requests[6]
            .to_ascii_lowercase()
            .contains("bearer initial-bearer")
    );
}

#[test]
fn review1_recovery_without_a_drive_watch_does_not_republish() {
    let Some(mut fx) = Fixture::new() else { return };
    let (feed, requests) = server(&[]);
    fx.open(feed);
    fx.open_recovery_case();
    let inner = &fx.manager().inner;
    let snapshot = {
        let mut guard = inner.state.lock().unwrap();
        publish_updated_snapshot(inner, &mut guard).unwrap()
    };
    assert_eq!(
        snapshot.mappings[0]
            .change_watch_unavailable_reason
            .as_deref(),
        Some("Review the sync recovery details to resume watching.")
    );
    assert!(inner.state.lock().unwrap().drive_watches.is_empty());
    fx.tick();
    fx.advance(TimeDelta::seconds(1));
    fx.tick();
    assert_eq!(fx.manager().snapshot().sequence, snapshot.sequence);
    assert!(requests.join().unwrap().is_empty());
}

#[test]
fn daily_safety_deadline_survives_changes_in_watch_health() {
    let Some(mut fx) = Fixture::new() else { return };
    let shared = r#"{"id":"test-root","mimeType":"application/vnd.google-apps.folder","trashed":false,"driveId":"workspace"}"#;
    let (feed, requests) = server(&[
        (200, ROOT),
        (200, CLEAN),
        (429, ""),
        (200, CLEAN),
        (200, shared),
    ]);
    fx.open(feed);
    fx.seed_live();
    fx.manager()
        .set_schedule_interval(fx.mapping.clone(), 60)
        .unwrap();
    assert!(fx.poll_live());
    fx.automatic();
    assert_eq!(fx.runs(), 1);
    fx.manager()
        .set_schedule_interval(fx.mapping.clone(), 86_400)
        .unwrap();

    let inner = &fx.manager().inner;
    let finished = fx.clock.now_utc();
    let snapshot = || {
        let guard = inner.state.lock().unwrap();
        build_snapshot(&guard, fx.clock.as_ref())
            .unwrap()
            .mappings
            .remove(0)
    };
    let next = || snapshot().next_poll_at;
    let daily = Some(finished + TimeDelta::days(1));
    assert_eq!(next(), daily);
    fx.journal.available.store(false, Ordering::SeqCst);
    fx.sample_local();
    assert_eq!(next(), daily, "dropped journal");
    fx.journal.available.store(true, Ordering::SeqCst);
    fx.journal.tree.store(1, Ordering::SeqCst);
    fx.sample_local();
    assert_eq!(next(), daily, "new stream has an uncovered gap");
    assert_eq!(
        snapshot().change_watch_unavailable_reason.as_deref(),
        Some("The next sync will cover changes the local watch may have missed.")
    );
    fx.journal.tree.store(0, Ordering::SeqCst);
    fx.sample_local();
    assert_eq!(next(), daily);

    {
        let mut guard = inner.state.lock().unwrap();
        let watch = guard.drive_watches.get_mut(&fx.account).unwrap();
        let old = watch
            .bearer_expires_at
            .replace(finished - TimeDelta::minutes(2));
        assert_eq!(
            build_snapshot(&guard, fx.clock.as_ref()).unwrap().mappings[0].next_poll_at,
            daily,
            "expired bearer"
        );
        guard
            .drive_watches
            .get_mut(&fx.account)
            .unwrap()
            .bearer_expires_at = old;
        guard.live_online = false;
    }
    assert_eq!(next(), daily, "offline");
    inner.state.lock().unwrap().live_online = true;
    fx.advance(TimeDelta::seconds(30));
    assert_eq!(next(), daily, "the overdue poll can still renew");
    assert!(fx.poll_live());
    assert_eq!(next(), daily, "failed poll with recent root proof");
    fx.advance(TimeDelta::seconds(180));
    assert!(fx.poll_live());
    assert_eq!(next(), daily);

    {
        let mut guard = inner.state.lock().unwrap();
        let BoundVolume::Present(original) = guard.volumes[&fx.mapping].clone() else {
            panic!("fixture volume should be present");
        };
        let mut network = original.clone();
        network.filesystem = "smbfs".into();
        guard
            .volumes
            .insert(fx.mapping.clone(), BoundVolume::Present(network));
        assert_eq!(
            build_snapshot(&guard, fx.clock.as_ref()).unwrap().mappings[0].next_poll_at,
            daily,
            "network volume"
        );
        guard
            .volumes
            .insert(fx.mapping.clone(), BoundVolume::Present(original));
    }
    fx.advance(ROOT_PROOF_INTERVAL);
    assert!(fx.poll_live());
    assert_eq!(next(), daily, "shared drive");
    assert_eq!(
        snapshot().change_watch_unavailable_reason.as_deref(),
        Some("Google Drive changes can't be watched for shared drives.")
    );
    assert_eq!(requests.join().unwrap().len(), 5);
}

#[test]
fn safety_net_clean_check_reuses_a_fresh_poll_without_drive_calls() {
    let Some(mut fx) = Fixture::new() else { return };
    let (feed, requests) = server(&[
        (200, ROOT),
        (200, CLEAN),
        (200, CLEAN),
        (200, ROOT),
        (200, CLEAN),
    ]);
    fx.open(feed);
    fx.seed_live();
    fx.manager()
        .set_schedule_interval(fx.mapping.clone(), 60)
        .unwrap();
    assert!(fx.poll_live());
    fx.automatic();
    assert_eq!(fx.runs(), 1);
    let before = fx.manager().snapshot().mappings[0].clone();
    fx.manager()
        .set_schedule_interval(fx.mapping.clone(), 3600)
        .unwrap();
    fx.advance(TimeDelta::minutes(5));
    assert!(fx.poll_live());
    fx.tick();
    fx.idle();
    assert_eq!(
        fx.skips(),
        0,
        "watched check still waits after five minutes"
    );
    assert_eq!(fx.runs(), 1);
    fx.clock.set(
        before
            .last_run_completed_at
            .as_deref()
            .unwrap()
            .parse::<DateTime<Utc>>()
            .unwrap()
            + TimeDelta::hours(1),
    );
    assert!(fx.poll_live());
    let root_lists = fx.runner.root_lists.load(Ordering::SeqCst);
    let drive_calls = fx.runner.drive_calls.load(Ordering::SeqCst);
    let checkpoints = fx.journal.checkpoints.load(Ordering::SeqCst);
    let volume_probes = fx.volume.probes.load(Ordering::SeqCst);
    fx.tick();
    fx.idle();

    assert_eq!(fx.skips(), 1);
    assert_eq!(fx.runs(), 1);
    let after = &fx.manager().snapshot().mappings[0];
    assert_eq!(after.last_run_id, before.last_run_id);
    assert_eq!(after.last_run_completed_at, before.last_run_completed_at);
    assert_eq!(
        fx.journal.checkpoints.load(Ordering::SeqCst) - checkpoints,
        2
    );
    assert_eq!(fx.volume.probes.load(Ordering::SeqCst) - volume_probes, 3);
    let requests = requests.join().unwrap();
    assert_eq!(requests.len(), 5);
    assert!(requests[2].contains("/changes?pageToken="));
    assert!(requests[3].contains("/files/test-root"));
    let drive_delta = fx.runner.drive_calls.load(Ordering::SeqCst) - drive_calls;
    let root_delta = fx.runner.root_lists.load(Ordering::SeqCst) - root_lists;
    assert_eq!(
        (drive_delta, root_delta),
        (0, 0),
        "(Drive commands, root listings)"
    );
    let checked_at = fx.clock.now_utc();
    fx.manager()
        .set_schedule_interval(fx.mapping.clone(), 86_400)
        .unwrap();
    fx.close();
    let (feed, requests) = server(&[]);
    fx.open(feed);
    assert_eq!(
        fx.manager().snapshot().mappings[0].next_poll_at,
        Some(checked_at + TimeDelta::days(1))
    );
    assert!(requests.join().unwrap().is_empty());
}

#[test]
fn failed_poll_keeps_configured_check_and_allows_fresh_unchanged_proof() {
    let Some(mut fx) = Fixture::new() else { return };
    let (feed, requests) = server(&[
        (200, ROOT),
        (200, CLEAN),
        (200, CLEAN),
        (429, ""),
        (200, ROOT),
        (200, CLEAN),
    ]);
    fx.open(feed);
    fx.seed_live();
    fx.manager()
        .set_schedule_interval(fx.mapping.clone(), 60)
        .unwrap();
    assert!(fx.poll_live());
    fx.automatic();
    assert_eq!(fx.runs(), 1);
    fx.manager()
        .set_schedule_interval(fx.mapping.clone(), 300)
        .unwrap();
    fx.advance(TimeDelta::seconds(299));
    assert!(fx.poll_live());
    fx.tick();
    fx.idle();
    assert_eq!(fx.runs(), 1);

    // Cross a healthy renewal boundary with the configured interval already
    // elapsed. The account poll gets one turn before the fallback can queue.
    fx.advance(WATCH_POLL_INTERVAL + TimeDelta::milliseconds(100));
    fx.tick();
    fx.idle();
    assert_eq!(fx.runs(), 1);
    assert!(fx.poll_live());
    fx.tick();
    fx.idle();
    assert_eq!(fx.runs(), 1);
    assert_eq!(
        fx.skips(),
        1,
        "the configured check acquired clean evidence after the failed poll"
    );
    assert_eq!(requests.join().unwrap().len(), 6);
}

#[test]
fn review2_stale_watch_falls_back_to_an_observation_before_skipping() {
    let Some(mut fx) = Fixture::new() else { return };
    let (feed, requests) = server(&[(200, ROOT), (200, CLEAN), (200, ROOT), (200, CLEAN)]);
    fx.open(feed);
    fx.seed_live();
    fx.manager()
        .set_schedule_interval(fx.mapping.clone(), 60)
        .unwrap();
    assert!(fx.poll_live());
    fx.automatic();
    assert_eq!(fx.runs(), 1);
    fx.advance(TimeDelta::seconds(30)); // Pass the bounded renewal window.
    fx.back_off_live_poll();
    fx.automatic();
    assert_eq!(
        fx.runs(),
        1,
        "the fresh fallback observation should allow a skip"
    );
    assert_eq!(fx.skips(), 1);
    assert_eq!(requests.join().unwrap().len(), 4);
}

#[test]
fn review2_pending_change_counts_down_to_the_retry_deadline() {
    let Some(mut fx) = Fixture::new() else { return };
    let (feed, requests) = server(&[(200, ROOT), (200, CLEAN)]);
    fx.open(feed);
    fx.seed_live();
    assert!(fx.poll_live());
    fx.sample_local();
    let inner = &fx.manager().inner;
    let now = fx.clock.now_utc();
    let retry = now + TimeDelta::seconds(20);
    let mut guard = inner.state.lock().unwrap();
    let schedule = guard.schedules.get_mut(&fx.mapping).unwrap();
    schedule.retry_at = Some(retry);
    schedule.notice(now, ChangeCause::Local);
    let snapshot = build_snapshot(&guard, fx.clock.as_ref()).unwrap();
    let watch = snapshot.mappings[0].change_watch.as_ref().unwrap();
    drop(guard);
    assert_eq!(requests.join().unwrap().len(), 2);
    assert_eq!(watch.pending_at, Some(retry));
}

fn manual_action_during_poll<T>(
    action: impl FnOnce(&SyncManager, MappingId) -> Result<T, ManagerError>,
) -> Option<T> {
    let mut fx = Fixture::new()?;
    let (feed, requests) = server(&[]);
    fx.open(feed);
    let manager = fx.manager();
    let inner = &manager.inner;
    let account = &fx.account;
    let result = thread::scope(|scope| {
        let (ready, poll_ready) = mpsc::sync_channel(1);
        let poll = scope.spawn(move || {
            let control = ProcessControl::default();
            let held = inner.accounts.locked_drive(account, &control).unwrap();
            inner.state.lock().unwrap().active_live_poll = Some(control.clone());
            ready.send(()).unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            while control.check().is_ok() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            let canceled = matches!(control.check(), Err(rclone_adapter::ProcessError::Canceled));
            drop(held);
            let mut guard = inner.state.lock().unwrap();
            guard.active_live_poll = None;
            inner.worker_cv.notify_all();
            canceled
        });
        poll_ready.recv_timeout(Duration::from_secs(2)).unwrap();
        let result = action(manager, fx.mapping.clone());
        let canceled = poll.join().unwrap();
        let result = result.unwrap();
        assert!(canceled, "manual action should cancel the live poll");
        result
    });
    fx.idle();
    assert!(requests.join().unwrap().is_empty());
    Some(result)
}

#[test]
fn review2_sync_now_cancels_a_live_poll_before_endpoint_preflight() {
    let Some(accepted) = manual_action_during_poll(|manager, mapping| manager.run_now(mapping))
    else {
        return;
    };
    assert!(matches!(accepted.outcome, CommandOutcome::RunQueued { .. }));
}

#[test]
fn review2_sync_all_cancels_a_live_poll_before_endpoint_preflight() {
    let Some(accepted) = manual_action_during_poll(|manager, _| manager.sync_ready_mappings())
    else {
        return;
    };
    assert!(
        matches!(accepted.outcome, CommandOutcome::ReadyMappingsQueued { mapping_ids } if mapping_ids.len() == 1)
    );
}

#[test]
fn drive_exclusion_preview_cancels_a_live_poll_before_checking_the_account() {
    let Some(preview) = manual_action_during_poll(|manager, mapping| {
        manager.propose_filter_change(&mapping, ["build/**".to_owned()].into())
    }) else {
        return;
    };
    assert_eq!(preview.preflight().layout_error, None);
    assert!(preview.preflight().remote_inventory.is_ok());
    assert!(
        preview
            .added_exclusions()
            .iter()
            .any(|pattern| pattern == "build/**")
    );
}

#[test]
fn sync_t37_sync_all_queues_nine_before_drive_checks() {
    let Some(mut fx) = Fixture::new() else { return };
    let ids = fx.add_mappings(9);
    let (feed, requests) = server(&[]);
    fx.open(feed);
    let inner = &fx.manager().inner;
    let control = ProcessControl::default();
    let held = inner.accounts.locked_drive(&fx.account, &control).unwrap();
    let accepted = fx.manager().sync_ready_mappings().unwrap();
    assert_eq!(accepted.snapshot.queue_order, ids);
    assert!(
        accepted
            .snapshot
            .mappings
            .iter()
            .all(|row| row.execution == Execution::Queued)
    );
    assert_eq!(fx.runner.drive_calls.load(Ordering::SeqCst), 0);
    drop(held);
    fx.idle();
    assert_successful_queue(&fx, &ids);
    assert_eq!(fx.runner.drive_calls.load(Ordering::SeqCst), 7 * ids.len());
    assert!(requests.join().unwrap().is_empty());
}

#[test]
fn sync_all_spreads_next_daily_checks() {
    let Some(mut fx) = Fixture::new() else { return };
    let mut ids = fx.add_mappings(14);
    ids.sort();
    let (feed, requests) = server(&[
        (200, ROOT),
        (200, CLEAN),
        (200, CLEAN),
        (200, ROOT),
        (200, CLEAN),
    ]);
    fx.open(feed);
    fx.seed_live();
    for id in &ids {
        fx.manager()
            .set_schedule_interval(id.clone(), 86_400)
            .unwrap();
    }
    assert!(fx.poll_live());

    let inner = &fx.manager().inner;
    let control = ProcessControl::default();
    let held = inner.accounts.locked_drive(&fx.account, &control).unwrap();
    fx.manager().sync_ready_mappings().unwrap();
    fx.advance(TimeDelta::minutes(3));
    assert!(!fx.poll_live(), "the manual queue owns the account turn");
    drop(held);
    fx.idle();
    assert_successful_queue(&fx, &ids);

    let snapshot = || build_snapshot(&inner.state.lock().unwrap(), fx.clock.as_ref()).unwrap();
    let finished = fx.clock.now_utc();
    for (rank, row) in snapshot().mappings.iter().enumerate() {
        assert_eq!(
            row.change_watch_unavailable_reason.as_deref(),
            Some("Waiting for the next Google Drive change check.")
        );
        assert_eq!(
            row.next_poll_at,
            Some(
                finished
                    + TimeDelta::days(1)
                    + TimeDelta::seconds(rank as i64 * 1800 / ids.len() as i64)
            )
        );
    }
    assert!(inner.state.lock().unwrap().skip_baselines.is_empty());

    assert!(fx.poll_live());
    fx.sample_local();
    fx.tick();
    let watched = fx.manager().snapshot();
    let mut deadlines = BTreeMap::new();
    for (rank, row) in watched.mappings.iter().enumerate() {
        assert_eq!(row.change_watch_unavailable_reason, None, "{}", row.id);
        let due = row.next_poll_at.unwrap();
        assert_eq!(
            due - finished,
            TimeDelta::days(1) + TimeDelta::seconds(rank as i64 * 1800 / ids.len() as i64)
        );
        assert!(deadlines.insert(due, row.id.clone()).is_none());
    }
    assert_eq!(fx.runs(), ids.len(), "no second manual sync was needed");

    let (&first, mapping) = deadlines.first_key_value().unwrap();
    fx.clock.set(first - TimeDelta::seconds(1));
    assert!(fx.poll_live());
    fx.tick();
    assert_eq!(fx.manager().snapshot().queue_order, Vec::<MappingId>::new());
    fx.clock.set(first);
    fx.tick();
    fx.idle();
    let started = fx
        .manager()
        .recent_events()
        .into_iter()
        .rev()
        .find_map(|event| {
            if let ManagerEvent::RunStarted { mapping_id, .. } = event {
                Some(mapping_id)
            } else {
                None
            }
        });
    assert_eq!(started.as_ref(), Some(mapping));
    assert_eq!(fx.runs(), ids.len() + 1);
    assert_eq!(requests.join().unwrap().len(), 5);

    fx.close();
    let (feed, requests) = server(&[]);
    fx.open(feed);
    let guard = fx.manager().inner.state.lock().unwrap();
    let slots = check_offsets(&guard.store.list_mappings().unwrap());
    for (due, mapping) in deadlines {
        assert_eq!(
            slots[&mapping],
            (due - finished - TimeDelta::days(1)).num_seconds()
        );
    }
    assert!(requests.join().unwrap().is_empty());
}

fn set_completed_checks(fx: &Fixture, ids: &[MappingId], age: TimeDelta) {
    let store = SqliteStateStore::open(&fx.state.join("state.sqlite")).unwrap();
    for (rank, id) in ids.iter().enumerate() {
        let mut mapping = store.get_mapping(id).unwrap().unwrap();
        store
            .update_mapping_schedule_interval(id, 86_400, &mapping.updated_at)
            .unwrap();
        let finished = fx.clock.now_utc() - age - TimeDelta::seconds(rank as i64);
        mapping.last_run_completed_at = Some(finished.to_rfc3339());
        mapping.last_run_outcome = Some(RunOutcome::Success);
        store.update_mapping_runtime(&mapping).unwrap();
    }
}

#[test]
fn failing_drive_feed_does_not_dirty_fifteen_folders() {
    let Some(mut fx) = Fixture::new() else { return };
    let ids = fx.add_mappings(FIXTURE_DRIVE_FOLDERS);
    set_completed_checks(&fx, &ids, TimeDelta::hours(25));
    let (stop, stopped) = mpsc::channel::<()>();
    let (feed, requests) = fake_server(
        std::iter::repeat_with(|| (503, "private response fixture".into())),
        move || matches!(stopped.try_recv(), Err(mpsc::TryRecvError::Disconnected)),
    );
    fx.open(feed);
    fx.seed_drive_cursor();
    let start = fx.clock.now_utc();
    let added_id = MappingId::new("fixture-new-mapping");
    let edited_root = fx.root.join("local");
    *fx.journal.edited_root.lock().unwrap() = Some(edited_root.clone());
    for second in (0..=2 * 60 * 60).step_by(15) {
        fx.clock.set(start + TimeDelta::seconds(second));
        fx.sample_local();
        fx.poll_live();
        fx.tick();
        fx.idle();
        assert!(fx.manager().snapshot().queue_order.is_empty());
        if second == 30 * 60 {
            assert_eq!(fx.runs(), ids.len());
            let local = fx.root.join("local-new");
            let recovery = fx.root.join("recovery-new");
            fs::create_dir(&local).unwrap();
            fs::create_dir(&recovery).unwrap();
            fx.manager()
                .add_mapping(AddMappingCommand {
                    id: added_id.clone(),
                    account_id: fx.account.clone(),
                    collection: CloudCollection {
                        display_path: "Data/Research15".into(),
                        folder_id: "research-id15".into(),
                        ancestor_ids: vec!["test-root".into(), "data-id".into()],
                    },
                    local_binding: LocalBinding {
                        volume: fx.volume.volume.identity.clone(),
                        mount_path: fx.root.clone(),
                        relative_dir: "local-new".into(),
                    },
                    remote_endpoint: RemoteEndpoint::DriveRemote {
                        remote: "household".into(),
                        path: "Data/Research15".into(),
                    },
                    local_recovery_root: recovery,
                    cloud_recovery_path: String::new(),
                    archived_originals_root: None,
                    extra_exclusions: BTreeSet::new(),
                    max_delete_percent: DEFAULT_MAX_DELETE_PERCENT,
                    schedule_interval: DEFAULT_ACTIVE_SCHEDULE_INTERVAL,
                })
                .unwrap();
            fx.journal.revision.fetch_add(1, Ordering::SeqCst);
        }
        if second == 31 * 60 {
            assert_eq!(
                fx.runs(),
                ids.len() + 1,
                "local edit must sync during a feed outage"
            );
        }
    }
    let snapshot = fx.manager().snapshot();
    assert!(
        snapshot
            .mappings
            .iter()
            .any(|row| row.id == added_id && row.schedule_interval_secs == 86_400)
    );
    assert!(snapshot.mappings.iter().any(|row| {
        row.id == fx.mapping
            && row
                .drive_feed_error
                .as_ref()
                .is_some_and(|error| error.message.contains("HTTP 503"))
    }));
    let connection = rusqlite::Connection::open(fx.state.join("state.sqlite")).unwrap();
    let mut starts = Vec::new();
    for id in &ids {
        let runs = fx.manager().list_runs(id).unwrap();
        let mut reasons = Vec::new();
        for run in &runs {
            reasons.push(
                connection
                    .query_row(
                        "SELECT admission_cause FROM runs WHERE id = ?1",
                        [run.id.as_str()],
                        |row| row.get::<_, String>(0),
                    )
                    .unwrap(),
            );
        }
        reasons.sort_unstable();
        assert_eq!(
            reasons,
            if id == &fx.mapping {
                vec!["change-local", "scheduled"]
            } else {
                vec!["scheduled"]
            }
        );
        starts.push(
            runs.last()
                .unwrap()
                .started_at
                .parse::<DateTime<Utc>>()
                .unwrap(),
        );
    }
    starts.sort_unstable();
    assert_eq!(starts[0], start);
    assert!(
        starts
            .windows(2)
            .all(|pair| pair[1] - pair[0] == TimeDelta::minutes(2))
    );
    let guard = fx.manager().inner.state.lock().unwrap();
    for id in ids {
        assert_eq!(guard.store.drive_change_version(&id).unwrap(), 0);
    }
    assert_eq!(
        guard
            .store
            .drive_change_cursor(&fx.account)
            .unwrap()
            .as_deref(),
        Some("frontier")
    );
    drop(guard);
    let log = fs::read_to_string(fx.state.join("diagnostics/drive-feed.log")).unwrap();
    assert!(log.contains("\thttp\t503\t"));
    assert!(!log.contains("private response fixture"));
    assert!(!log.contains("frontier"));
    fx.close();
    drop(stop);
    let requests = requests.join().unwrap();
    assert!(
        (8..25).contains(&requests.len()),
        "expected bounded repeated polls: {}",
        requests.len()
    );
}

#[test]
fn restart_waits_for_the_persisted_daily_deadline_unless_a_folder_changes() {
    let Some(mut fx) = Fixture::new() else { return };
    let ids = fx.add_mappings(FIXTURE_DRIVE_FOLDERS);
    // All the mappings finished exactly two hours before opening.
    set_completed_checks(&fx, &ids, TimeDelta::hours(2));
    {
        let store = SqliteStateStore::open(&fx.state.join("state.sqlite")).unwrap();
        let completed_at = (fx.clock.now_utc() - TimeDelta::hours(2)).to_rfc3339();
        for id in &ids {
            let mut mapping = store.get_mapping(id).unwrap().unwrap();
            mapping.last_run_completed_at = Some(completed_at.clone());
            store.update_mapping_runtime(&mapping).unwrap();
        }
    }
    let (stop, stopped) = mpsc::channel::<()>();
    let (feed, requests) = fake_server(
        std::iter::repeat_with(|| (503, "unavailable".into())),
        move || matches!(stopped.try_recv(), Err(mpsc::TryRecvError::Disconnected)),
    );
    let start = fx.clock.now_utc();
    fx.open(feed);
    fx.sample_local();
    let snapshot = fx.manager().snapshot();
    let first = snapshot
        .mappings
        .iter()
        .min_by_key(|row| row.next_poll_at)
        .unwrap()
        .id
        .clone();
    let mut due: Vec<_> = snapshot
        .mappings
        .iter()
        .map(|row| row.next_poll_at.unwrap())
        .collect();
    due.sort_unstable();
    assert_eq!(due[0], start + TimeDelta::hours(22));
    assert!(
        due.windows(2)
            .all(|pair| pair[1] - pair[0] == TimeDelta::minutes(2))
    );
    fx.advance(TimeDelta::hours(21));
    assert!(fx.poll_live());
    fx.tick();
    fx.idle();
    assert_eq!(fx.runs(), 0);
    let edited = ids.iter().find(|id| **id != first).unwrap();
    let root = fx
        .manager()
        .inner
        .state
        .lock()
        .unwrap()
        .store
        .get_mapping(edited)
        .unwrap()
        .unwrap()
        .local_binding
        .resolved_path();
    *fx.journal.edited_root.lock().unwrap() = Some(root);
    fx.journal.revision.fetch_add(1, Ordering::SeqCst);
    fx.sample_local();
    fx.advance(TimeDelta::seconds(45));
    fx.tick();
    fx.idle();
    assert_eq!(fx.runs(), 1);
    assert_eq!(fx.manager().list_runs(edited).unwrap().len(), 1);
    fx.clock
        .set(start + TimeDelta::hours(22) - TimeDelta::seconds(1));
    fx.tick();
    fx.idle();
    assert_eq!(fx.runs(), 1);
    fx.advance(TimeDelta::seconds(1));
    fx.tick();
    fx.idle();
    assert_eq!(fx.runs(), 2);
    assert_eq!(fx.manager().list_runs(&first).unwrap().len(), 1);
    fx.close();
    drop(stop);
    assert!(!requests.join().unwrap().is_empty());
}

#[test]
fn drive_feed_log_retains_the_last_64_errors() {
    let Some(mut fx) = Fixture::new() else { return };
    let (feed, requests) = server(&[]);
    fx.open(feed);
    let inner = &fx.manager().inner;
    let start = fx.clock.now_utc();
    for second in 0..66 {
        fx.clock.set(start + TimeDelta::seconds(second));
        record_feed_error(
            inner,
            &mut inner.state.lock().unwrap(),
            &fx.account,
            &FeedError::Http(503),
        );
    }
    let path = fx.state.join("diagnostics/drive-feed.log");
    let log = fs::read_to_string(&path).unwrap();
    let lines: Vec<_> = log.lines().collect();
    assert_eq!(lines.len(), 64);
    assert_eq!(
        lines[0]
            .split('\t')
            .next()
            .unwrap()
            .parse::<DateTime<Utc>>()
            .unwrap(),
        start + TimeDelta::seconds(2)
    );
    assert_eq!(
        lines[63]
            .split('\t')
            .next()
            .unwrap()
            .parse::<DateTime<Utc>>()
            .unwrap(),
        start + TimeDelta::seconds(65)
    );
    assert_eq!(
        fs::metadata(path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(requests.join().unwrap().is_empty());
}

#[test]
fn rejected_cursor_schedules_one_reconciliation_after_reset() {
    let Some(mut fx) = Fixture::new() else { return };
    let ids = fx.add_mappings(3);
    set_completed_checks(&fx, &ids, TimeDelta::hours(2));
    let (feed, requests) = server(&[
        (200, ROOT),
        (410, "opaque error"),
        (200, r#"{"startPageToken":"replacement"}"#),
        (200, r#"{"newStartPageToken":"replacement","changes":[]}"#),
    ]);
    fx.open(feed);
    fx.seed_drive_cursor();
    assert!(fx.poll_live());
    fx.advance(TimeDelta::seconds(45));
    fx.tick();
    fx.idle();
    assert_eq!(fx.runs(), ids.len());
    fx.advance(TimeDelta::seconds(45));
    assert!(fx.poll_live());
    fx.advance(TimeDelta::seconds(45));
    fx.tick();
    fx.idle();
    assert_eq!(fx.runs(), ids.len());
    let inner = &fx.manager().inner;
    let guard = inner.state.lock().unwrap();
    assert_eq!(
        guard
            .store
            .drive_change_cursor(&fx.account)
            .unwrap()
            .as_deref(),
        Some("replacement")
    );
    for id in ids {
        assert_eq!(guard.store.drive_change_version(&id).unwrap(), 1);
    }
    assert_eq!(requests.join().unwrap().len(), 4);
}

#[test]
fn sync_delayed_drive_poll_preserves_cadence_until_it_fails() {
    let Some(mut fx) = Fixture::new() else { return };
    let (feed, requests) = server(&[(200, ROOT), (200, CLEAN), (429, "")]);
    fx.open(feed);
    fx.seed_live();
    fx.manager()
        .set_schedule_interval(fx.mapping.clone(), 60)
        .unwrap();
    assert!(fx.poll_live());
    fx.automatic();
    fx.manager()
        .set_schedule_interval(fx.mapping.clone(), 300)
        .unwrap();

    let (started, release) = fx.journal.hold_next();
    fx.manager().run_now(fx.mapping.clone()).unwrap();
    started.recv_timeout(Duration::from_secs(5)).unwrap();
    fx.advance(TimeDelta::seconds(29)); // The last poll turns 90 seconds old.
    fx.tick();
    fx.advance(TimeDelta::minutes(3));
    fx.tick();
    let row = || {
        build_snapshot(&fx.manager().inner.state.lock().unwrap(), fx.clock.as_ref())
            .unwrap()
            .mappings
            .remove(0)
    };
    let strict_proof = {
        let guard = fx.manager().inner.state.lock().unwrap();
        guard.drive_watches[&fx.account]
            .fresh(&guard.store, fx.clock.now_utc())
            .unwrap()
    };
    let poll_while_running = fx.poll_live();
    release.send(()).unwrap();
    fx.idle();
    assert!(!poll_while_running);
    assert!(!strict_proof);
    assert_eq!(row().change_watch_unavailable_reason, None);
    assert!(fx.poll_live());
    let fallback = row();
    assert_eq!(
        fallback.change_watch_unavailable_reason.as_deref(),
        Some("Google Drive is limiting change checks.")
    );
    assert_eq!(
        fallback.next_poll_at,
        Some(fx.clock.now_utc() + TimeDelta::minutes(5))
    );
    assert_eq!(requests.join().unwrap().len(), 3);
}

#[test]
fn sync_t37_scheduled_and_dirty_jobs_wait_for_another_marker_check() {
    let Some(mut fx) = Fixture::new() else { return };
    let ids = fx.add_mappings(3);
    let (feed, requests) = server(&[(200, ROOT), (200, CLEAN)]);
    fx.open(feed);
    fx.seed_live();
    fx.manager()
        .set_schedule_interval(fx.mapping.clone(), 60)
        .unwrap();
    assert!(fx.poll_live());
    let inner = &fx.manager().inner;
    let (started, marker_started) = mpsc::channel();
    let (release_marker, proceed) = mpsc::channel();
    *fx.runner.marker_gate.lock().unwrap() = Some((started, proceed));
    thread::scope(|scope| {
        let checking = scope.spawn(|| read_mapping_check(inner, &fx.mapping, false).unwrap());
        marker_started.recv_timeout(Duration::from_secs(5)).unwrap();
        {
            let mut guard = inner.state.lock().unwrap();
            for id in &ids[1..] {
                guard
                    .schedules
                    .get_mut(id)
                    .unwrap()
                    .notice(fx.clock.now_utc(), ChangeCause::Local);
            }
        }
        fx.advance(TimeDelta::seconds(61));
        fx.tick();
        let queued = {
            let guard = inner.state.lock().unwrap();
            guard
                .job_queue
                .iter()
                .map(|job| job.change_cause)
                .collect::<Vec<_>>()
        };
        let while_checking = fx.manager().wait_until_idle(Duration::from_millis(300));
        release_marker.send(()).unwrap();
        assert!(checking.join().unwrap().endpoints.unwrap().is_ok());
        assert_eq!(
            queued,
            [None, Some(ChangeCause::Local), Some(ChangeCause::Local)]
        );
        assert!(
            while_checking.is_err(),
            "the jobs drained while the marker owned the account: {while_checking:?}"
        );
    });
    fx.idle();
    assert_successful_queue(&fx, &ids);
    assert_eq!(requests.join().unwrap().len(), 2);
}

fn assert_successful_queue(fx: &Fixture, ids: &[MappingId]) {
    let results = {
        let guard = fx.manager().inner.state.lock().unwrap();
        ids.iter()
            .map(|id| {
                (
                    guard.store.list_runs_for_mapping(id).unwrap(),
                    guard.schedules[id].retry_at,
                )
            })
            .collect::<Vec<_>>()
    };
    for (id, (rows, retry_at)) in ids.iter().zip(results) {
        assert_eq!(rows.len(), 1, "{id}: {rows:?}");
        assert_eq!(
            rows[0].outcome_kind.as_deref(),
            Some("success"),
            "{id}: {rows:?}"
        );
        assert!(retry_at.is_none());
    }
    let started = fx
        .manager()
        .recent_events()
        .into_iter()
        .filter_map(|event| match event {
            ManagerEvent::RunStarted { mapping_id, .. } => Some(mapping_id),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(started, ids);
    assert_eq!(fx.runs(), ids.len());
}

#[test]
fn review2_remove_mapping_cancels_a_live_poll() {
    let Some(accepted) =
        manual_action_during_poll(|manager, mapping| manager.remove_mapping(mapping))
    else {
        return;
    };
    assert!(matches!(
        accepted.outcome,
        CommandOutcome::MappingRemoved { .. }
    ));
}

#[test]
fn live_poll_reuses_proof_backs_off_and_checks_once_on_wake() {
    let Some(mut fx) = Fixture::new() else { return };
    let (feed, requests) = server(&[
        (200, ROOT),
        (200, CLEAN),
        (200, CLEAN),
        (429, ""),
        (503, ""),
        (200, CLEAN),
        (200, ROOT),
        (200, CLEAN),
    ]);
    fx.open(feed);
    fx.seed_live();
    let control = ProcessControl::default();
    let owned = fx
        .manager()
        .inner
        .accounts
        .locked_drive(&fx.account, &control)
        .unwrap();
    assert!(fx.poll_live());
    let snapshot =
        build_snapshot(&fx.manager().inner.state.lock().unwrap(), fx.clock.as_ref()).unwrap();
    assert_eq!(
        snapshot.mappings[0]
            .change_watch_unavailable_reason
            .as_deref(),
        Some("Another Google Drive operation is using the account.")
    );
    drop(owned);
    assert!(fx.poll_live());
    fx.advance(TimeDelta::seconds(89));
    assert!(!fx.poll_live());
    fx.advance(TimeDelta::seconds(1));
    assert!(fx.poll_live());
    assert!(!fx.poll_live());
    fx.advance(TimeDelta::seconds(90));
    assert!(fx.poll_live());
    fx.advance(TimeDelta::seconds(179));
    assert!(!fx.poll_live());
    fx.advance(TimeDelta::seconds(1));
    assert!(fx.poll_live());
    fx.advance(TimeDelta::seconds(359));
    assert!(!fx.poll_live());
    fx.advance(TimeDelta::seconds(1));
    assert!(fx.poll_live());

    let inner = &fx.manager().inner;
    update_live_environment(
        &mut inner.state.lock().unwrap(),
        fx.clock.now_utc(),
        false,
        false,
        TimeDelta::zero(),
    );
    fx.advance(TimeDelta::minutes(10));
    assert!(!fx.poll_live());
    update_live_environment(
        &mut inner.state.lock().unwrap(),
        fx.clock.now_utc(),
        true,
        true,
        TimeDelta::minutes(10),
    );
    fx.manager().set_scheduling_paused(true).unwrap();
    assert!(!fx.poll_live());
    fx.manager().set_scheduling_paused(false).unwrap();
    inner
        .state
        .lock()
        .unwrap()
        .schedules
        .get_mut(&fx.mapping)
        .unwrap()
        .last_finished = fx.clock.now_utc() - TimeDelta::hours(2);
    fx.tick();
    fx.idle();
    assert_eq!(fx.runs(), 0);
    assert!(fx.poll_live());
    assert!(!fx.poll_live());

    let requests = requests.join().unwrap();
    assert_eq!(requests.len(), 8);
    assert!(requests[0].contains("/files/test-root"));
    assert!(
        requests[1..6]
            .iter()
            .all(|req| req.contains("/changes?pageToken="))
    );
    assert!(requests[6].contains("/files/test-root"));
    assert!(requests[7].contains("/changes?pageToken="));
    assert_eq!(fx.runner.root_lists.load(Ordering::SeqCst), 1);
    assert_eq!(fx.runs(), 0);
}

#[test]
fn live_poll_rechecks_root_for_http_statuses_expiry_and_account_maintenance() {
    let Some(mut fx) = Fixture::new() else { return };
    let (feed, requests) = server(&[
        (200, ROOT),
        (200, CLEAN),
        (403, ""),
        (200, ROOT),
        (404, ""),
        (200, ROOT),
        (401, ""),
        (200, ROOT),
        (200, CLEAN),
        (200, ROOT),
        (200, CLEAN),
        (200, ROOT),
        (200, START),
    ]);
    fx.open(feed);
    fx.seed_live();
    assert!(fx.poll_live());
    fx.advance(TimeDelta::seconds(90));
    assert!(fx.poll_live());
    fx.advance(TimeDelta::seconds(180));
    assert!(fx.poll_live());
    fx.advance(TimeDelta::seconds(360));
    *fx.runner.next_token_config.lock().unwrap() =
        Some(fx.encrypted_bearer("replacement-bearer", LATER));
    assert!(fx.poll_live());
    fx.advance(ROOT_PROOF_INTERVAL);
    assert!(fx.poll_live());
    let inner = &fx.manager().inner;
    {
        let guard = inner.state.lock().unwrap();
        let account = guard.store.get_account(&fx.account).unwrap().unwrap();
        guard.store.upsert_account(&account).unwrap();
    }
    assert!(fx.poll_live());
    assert!(!fx.poll_live());

    let requests = requests.join().unwrap();
    assert_eq!(requests.len(), 13);
    for i in [0, 3, 5, 7, 9, 11] {
        assert!(requests[i].contains("/files/test-root"));
    }
    for req in &requests[7..] {
        assert!(
            req.to_ascii_lowercase()
                .contains("authorization: bearer replacement-bearer")
        );
    }
    assert!(requests[12].contains("/changes/startPageToken"));
    assert_eq!(fx.runner.root_lists.load(Ordering::SeqCst), 3);
    assert!(
        inner.state.lock().unwrap().schedules[&fx.mapping]
            .pending
            .is_none()
    );
}

#[test]
fn live_local_burst_and_post_fence_edits_each_queue_one_run() {
    let Some(mut fx) = Fixture::new() else { return };
    let (feed, requests) = server(&[(200, ROOT), (200, CLEAN)]);
    fx.open(feed);
    fx.seed_live();
    assert!(fx.poll_live());
    let events = fx.manager().subscribe_events(128);
    fx.sample_local();
    for delta in [1, 19, 20] {
        fx.advance(TimeDelta::seconds(delta));
        fx.journal.revision.fetch_add(1, Ordering::SeqCst);
        fx.sample_local();
        fx.tick();
        fx.idle();
        assert_eq!(fx.runs(), 0);
    }
    fx.advance(TimeDelta::seconds(44));
    fx.tick();
    fx.idle();
    assert_eq!(fx.runs(), 0);

    let (start, started) = mpsc::channel();
    let (release, proceed) = mpsc::channel();
    *fx.runner.bisync_gate.lock().unwrap() = Some((start, proceed));
    fx.advance(TimeDelta::seconds(1));
    fx.tick();
    started.recv_timeout(Duration::from_secs(5)).unwrap();
    fx.journal.revision.fetch_add(1, Ordering::SeqCst);
    release.send(()).unwrap();
    fx.idle();
    assert_eq!(fx.runs(), 1);

    fx.sample_local();
    fx.advance(TimeDelta::seconds(44));
    fx.tick();
    fx.idle();
    assert_eq!(fx.runs(), 1);
    fx.advance(TimeDelta::seconds(1));
    fx.tick();
    fx.idle();
    assert_eq!(fx.runs(), 2);
    fx.sample_local();
    fx.advance(TimeDelta::seconds(46));
    fx.tick();
    fx.idle();
    assert_eq!(fx.runs(), 2);
    assert_eq!(
        events
            .try_iter()
            .filter(|event| matches!(
                event,
                ManagerEvent::RunStarted {
                    change_cause: Some(ChangeCause::Local),
                    ..
                }
            ))
            .count(),
        2
    );
    assert_eq!(requests.join().unwrap().len(), 2);
}

#[test]
fn stopped_mapping_keeps_live_changes_for_its_scheduled_bisync() {
    let Some(mut fx) = Fixture::new() else { return };
    let (feed, requests) = server(&[(200, ROOT), (200, CLEAN), (200, ROOT), (200, CHANGED)]);
    fx.open(feed);
    fx.seed_live();
    let interval = TimeDelta::minutes(3);
    fx.manager()
        .set_schedule_interval(fx.mapping.clone(), interval.num_seconds() as u64)
        .unwrap();
    assert!(fx.poll_live());
    fx.manager().run_now(fx.mapping.clone()).unwrap();
    fx.idle();
    assert_eq!(fx.runs(), 1);

    let (preparing, proceed) = fx.journal.hold_next();
    fx.manager().run_now(fx.mapping.clone()).unwrap();
    preparing.recv_timeout(Duration::from_secs(5)).unwrap();
    fx.manager().stop_run(fx.mapping.clone()).unwrap();
    proceed.send(()).unwrap();
    fx.idle();
    let continuation_at = fx.clock.now_utc() + interval;
    assert_eq!(
        fx.manager().snapshot().mappings[0].last_run_outcome,
        Some(RunOutcome::Stopped)
    );
    let inner = &fx.manager().inner;

    fx.advance(TimeDelta::seconds(1));
    fx.journal.revision.fetch_add(1, Ordering::SeqCst);
    fx.sample_local();
    assert_eq!(
        inner.state.lock().unwrap().schedules[&fx.mapping]
            .pending
            .as_ref()
            .unwrap()
            .cause,
        ChangeCause::Local
    );
    fx.advance(TimeDelta::seconds(45));
    fx.tick();
    fx.idle();
    assert_eq!(fx.runs(), 1, "a local edit must leave the mapping stopped");

    fx.manager().notify_environment_changed();
    fx.advance(TimeDelta::seconds(2));
    fx.tick();
    fx.idle();
    assert_eq!(fx.runs(), 1, "wake must leave the mapping stopped");

    fx.advance(TimeDelta::seconds(42));
    assert!(fx.poll_live());
    {
        let mut guard = inner.state.lock().unwrap();
        assert_eq!(
            guard.schedules[&fx.mapping].pending.as_ref().unwrap().cause,
            ChangeCause::Drive
        );
        assert_eq!(guard.store.drive_change_version(&fx.mapping).unwrap(), 1);
        publish_updated_snapshot(inner, &mut guard).unwrap();
    }
    fx.advance(TimeDelta::seconds(45));
    fx.tick();
    fx.idle();
    assert_eq!(fx.runs(), 1, "a Drive edit must leave the mapping stopped");
    let snapshot = fx.manager().snapshot();
    assert_eq!(snapshot.mappings[0].next_poll_at, Some(continuation_at));
    assert!(
        snapshot.mappings[0]
            .change_watch
            .as_ref()
            .is_none_or(|watch| watch.pending_at.is_none())
    );

    // A fresh change just before the poll must not delay continuation.
    fx.clock.set(continuation_at - TimeDelta::seconds(1));
    fx.journal.revision.fetch_add(1, Ordering::SeqCst);
    fx.sample_local();
    fx.tick();
    fx.idle();
    assert_eq!(fx.runs(), 1);
    fx.clock.set(continuation_at);
    {
        let mut guard = inner.state.lock().unwrap();
        schedule_tick(inner, &mut guard, &BTreeSet::new()).unwrap();
        let job = guard.job_queue.front().unwrap();
        assert!(job.automatic);
        assert_eq!(job.change_cause, None);
        assert!(guard.schedules[&fx.mapping].pending.is_some());
    }
    fx.idle();
    assert_eq!(fx.runs(), 2);
    assert_eq!(fx.skips(), 0);
    assert_eq!(
        fx.manager().snapshot().mappings[0].last_run_outcome,
        Some(RunOutcome::Success)
    );
    assert!(
        inner.state.lock().unwrap().schedules[&fx.mapping]
            .pending
            .is_none()
    );
    assert_eq!(requests.join().unwrap().len(), 4);
}

#[test]
fn live_remote_root_change_only_queues_the_matching_mapping() {
    let Some(mut fx) = Fixture::new() else { return };
    const RENAMED: &str = r#"{"newStartPageToken":"next","changes":[
        {"fileId":"research-id","file":{"id":"research-id","name":"Renamed",
        "mimeType":"application/vnd.google-apps.folder","parents":["data-id"]}}]}"#;
    let (feed, requests) = server(&[(200, ROOT), (200, RENAMED), (200, ROOT)]);
    fx.open(feed);
    fx.seed_live();
    let other_id = MappingId::new("other");
    let inner = &fx.manager().inner;
    {
        let mut guard = inner.state.lock().unwrap();
        let mut other = guard.store.get_mapping(&fx.mapping).unwrap().unwrap();
        other.id = other_id.clone();
        other.collection.folder_id = "other-id".into();
        other.collection.display_path = "Data/Other".into();
        guard.store.insert_mapping(&other).unwrap();
        let volume = guard.volumes[&fx.mapping].clone();
        guard.volumes.insert(other_id.clone(), volume);
    }
    assert!(fx.poll_live());
    let events = fx.manager().subscribe_events(128);
    fx.manager().pause(fx.mapping.clone()).unwrap();
    fx.advance(TimeDelta::seconds(45));
    fx.tick();
    fx.idle();
    assert_eq!(fx.runs(), 0);

    fx.manager().resume(fx.mapping.clone()).unwrap();
    fx.manager().set_scheduling_paused(true).unwrap();
    fx.tick();
    fx.idle();
    assert_eq!(fx.runs(), 0);
    fx.manager().set_scheduling_paused(false).unwrap();

    fx.volume.present.store(false, Ordering::SeqCst);
    refresh_volumes(inner).unwrap();
    fx.tick();
    fx.idle();
    assert_eq!(fx.runs(), 0);
    fx.volume.present.store(true, Ordering::SeqCst);
    refresh_volumes(inner).unwrap();
    fx.tick();
    fx.idle();
    assert_eq!(fx.runs(), 1);
    assert_eq!(
        inner
            .state
            .lock()
            .unwrap()
            .store
            .drive_change_version(&other_id)
            .unwrap(),
        0
    );
    assert_eq!(
        events
            .try_iter()
            .filter(|event| matches!(event,
        ManagerEvent::RunStarted { mapping_id, change_cause: Some(ChangeCause::Drive), .. }
        if mapping_id == &fx.mapping))
            .count(),
        1
    );
    let requests = requests.join().unwrap();
    assert!(requests[0].contains("/files/test-root"));
    assert!(requests[1].contains("/changes?pageToken="));
    assert!(requests[2].contains("/files/test-root"));
}

#[test]
fn full_baseline_clean_skip_dirty_sides_and_full_deadline_use_the_normal_worker() {
    let Some(mut fx) = Fixture::new() else {
        return;
    };
    let (feed, requests) = server(&[
        (200, ROOT),
        (200, START), // Initial full.
        (200, ROOT),
        (200, CLEAN), // Clean skip.
        (200, ROOT),
        (200, CLEAN), // Local dirty full.
        (200, ROOT),
        (200, CHANGED), // Remote dirty check.
        (200, ROOT),
        (200, CLEAN), // Remote dirty full.
        (200, ROOT),
        (200, CLEAN), // Deadline full.
    ]);
    fx.open(feed);
    fx.back_off_live_poll();
    let events = fx.manager().subscribe_events(128);
    fx.automatic();
    assert_eq!(
        fx.runs(),
        1,
        "{:?}",
        fx.manager().list_runs(&fx.mapping).unwrap()
    );
    assert!(
        fx.manager()
            .inner
            .state
            .lock()
            .unwrap()
            .skip_baselines
            .contains_key(&fx.mapping)
    );
    let initial_artifacts = fx.artifacts();
    fx.automatic();
    assert_eq!(fx.runs(), 1);
    assert_eq!(fx.artifacts(), initial_artifacts);
    assert_eq!(fx.skips(), 1);
    assert!(events.try_iter().any(|event| matches!(event,
        ManagerEvent::RunSkipped { check, mapping_name } if check.mapping_id == fx.mapping && mapping_name == "Research")));

    fx.journal.revision.fetch_add(1, Ordering::SeqCst);
    fx.automatic();
    assert_eq!(fx.runs(), 2);
    fx.automatic();
    assert_eq!(fx.runs(), 3);
    assert_eq!(fx.skips(), 1);

    // Keep the ordinary poll recent so only the daily deadline can dispatch.
    fx.advance(FULL_CHECK_INTERVAL - TimeDelta::seconds(1));
    fx.manager()
        .inner
        .state
        .lock()
        .unwrap()
        .schedules
        .get_mut(&fx.mapping)
        .unwrap()
        .last_finished = fx.clock.now_utc();
    fx.tick();
    fx.idle();
    assert_eq!(fx.runs(), 3);
    fx.advance(TimeDelta::seconds(1));
    fx.tick();
    fx.idle();
    assert_eq!(fx.runs(), 4);
    assert_eq!(fx.skips(), 1);
    assert_eq!(requests.join().unwrap().len(), 12);
}

#[test]
fn in_flight_checks_yield_to_run_now_pause_volume_loss_and_restart() {
    let Some(mut fx) = Fixture::new() else {
        return;
    };
    let (feed, requests) = server(&[
        (200, ROOT),
        (200, START), // First full.
        (200, ROOT),
        (200, CLEAN), // Full after manual run clears the baseline.
        (200, ROOT),
        (200, CLEAN), // Full after volume returns.
    ]);
    fx.open(feed);
    fx.back_off_live_poll();
    fx.automatic();
    assert_eq!(fx.runs(), 1);
    let start_check = |fx: &Fixture| {
        let (started, release) = fx.journal.hold_next();
        fx.advance(TimeDelta::seconds(61));
        fx.tick();
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        let guard = fx.manager().inner.state.lock().unwrap();
        let (_, control) = guard.active_unchanged_check.as_ref().unwrap();
        let remaining = control.remaining().unwrap().unwrap();
        assert!(remaining > Duration::from_secs(20) && remaining <= UNCHANGED_CHECK_TIMEOUT);
        (release, control.clone())
    };

    let (release, control) = start_check(&fx);
    fx.manager().run_now(fx.mapping.clone()).unwrap();
    assert!(matches!(control.check(), Err(ProcessError::Canceled)));
    release.send(()).unwrap();
    fx.idle();
    assert_eq!(fx.runs(), 2);
    assert_eq!(fx.skips(), 0);
    fx.automatic();
    assert_eq!(fx.runs(), 3);

    let (release, control) = start_check(&fx);
    let artifacts = fx.artifacts();
    fx.manager().pause(fx.mapping.clone()).unwrap();
    assert!(matches!(control.check(), Err(ProcessError::Canceled)));
    release.send(()).unwrap();
    fx.idle();
    assert_eq!(fx.runs(), 3);
    assert_eq!(fx.artifacts(), artifacts);
    assert_eq!(fx.skips(), 0);
    fx.manager().resume(fx.mapping.clone()).unwrap();

    let (release, control) = start_check(&fx);
    fx.volume.present.store(false, Ordering::SeqCst);
    refresh_volumes(&fx.manager().inner).unwrap();
    assert!(matches!(control.check(), Err(ProcessError::Canceled)));
    release.send(()).unwrap();
    fx.idle();
    assert_eq!(fx.runs(), 3);
    assert_eq!(fx.skips(), 0);
    fx.volume.present.store(true, Ordering::SeqCst);
    refresh_volumes(&fx.manager().inner).unwrap();
    fx.automatic();
    assert_eq!(fx.runs(), 4);
    assert_eq!(requests.join().unwrap().len(), 6);

    fx.close();
    let (feed, requests) = server(&[(200, ROOT), (200, CLEAN)]);
    fx.open(feed);
    assert!(
        fx.manager()
            .inner
            .state
            .lock()
            .unwrap()
            .skip_baselines
            .is_empty()
    );
    fx.automatic();
    assert_eq!(fx.runs(), 5);
    assert_eq!(fx.skips(), 0);
    assert_eq!(requests.join().unwrap().len(), 2);
}

#[test]
fn removing_mapping_cancels_in_flight_unchanged_check_without_errors() {
    // Isolate stderr so errors logged by the worker are visible to the test.
    const CHILD: &str = "FOLDERSYNC_TEST_REMOVE_CHECK_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "manager::change_detection::worker_tests::removing_mapping_cancels_in_flight_unchanged_check_without_errors",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{stderr}"
        );
        assert!(stderr.is_empty(), "{stderr}");
        return;
    }

    let Some(mut fx) = Fixture::new() else {
        return;
    };
    let (feed, requests) = server(&[(200, ROOT), (200, START)]);
    fx.open(feed);
    fx.back_off_live_poll();
    fx.automatic();
    assert_eq!(fx.runs(), 1);
    assert_eq!(requests.join().unwrap().len(), 2);
    let artifacts = fx.artifacts();

    let (started, release) = fx.journal.hold_next();
    fx.advance(TimeDelta::seconds(61));
    fx.tick();
    started.recv_timeout(Duration::from_secs(5)).unwrap();
    let control = {
        let guard = fx.manager().inner.state.lock().unwrap();
        let (mapping_id, control) = guard.active_unchanged_check.as_ref().unwrap();
        assert_eq!(mapping_id, &fx.mapping);
        control.clone()
    };
    let removed = fx.manager().remove_mapping(fx.mapping.clone());
    let check = control.check();
    release.send(()).unwrap();
    fx.idle();

    assert_eq!(
        removed.unwrap().outcome,
        CommandOutcome::MappingRemoved {
            mapping_id: fx.mapping.clone(),
        }
    );
    assert!(matches!(check, Err(ProcessError::Canceled)), "{check:?}");
    assert_eq!(fx.runs(), 1);
    assert_eq!(fx.artifacts(), artifacts);
}

#[test]
fn successful_drive_checks_clear_the_displayed_error() {
    let Some(mut fx) = Fixture::new() else {
        return;
    };
    let (feed, requests) = server(&[
        (200, ROOT),
        (429, ""),
        (200, CLEAN),
        (200, ROOT),
        (401, ""),
        (200, ROOT),
        (200, CLEAN),
    ]);
    fx.open(feed);
    fx.seed_drive_cursor();
    let inner = &fx.manager().inner;
    let displayed_error = || {
        build_snapshot(&inner.state.lock().unwrap(), fx.clock.as_ref())
            .unwrap()
            .mappings
            .remove(0)
            .drive_feed_error
    };

    assert!(fx.poll_live());
    let error = displayed_error().unwrap();
    assert_eq!(error.at, fx.clock.now_utc());
    assert!(error.message.contains("HTTP 429"));
    fx.advance(WATCH_POLL_INTERVAL * 2);
    assert!(fx.poll_live());
    assert!(
        displayed_error().is_none(),
        "a successful live poll clears its error"
    );

    let control = ProcessControl::default();
    let drive = inner.accounts.locked_drive(&fx.account, &control).unwrap();
    assert_eq!(observe_remote(inner, &drive, &fx.mapping), None);
    let error = displayed_error().unwrap();
    assert_eq!(error.at, fx.clock.now_utc());
    assert!(error.message.contains("HTTP 401"));
    assert_eq!(observe_remote(inner, &drive, &fx.mapping), Some(0));
    assert!(
        displayed_error().is_none(),
        "a successful inline observation clears its error"
    );

    assert_eq!(requests.join().unwrap().len(), 7);
    let log = fs::read_to_string(fx.state.join("diagnostics/drive-feed.log")).unwrap();
    assert!(log.contains("\t429\t"));
    assert!(log.contains("\t401\t"));
}

#[test]
fn observes_only_fresh_bearers_and_backs_off_once_per_account() {
    let Some(mut fx) = Fixture::new() else {
        return;
    };
    fs::write(
        &fx.runner.config,
        fx.encrypted_bearer("too-close", "2026-01-01T00:00:20Z"),
    )
    .unwrap();
    let first = fx.encrypted_bearer("fresh-first", LATER);
    let second = fx.encrypted_bearer("fresh-second", LATER);
    let invalid = fx.encrypted_bearer("expired-next", "2025-01-01T00:00:00Z");
    let (feed, requests) = server(&[
        (200, ROOT),
        (200, START), // Near-expiry refresh.
        (200, ROOT),
        (401, "failure"), // Single 401 refresh.
        (200, ROOT),
        (200, CLEAN),
        (200, ROOT),
        (401, "failure"), // Reader reopens the same bearer.
        (200, ROOT),
        (401, "failure"), // Replacement is already expired.
        (200, ROOT),
        (429, "back off"), // Rate limit once, then silence.
    ]);
    fx.open(feed);
    let inner = &fx.manager().inner;
    let control = ProcessControl::default();
    let drive = inner.accounts.locked_drive(&fx.account, &control).unwrap();
    drive
        .request
        .list_entries("", false, &drive.runner)
        .unwrap();
    let observe_with = |next| {
        *fx.runner.next_token_config.lock().unwrap() = next;
        observe_remote(inner, &drive, &fx.mapping)
    };
    assert_eq!(observe_with(Some(first)), Some(1));
    assert_eq!(observe_with(Some(second)), Some(1));
    assert_eq!(observe_with(None), None);
    // An expired replacement is rejected before any more HTTP calls.
    let unchanged = fs::read(&fx.runner.config).unwrap();
    assert_eq!(observe_with(Some(invalid)), None);
    fs::write(&fx.runner.config, unchanged).unwrap();
    assert_eq!(observe_with(None), None);
    let refreshes = fx.runner.root_lists.load(Ordering::SeqCst);
    assert_eq!(refreshes, 5); // Preflight plus four refreshes.
    assert_eq!(observe_with(None), None);
    assert_eq!(fx.runner.root_lists.load(Ordering::SeqCst), refreshes);
    let guard = inner.state.lock().unwrap();
    assert!(
        guard
            .drive_poll_backoff
            .get(&fx.account)
            .is_some_and(|until| *until > Instant::now())
    );
    assert_eq!(
        guard
            .store
            .drive_change_cursor(&fx.account)
            .unwrap()
            .as_deref(),
        Some("frontier")
    );
    assert_eq!(guard.store.drive_change_version(&fx.mapping).unwrap(), 1);

    let requests = requests.join().unwrap();
    for (req, bearer) in requests.iter().zip([
        "fresh-first",
        "fresh-first",
        "fresh-first",
        "fresh-first",
        "fresh-second",
        "fresh-second",
        "fresh-second",
        "fresh-second",
        "fresh-second",
        "fresh-second",
        "fresh-second",
        "fresh-second",
    ]) {
        assert!(
            req.to_ascii_lowercase()
                .contains(&format!("authorization: bearer {bearer}"))
        );
    }
    assert_eq!(requests.len(), 12);
}

#[test]
fn overdue_jobs_take_regular_automatic_slots_in_order() {
    let Some(mut fx) = Fixture::new() else {
        return;
    };
    let (feed, requests) = server(&[(200, ROOT), (200, START)]);
    fx.open(feed);
    fx.automatic();
    let baseline = fx.manager().inner.state.lock().unwrap().skip_baselines[&fx.mapping].clone();
    assert_eq!(requests.join().unwrap().len(), 2);
    let job = |mapping: &str, automatic| QueuedJob {
        ticket: Uuid::new_v4(),
        mapping_id: MappingId::new(mapping),
        automatic,
        change_cause: None,
        kind: QueuedJobKind::Prepared {
            generation_id: baseline.generation_id.clone(),
            mode: RunMode::Normal,
            first_sync: None,
        },
    };
    let mut queue = VecDeque::from([
        job("manual-first", false),
        job("regular-first", true),
        job("manual-later", false),
        job("regular-later", true),
        job("due-first", true),
        job("due-later", true),
    ]);
    let at = baseline.finished_at + FULL_CHECK_INTERVAL;
    let baselines = BTreeMap::from([
        (MappingId::new("due-first"), baseline.clone()),
        (MappingId::new("due-later"), baseline),
    ]);
    assert!(prioritize_overdue_checks(&mut queue, &baselines, at));
    assert_eq!(
        queue
            .iter()
            .map(|job| job.mapping_id.as_str())
            .collect::<Vec<_>>(),
        [
            "manual-first",
            "due-first",
            "manual-later",
            "due-later",
            "regular-first",
            "regular-later",
        ]
    );
    assert!(!prioritize_overdue_checks(&mut queue, &baselines, at));
}

#[test]
fn workdir_damage_engine_change_and_open_recovery_prevent_skips() {
    let Some(mut fx) = Fixture::new() else {
        return;
    };
    let (feed, requests) = server(&[
        (200, ROOT),
        (200, START),
        (200, ROOT),
        (200, CLEAN),
        (200, ROOT),
        (200, CLEAN),
        (200, ROOT),
        (200, CLEAN), // Recovery recheck before full admission.
        (200, ROOT),
        (200, CLEAN),
    ]);
    fx.open(feed);
    fx.back_off_live_poll();
    fx.automatic();
    assert_eq!(fx.runs(), 1);
    {
        let mut guard = fx.manager().inner.state.lock().unwrap();
        guard
            .skip_baselines
            .get_mut(&fx.mapping)
            .unwrap()
            .engine_sha256 = "old-engine".into();
    }
    fx.automatic();
    assert_eq!(fx.runs(), 2);

    let generation = {
        let guard = fx.manager().inner.state.lock().unwrap();
        guard
            .store
            .get_generation(&guard.skip_baselines[&fx.mapping].generation_id)
            .unwrap()
            .unwrap()
    };
    assert!(workdir_proof(&fx.state, &generation).is_some());
    fs::remove_file(generation.workdir_path.join("fixture.path2.lst")).unwrap();
    assert!(workdir_proof(&fx.state, &generation).is_none());
    fx.automatic();
    assert_eq!(fx.runs(), 3);

    fx.open_recovery_case();
    fx.automatic();
    assert_eq!(fx.runs(), 4);
    assert_eq!(fx.skips(), 0);
    assert_eq!(requests.join().unwrap().len(), 10);
}
