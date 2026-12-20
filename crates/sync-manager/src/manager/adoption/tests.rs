use std::sync::atomic::{AtomicBool, Ordering};

use rclone_adapter::{FakeProcessRunner, FakeRunScript, ProcessError, ProcessSpec, RunHandle};
use sync_core::AccessMarker;

use super::*;
use crate::{InMemorySecretStore, SecretStore, SecretString, scoped_credential_key};

const DRIVE_TIMEOUT: Duration = Duration::from_millis(500);
const MAC_DELAY: Duration = Duration::from_millis(650);

struct FixtureDrive {
    remote: PathBuf,
    time_out: AtomicBool,
}

fn fake_run(
    script: FakeRunScript,
    spec: &ProcessSpec,
    options: SpawnOptions,
) -> Result<RunHandle, ProcessError> {
    let runner = FakeProcessRunner::new();
    runner.push_run(script);
    runner.spawn(spec, options)
}

impl ProcessRunner for FixtureDrive {
    fn spawn(&self, spec: &ProcessSpec, options: SpawnOptions) -> Result<RunHandle, ProcessError> {
        if self.time_out.load(Ordering::Relaxed) {
            return Err(ProcessError::TimedOut);
        }
        let (target_index, target) = spec
            .args
            .iter()
            .enumerate()
            .find_map(|(index, arg)| {
                arg.to_str()?
                    .strip_prefix("fixture:")
                    .map(|path| (index, path))
            })
            .unwrap();
        if spec.args[0] == "copyto" {
            fs::copy(self.remote.join(target), Path::new(&spec.args[2])).unwrap();
            return fake_run(FakeRunScript::default(), spec, options);
        }
        assert_eq!(spec.args[0], "lsjson");
        assert!(options.listing_progress.is_none());
        let mut local = spec.clone();
        local.args[target_index] = self.remote.join(target).into_os_string();
        local
            .args
            .truncate(local.args.iter().position(|arg| arg == "--config").unwrap());
        local.args.retain(|arg| arg != "--fast-list");
        let config = self.remote.join("empty.conf");
        local
            .args
            .extend(["--config".into(), config.into_os_string()]);
        let output = RealProcessRunner
            .spawn(&local, SpawnOptions::default())?
            .wait()?;
        assert!(output.exit_status.is_success(), "{:?}", output.output);
        let mut entries: Vec<serde_json::Value> =
            serde_json::from_str(&output.output.stdout_text()).unwrap();
        for entry in &mut entries {
            if entry["IsDir"] == true {
                entry["ID"] = format!("fixture-{}", entry["Name"].as_str().unwrap()).into();
            }
        }
        fake_run(
            FakeRunScript {
                lines: vec![OutputLine {
                    stream: StreamKind::Stdout,
                    text: serde_json::to_string(&entries).unwrap(),
                    truncated: false,
                }],
                ..Default::default()
            },
            spec,
            options,
        )
    }
}

struct Fixture {
    manager: SyncManager,
    command: AddMappingCommand,
    account: AccountRecord,
    runner: Arc<FixtureDrive>,
    _scratch: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Option<Self> {
        let binary = rclone_adapter::pinned_binary_path()?;
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().canonicalize().unwrap();
        let state = root.join("state");
        let account_dir = state.join("accounts/fixture");
        fs::create_dir_all(&account_dir).unwrap();
        let config_path = account_dir.join("rclone.conf");
        fs::write(&config_path, "[fixture]\ntype = local\n").unwrap();
        let remote = root.join("remote");
        fs::create_dir_all(remote.join("Data/Research")).unwrap();
        fs::write(remote.join("empty.conf"), "").unwrap();
        let local = root.join("local");
        fs::create_dir(&local).unwrap();
        fs::write(local.join("same.txt"), b"same").unwrap();
        fs::write(remote.join("Data/Research/same.txt"), b"same").unwrap();

        let runner = Arc::new(FixtureDrive {
            remote,
            time_out: AtomicBool::new(false),
        });
        let secrets = Arc::new(InMemorySecretStore::new());
        let mut config = AccountServiceConfig::with_state_dir(&state);
        config.secret_store = secrets.clone();
        config.process_runner = runner.clone();
        config.rclone_binary_override = Some(binary);
        config.password_command_factory = Some(Arc::new(|_| {
            Ok(rclone_adapter::PasswordCommand::new("/bin/echo", vec!["fixture".into()]).unwrap())
        }));
        let manager =
            SyncManager::open_with_account_config(ManagerConfig::with_state_dir(&state), config)
                .unwrap();
        let guard = manager.inner.state.lock().unwrap();
        let account = AccountRecord {
            id: AccountId::new("fixture"),
            display_name: "Fixture Drive".into(),
            kind: "drive".into(),
            remote_name: "fixture".into(),
            remote_root_folder_id: "fixture-root".into(),
            config_path,
            auth_status: "ready".into(),
            created_at: guard.device.created_at.clone(),
            updated_at: guard.device.created_at.clone(),
        };
        guard.store.upsert_account(&account).unwrap();
        secrets
            .create_secret(
                &scoped_credential_key(guard.device.id.as_str(), account.id.as_str()).unwrap(),
                &SecretString::new("fixture"),
            )
            .unwrap();
        drop(guard);
        let command = AddMappingCommand::drive(
            "research",
            account.id.clone(),
            CloudCollection {
                folder_id: "fixture-Research".into(),
                display_path: "Data/Research".into(),
                ancestor_ids: vec!["fixture-root".into(), "fixture-Data".into()],
            },
            &local,
            root.join("recovery"),
        )
        .unwrap();
        Some(Self {
            manager,
            command,
            account,
            runner,
            _scratch: scratch,
        })
    }
}

#[test]
fn comparison_gets_a_drive_deadline_after_slow_mac_checksums() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let review = fixture
        .manager
        .compare_for_adoption_with_timeout(
            &fixture.command,
            &ProcessControl::default(),
            &mut |phase| {
                if matches!(phase, PreflightPhase::MacChecksums(0)) {
                    thread::sleep(MAC_DELAY);
                }
            },
            DRIVE_TIMEOUT,
        )
        .unwrap();
    assert_eq!(review.totals(AdoptionGroup::Identical).files, 1);
}

#[test]
fn comparison_timeout_has_retry_copy() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.runner.time_out.store(true, Ordering::Relaxed);
    let error = fixture
        .manager
        .compare_for_adoption(&fixture.command, &ProcessControl::default(), &mut |_| {})
        .unwrap_err();
    assert_eq!(
        format!("{} {}", error.cause(), error.next_step()),
        "Comparing the folders took too long. Choose Check again."
    );
}

#[test]
fn comparison_cancellation_reaches_the_drive_checksum_call() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let cancellation = ProcessControl::default();
    let error = fixture
        .manager
        .compare_for_adoption(&fixture.command, &cancellation, &mut |phase| {
            if matches!(phase, PreflightPhase::DriveChecksums(0)) {
                cancellation.cancel();
            }
        })
        .unwrap_err();
    assert!(error.cause().ends_with("operation canceled"), "{error}");
}

struct SlowMacChecksums;

impl ProcessRunner for SlowMacChecksums {
    fn spawn(&self, spec: &ProcessSpec, options: SpawnOptions) -> Result<RunHandle, ProcessError> {
        assert_eq!(spec.args[0], "lsjson");
        assert!(spec.args.iter().any(|arg| arg == "--hash-type=md5"));
        assert!(options.listing_progress.is_none());
        thread::sleep(MAC_DELAY);
        RealProcessRunner.spawn(spec, options)
    }
}

#[test]
fn verify_live_gets_a_drive_deadline_after_slow_mac_checksums() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    let inner = &fixture.manager.inner;
    fixture
        .manager
        .add_mapping(fixture.command.clone())
        .unwrap();
    let mapping = lookup_mapping(&inner.state.lock().unwrap().store, &fixture.command.id).unwrap();
    let marker = AccessMarker::from_collection(&mapping.collection).format();
    fs::write(
        fixture
            .runner
            .remote
            .join("Data/Research")
            .join(ACCESS_MARKER_FILENAME),
        marker,
    )
    .unwrap();
    fs::create_dir_all(
        fixture
            .runner
            .remote
            .join("Recovery/fixture-Research")
            .join(mapping.device_id.as_str()),
    )
    .unwrap();
    let generation = run_init_preflight_unlocked(
        inner,
        &mapping,
        (&fixture.account, None),
        &[],
        1,
        InitialSetup::Adoption(&ProcessControl::default()),
        &|| false,
    )
    .unwrap()
    .unwrap()
    .gen_record;
    let resolution = Resolution {
        changes: Vec::new(),
        expected: [(
            "same.txt".into(),
            Contents {
                size: 4,
                md5: "51037a4a37730f52c8732586d3aaa316".into(),
            },
        )]
        .into(),
    };
    let cancellation = ProcessControl::default();
    let scratch = tempfile::tempdir_in(&inner.state_dir).unwrap();
    let shared_deadline = cancellation.with_fresh_timeout(DRIVE_TIMEOUT);
    let drive = initialization_drive(inner, &fixture.account, &shared_deadline, None).unwrap();
    let mut execution = AdoptionExecution::new(
        inner,
        &mapping,
        &generation,
        scratch.path(),
        Some(drive),
        &cancellation,
    )
    .unwrap();
    execution.runner.runner = &SlowMacChecksums;
    execution.verify_live(&resolution, false).unwrap();
}
