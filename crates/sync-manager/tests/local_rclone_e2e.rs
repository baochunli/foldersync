use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant, SystemTime},
};

use rclone_adapter::{
    InitPreference, ProcessControl, ProcessError, ProcessRunner, ProcessSpec, RealProcessRunner,
    RunHandle, SpawnOptions, pinned_binary_path,
};
use sha2::{Digest, Sha256};
use sync_core::{
    ACCESS_MARKER_FILENAME, AccessMarker, Execution, MappingId, Readiness, RunOutcome,
    policy::SUGGESTED_EXCLUSIONS,
};
use sync_manager::{
    AddMappingCommand, AdoptionChoice, AdoptionGroup, BisyncLauncher, CommandOutcome,
    FakeProcessInspector, InitializeCommand, LaunchPlan, LiveProcessInfo, ManagerConfig,
    ManagerError, ManagerEvent, OsProcessInspector, ProcessInspector, ProcessProbeResult,
    RealBisyncLauncher, RunRecord, SqliteStateStore, SyncManager,
};
use tempfile::TempDir;

struct SlowFirstSync;

impl ProcessRunner for SlowFirstSync {
    fn spawn(&self, spec: &ProcessSpec, options: SpawnOptions) -> Result<RunHandle, ProcessError> {
        let mut spec = spec.clone();
        if spec.args.first().is_some_and(|arg| arg == "bisync") {
            spec.args.extend([
                "--disable=Copy".into(),
                "--transfers=1".into(),
                "--bwlimit=512Ki".into(),
                "--stats=200ms".into(),
            ]);
        }
        RealProcessRunner.spawn(&spec, options)
    }
}

struct SlowNormalSync;

impl ProcessRunner for SlowNormalSync {
    fn spawn(&self, spec: &ProcessSpec, options: SpawnOptions) -> Result<RunHandle, ProcessError> {
        let mut spec = spec.clone();
        if spec.args.iter().any(|arg| arg == "--recover") {
            spec.args.extend([
                "--checkers=1".into(),
                "--disable=Copy".into(),
                "--transfers=1".into(),
                "--bwlimit=512Ki".into(),
                "--stats=100ms".into(),
            ]);
        }
        RealProcessRunner.spawn(&spec, options)
    }
}

struct SeedLegacyName(PathBuf);

impl ProcessRunner for SeedLegacyName {
    fn spawn(&self, spec: &ProcessSpec, options: SpawnOptions) -> Result<RunHandle, ProcessError> {
        if spec.args.first().is_some_and(|arg| arg == "bisync")
            && spec.args.iter().any(|arg| arg == "--resync-mode")
        {
            // Insert the old name after FolderSync's setup checks so pinned
            // bisync records it in a genuine baseline on both sides.
            write_rel(&self.0, "Meeting 10:30.txt", b"meeting notes");
        }
        RealProcessRunner.spawn(spec, options)
    }
}

struct RealFixture {
    temp: TempDir,
    state_dir: PathBuf,
    local_dir: PathBuf,
    remote_dir: PathBuf,
    local_recovery: PathBuf,
    remote_recovery: PathBuf,
}

impl RealFixture {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let state_dir = tmp.path().join("state");
        let local_dir = tmp.path().join("local_research");
        let remote_dir = tmp.path().join("remote_research");
        let local_recovery = tmp.path().join("local_recovery");
        let remote_recovery = tmp.path().join("remote_recovery");
        fs::create_dir_all(&local_dir).unwrap();
        fs::create_dir_all(&remote_dir).unwrap();
        fs::create_dir_all(&local_recovery).unwrap();
        fs::create_dir_all(&remote_recovery).unwrap();
        Self {
            temp: tmp,
            state_dir,
            local_dir,
            remote_dir,
            local_recovery,
            remote_recovery,
        }
    }

    fn open_manager(&self) -> SyncManager {
        SyncManager::open(ManagerConfig::with_state_dir(&self.state_dir)).unwrap()
    }

    fn add_mapping_cmd(&self) -> AddMappingCommand {
        AddMappingCommand::local_fixture(
            "research",
            "local-1",
            "Data/Research",
            &self.local_dir,
            &self.remote_dir,
            &self.local_recovery,
            &self.remote_recovery,
        )
        .unwrap()
    }
}

fn require_pinned_rclone(test_name: &str) -> bool {
    if pinned_binary_path().is_none() {
        eprintln!(
            "Skipping {test_name}: pinned rclone binary is absent; run scripts/fetch-rclone.sh"
        );
        return false;
    }
    true
}

#[test]
fn adoption_review_uses_frozen_filters_and_projected_mac_names() {
    if !require_pinned_rclone("adoption_review_uses_frozen_filters_and_projected_mac_names") {
        return;
    }
    let fixture = RealFixture::new();
    let manager = fixture.open_manager();
    manager
        .register_local_fixture_account("local-1", "Local fixture")
        .unwrap();
    write_rel(&fixture.local_dir, "shared.txt", b"match");
    write_rel(&fixture.remote_dir, "shared.txt", b"match");
    write_rel(&fixture.local_dir, "Meeting 10:30.txt", b"agenda");
    write_rel(&fixture.remote_dir, "Meeting 10-30.txt", b"agenda");
    let excluded = "ignored/private\nname.txt";
    write_rel(&fixture.local_dir, excluded, b"leave alone");
    write_rel(&fixture.remote_dir, "remote-only.txt", b"download this");
    let mut request = fixture.add_mapping_cmd();
    request.extra_exclusions.insert("/ignored/**".into());
    let mut hashed_files = 0;
    let review = manager
        .compare_for_adoption(&request, &ProcessControl::default(), &mut |phase| {
            if let sync_manager::PreflightPhase::MacChecksums(count) = phase {
                hashed_files = count;
            }
        })
        .unwrap();
    assert_eq!(hashed_files, 2, "Only included Mac files should be hashed");
    assert_eq!(review.totals(AdoptionGroup::Identical).files, 2);
    assert_eq!(review.totals(AdoptionGroup::MacOnly).files, 0);
    assert_eq!(review.totals(AdoptionGroup::DriveOnly).files, 1);
    assert!(!fixture.local_dir.join(ACCESS_MARKER_FILENAME).exists());
    assert!(!fixture.remote_dir.join(ACCESS_MARKER_FILENAME).exists());
    assert!(fixture.local_dir.join("Meeting 10:30.txt").exists());

    let id = request.id.clone();
    manager.add_mapping(request).unwrap();
    manager
        .start_adoption(id, review.fingerprint().into(), BTreeMap::new())
        .unwrap();
    let done = manager.wait_until_idle(Duration::from_secs(45)).unwrap();
    assert!(
        done.mappings[0].scheduling_enabled,
        "{:?}",
        done.mappings[0]
    );
    assert_eq!(
        fs::read(fixture.local_dir.join("Meeting 10-30.txt")).unwrap(),
        b"agenda"
    );
    assert!(!fixture.local_dir.join("Meeting 10:30.txt").exists());
    assert_eq!(
        fs::read(fixture.local_dir.join(excluded)).unwrap(),
        b"leave alone"
    );
    assert!(!fixture.remote_dir.join(excluded).exists());
}

#[test]
fn adoption_baselines_identical_files_and_rejects_a_changed_review() {
    if !require_pinned_rclone("adoption_baselines_identical_files_and_rejects_a_changed_review") {
        return;
    }
    let fixture = RealFixture::new();
    let manager = fixture.open_manager();
    manager
        .register_local_fixture_account("local-1", "Local fixture")
        .unwrap();
    write_rel(&fixture.local_dir, "shared.txt", b"same");
    write_rel(&fixture.remote_dir, "shared.txt", b"same");
    let request = fixture.add_mapping_cmd();
    let id = request.id.clone();
    let review = manager
        .compare_for_adoption(&request, &ProcessControl::default(), &mut |_| {})
        .unwrap();
    manager.add_mapping(request.clone()).unwrap();
    write_rel(&fixture.remote_dir, "shared.txt", b"edit");
    manager
        .start_adoption(id.clone(), review.fingerprint().into(), BTreeMap::new())
        .unwrap();
    let stopped = manager.wait_until_idle(Duration::from_secs(45)).unwrap();
    assert!(!stopped.mappings[0].scheduling_enabled);
    assert!(!fixture.local_dir.join(ACCESS_MARKER_FILENAME).exists());
    assert!(!fixture.remote_dir.join(ACCESS_MARKER_FILENAME).exists());
    assert_eq!(
        fs::read(fixture.remote_dir.join("shared.txt")).unwrap(),
        b"edit"
    );
    write_rel(&fixture.remote_dir, "shared.txt", b"same");
    let review = manager
        .compare_for_adoption(&request, &ProcessControl::default(), &mut |_| {})
        .unwrap();
    manager
        .start_adoption(id.clone(), review.fingerprint().into(), BTreeMap::new())
        .unwrap();
    let done = manager.wait_until_idle(Duration::from_secs(45)).unwrap();
    assert!(
        done.mappings[0].scheduling_enabled,
        "{:?}",
        done.mappings[0]
    );
    assert_eq!(manager.list_runs(&id).unwrap()[0].files_transferred, 0);
    let state = fixture.state_dir.join("mappings/research");
    assert!(!state.join("adoption.json").exists());
    assert!(fs::read_dir(&state).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("adopt-")
    }));
    manager.run_now(id.clone()).unwrap();
    manager.wait_until_idle(Duration::from_secs(45)).unwrap();
    let latest = &manager.list_runs(&id).unwrap()[0];
    assert_eq!(latest.outcome_kind.as_deref(), Some("success"));
    assert_eq!(latest.files_transferred, 0);
}

#[test]
fn adoption_removal_cleans_legacy_journal_before_readding_same_id() {
    if !require_pinned_rclone("adoption_removal_cleans_legacy_journal_before_readding_same_id") {
        return;
    }
    let fixture = RealFixture::new();
    let manager = fixture.open_manager();
    manager
        .register_local_fixture_account("local-1", "Local fixture")
        .unwrap();
    write_rel(&fixture.local_dir, "notes", b"Mac");
    write_rel(&fixture.remote_dir, "notes", b"Drive");
    let request = fixture.add_mapping_cmd();
    let id = request.id.clone();
    let review = manager
        .compare_for_adoption(&request, &ProcessControl::default(), &mut |_| {})
        .unwrap();
    manager.add_mapping(request.clone()).unwrap();
    manager
        .start_adoption(
            id.clone(),
            review.fingerprint().into(),
            BTreeMap::from([("notes".into(), AdoptionChoice::UseDrive)]),
        )
        .unwrap();
    let ready = manager.wait_until_idle(Duration::from_secs(45)).unwrap();
    assert!(ready.mappings[0].scheduling_enabled);
    let recovery_before = tree_hashes(&fixture.local_recovery);
    assert_eq!(
        recovery_before.values().collect::<Vec<_>>(),
        [&sha256_bytes(b"Mac")]
    );

    // Simulate the private artifacts left by a previously shipped completed adoption.
    let state = fixture.state_dir.join("mappings/research");
    let legacy_id = "6a8d8992-0f59-4180-bb0e-d04488e96a56";
    let stage = state.join(format!("adopt-{legacy_id}"));
    fs::create_dir_all(&stage).unwrap();
    fs::write(stage.join("progress.json"), b"2").unwrap();
    fs::write(
        state.join("adoption.json"),
        serde_json::json!({
            "id": legacy_id,
            "roots": { "mac": [0, 0], "fixture_drive": null },
            "resolution": { "changes": [], "expected": {} },
        })
        .to_string(),
    )
    .unwrap();
    manager.remove_mapping(id.clone()).unwrap();
    manager.add_mapping(request).unwrap();
    assert!(!manager.adoption_pending(&id).unwrap());
    assert!(!state.join("adoption.json").exists());
    assert!(!stage.exists());
    let review = manager
        .compare_saved_adoption(&id, &ProcessControl::default())
        .unwrap();
    manager
        .start_adoption(id, review.fingerprint().into(), BTreeMap::new())
        .unwrap();
    let ready = manager.wait_until_idle(Duration::from_secs(45)).unwrap();
    assert!(ready.mappings[0].scheduling_enabled);
    assert_eq!(tree_hashes(&fixture.local_recovery), recovery_before);
    assert_eq!(fs::read(fixture.local_dir.join("notes")).unwrap(), b"Drive");
}

#[test]
fn adoption_keep_both_reserves_excluded_paths_case_aliases_and_directories() {
    if !require_pinned_rclone(
        "adoption_keep_both_reserves_excluded_paths_case_aliases_and_directories",
    ) {
        return;
    }
    let fixture = RealFixture::new();
    let manager = fixture.open_manager();
    manager
        .register_local_fixture_account("local-1", "Local fixture")
        .unwrap();
    write_rel(&fixture.local_dir, "notes.txt", b"Mac");
    write_rel(&fixture.remote_dir, "notes.txt", b"Drive");
    write_rel(&fixture.local_dir, "notes.txt.conflict2", b"Excluded");
    write_rel(&fixture.remote_dir, "NOTES.TXT.CONFLICT3", b"Case alias");
    fs::create_dir(fixture.remote_dir.join("notes.txt.conflict4")).unwrap();
    let mut request = fixture.add_mapping_cmd();
    request
        .extra_exclusions
        .insert("/notes.txt.conflict2".into());
    let id = request.id.clone();
    let review = manager
        .compare_for_adoption(&request, &ProcessControl::default(), &mut |_| {})
        .unwrap();
    manager.add_mapping(request).unwrap();
    manager
        .start_adoption(id, review.fingerprint().into(), BTreeMap::new())
        .unwrap();
    let ready = manager.wait_until_idle(Duration::from_secs(45)).unwrap();
    assert!(
        ready.mappings[0].scheduling_enabled,
        "{:?}",
        ready.mappings[0]
    );
    for root in [&fixture.local_dir, &fixture.remote_dir] {
        assert_eq!(fs::read(root.join("notes.txt")).unwrap(), b"Mac");
        assert_eq!(
            fs::read(root.join("notes.txt.conflict5")).unwrap(),
            b"Drive"
        );
        assert_eq!(
            fs::read(root.join("NOTES.TXT.CONFLICT3")).unwrap(),
            b"Case alias"
        );
    }
    assert_eq!(
        fs::read(fixture.local_dir.join("notes.txt.conflict2")).unwrap(),
        b"Excluded"
    );
    assert!(fixture.remote_dir.join("notes.txt.conflict4").is_dir());
}

#[test]
fn adoption_applies_all_choices_and_preserves_displaced_files() {
    if !require_pinned_rclone("adoption_applies_all_choices_and_preserves_displaced_files") {
        return;
    }
    use AdoptionChoice::{Recovery, UseDrive, UseMac};
    let fixture = RealFixture::new();
    let manager = fixture.open_manager();
    manager
        .register_local_fixture_account("local-1", "Local fixture")
        .unwrap();
    for file in ["keep-both.txt", "use-drive.txt", "use-mac.txt"] {
        write_rel(&fixture.local_dir, file, b"mac version");
        write_rel(&fixture.remote_dir, file, b"drive version");
    }
    for (root, name) in [(&fixture.local_dir, "mac"), (&fixture.remote_dir, "drive")] {
        write_rel(root, &format!("{name}-copy.txt"), name.as_bytes());
        write_rel(root, &format!("{name}-recover.txt"), name.as_bytes());
    }
    let request = fixture.add_mapping_cmd();
    let id = request.id.clone();
    let review = manager
        .compare_for_adoption(&request, &ProcessControl::default(), &mut |_| {})
        .unwrap();
    manager.add_mapping(request).unwrap();
    manager
        .start_adoption(
            id.clone(),
            review.fingerprint().into(),
            BTreeMap::from([
                ("use-drive.txt".into(), UseDrive),
                ("use-mac.txt".into(), UseMac),
                ("mac-recover.txt".into(), Recovery),
                ("drive-recover.txt".into(), Recovery),
            ]),
        )
        .unwrap();
    let after = manager.wait_until_idle(Duration::from_secs(90)).unwrap();
    assert!(
        after.mappings[0].scheduling_enabled,
        "{:?}",
        after.mappings[0]
    );
    let expected = BTreeMap::from([
        ("keep-both.txt".into(), sha256_bytes(b"mac version")),
        (
            "keep-both.txt.conflict2".into(),
            sha256_bytes(b"drive version"),
        ),
        ("use-drive.txt".into(), sha256_bytes(b"drive version")),
        ("use-mac.txt".into(), sha256_bytes(b"mac version")),
        ("mac-copy.txt".into(), sha256_bytes(b"mac")),
        ("drive-copy.txt".into(), sha256_bytes(b"drive")),
    ]);
    assert_eq!(tree_hashes(&fixture.local_dir), expected);
    assert_eq!(tree_hashes(&fixture.remote_dir), expected);
    for (root, name, present) in [
        (
            &fixture.local_recovery,
            "mac-recover.txt",
            b"mac".as_slice(),
        ),
        (&fixture.local_recovery, "use-drive.txt", b"mac version"),
        (&fixture.remote_recovery, "drive-recover.txt", b"drive"),
        (&fixture.remote_recovery, "use-mac.txt", b"drive version"),
    ] {
        assert!(
            tree_hashes(root)
                .iter()
                .any(|(path, hash)| path.ends_with(name) && hash == &sha256_bytes(present))
        );
    }
}

#[test]
fn adoption_continues_after_stop_and_replays_a_completed_move() {
    if !require_pinned_rclone("adoption_continues_after_stop_and_replays_a_completed_move") {
        return;
    }
    let fixture = RealFixture::new();
    let request = fixture.add_mapping_cmd();
    let id = request.id.clone();
    let manager = fixture.open_manager();
    manager
        .register_local_fixture_account("local-1", "Local fixture")
        .unwrap();
    write_rel(&fixture.local_dir, "shared", b"match");
    write_rel(&fixture.remote_dir, "shared", b"match");
    let mut choices = BTreeMap::new();
    for index in 0..20 {
        let name = format!("mac-{index:02}");
        write_rel(&fixture.local_dir, &name, b"keep in recovery");
        choices.insert(name, AdoptionChoice::Recovery);
    }
    let comparison = manager
        .compare_for_adoption(&request, &ProcessControl::default(), &mut |_| {})
        .unwrap();
    manager.add_mapping(request).unwrap();
    manager
        .start_adoption(id.clone(), comparison.fingerprint().into(), choices)
        .unwrap();
    let start = Instant::now();
    while fixture.local_dir.join("mac-00").exists() {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "The first file was not moved"
        );
        thread::sleep(Duration::from_millis(5));
    }
    manager.stop_run(id.clone()).unwrap();
    let stopped = manager.wait_until_idle(Duration::from_secs(45)).unwrap();
    assert!(!stopped.mappings[0].scheduling_enabled);
    assert!(manager.adoption_pending(&id).unwrap());
    assert!(
        manager
            .initialize(InitializeCommand {
                mapping_id: id.clone(),
                expected_direction: None
            })
            .is_err()
    );
    drop(manager);

    // Replay the crash boundary after a literal move and before its checkpoint.
    let journal = fixture.state_dir.join("mappings/research/adoption.json");
    let saved: serde_json::Value = serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
    let adoption_id = saved["id"].as_str().unwrap();
    let checkpoint = journal
        .with_file_name(format!("adopt-{adoption_id}"))
        .join("progress.json");
    if let Ok(data) = fs::read_to_string(&checkpoint) {
        let position: usize = data.parse().unwrap();
        fs::write(checkpoint, position.saturating_sub(1).to_string()).unwrap();
    }
    let manager = fixture.open_manager();
    manager.resume_adoption(id.clone()).unwrap();
    let resumed = manager.wait_until_idle(Duration::from_secs(90)).unwrap();
    assert!(
        resumed.mappings[0].scheduling_enabled,
        "{:?}",
        resumed.mappings[0]
    );
    assert_eq!(tree_hashes(&fixture.local_recovery).len(), 20);
    assert_eq!(
        tree_hashes(&fixture.local_dir),
        tree_hashes(&fixture.remote_dir)
    );
}

fn write_rel(root: &Path, rel: &str, bytes: &[u8]) {
    let full = root.join(rel);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(&full, bytes).unwrap();
}

fn sha256_bytes(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn tree_hashes(root: &Path) -> BTreeMap<String, String> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(base, &path, out);
            } else {
                let rel = path
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                if rel == ACCESS_MARKER_FILENAME {
                    continue;
                }
                out.insert(rel, sha256_bytes(&fs::read(&path).unwrap()));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

fn stop_real_first_sync(
    fx: &RealFixture,
    direction: InitPreference,
    keep_partial_fixture: bool,
) -> RunRecord {
    let (source, destination) = match direction {
        InitPreference::Path1 => (&fx.local_dir, &fx.remote_dir),
        InitPreference::Path2 => (&fx.remote_dir, &fx.local_dir),
    };
    for i in 0..8 {
        write_rel(source, &format!("file-{i}"), &vec![i; 512 * 1024]);
    }
    write_rel(source, "omit/protected.txt", b"source exclusion");
    let mut config = ManagerConfig::with_state_dir(&fx.state_dir);
    config.launcher = Arc::new(RealBisyncLauncher::with_process_runner(
        None,
        Arc::new(SlowFirstSync),
    ));
    let manager = SyncManager::open(config).unwrap();
    manager
        .register_local_fixture_account("local-1", "Local fixture")
        .unwrap();
    let mut mapping = fx.add_mapping_cmd();
    mapping.extra_exclusions.insert("/omit/".into());
    manager.add_mapping(mapping).unwrap();
    let id = MappingId::new("research");
    manager
        .initialize(InitializeCommand {
            mapping_id: id.clone(),
            expected_direction: Some(direction),
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    let partial_fixture = loop {
        let names: Vec<_> = fs::read_dir(destination)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        if names.iter().any(|name| {
            name.to_str()
                .is_some_and(|name| name.len() == 6 && name.starts_with("file-"))
        }) {
            if !keep_partial_fixture {
                break None;
            }
            if let Some((name, bytes)) = names
                .iter()
                .filter_map(|name| {
                    let name = name.to_str()?;
                    if !name.ends_with(".partial") {
                        return None;
                    }
                    let bytes = fs::read(destination.join(name)).ok()?;
                    (!bytes.is_empty() && bytes.len() < 256 * 1024)
                        .then(|| (name.to_owned(), bytes))
                })
                .next()
            {
                break Some((name, bytes));
            }
        }
        assert!(
            Instant::now() < deadline,
            "no completed file or requested staging partial observed"
        );
        thread::sleep(Duration::from_millis(15));
    };
    manager.stop_run(id.clone()).unwrap();
    manager.wait_until_idle(Duration::from_secs(90)).unwrap();
    let run = manager.list_runs(&id).unwrap().remove(0);
    assert_eq!(run.outcome_kind.as_deref(), Some("stopped"));
    manager.shutdown().unwrap();
    if let Some((name, bytes)) = partial_fixture {
        let final_name = name.split('.').next().unwrap();
        assert!(
            !destination.join(final_name).exists(),
            "the staged file completed before Stop"
        );
        // A graceful engine Stop removes its scratch file. Restore the observed
        // staging bytes to exercise the residue an abrupt exit would leave.
        write_rel(destination, &name, &bytes);
    }
    run
}

fn file_manifest(root: &Path) -> BTreeMap<String, (String, SystemTime)> {
    tree_hashes(root)
        .into_iter()
        .map(|(path, hash)| {
            let mtime = fs::metadata(root.join(&path)).unwrap().modified().unwrap();
            (path, (hash, mtime))
        })
        .collect()
}

fn assert_resume_refused(manager: &SyncManager, id: &MappingId, path: &str) {
    let stale = manager.list_runs(id).unwrap().len();
    manager.resume_first_sync(id.clone()).unwrap();
    let snapshot = manager.wait_until_idle(Duration::from_secs(90)).unwrap();
    let runs = manager.list_runs(id).unwrap();
    assert_eq!(runs.len(), stale + 1);
    assert_eq!(
        runs[0].child_pid, None,
        "unsafe subset launched: {:?}",
        runs[0]
    );
    assert!(
        runs[0]
            .outcome_detail
            .as_deref()
            .is_some_and(|detail| detail.contains(path)),
        "{:?}",
        runs[0]
    );
    assert!(!snapshot.mappings[0].scheduling_enabled);
}

fn verify_stopped_and_resume(direction: InitPreference) {
    let fx = RealFixture::new();
    let first = stop_real_first_sync(&fx, direction, false);
    let (source, destination) = match direction {
        InitPreference::Path1 => (&fx.local_dir, &fx.remote_dir),
        InitPreference::Path2 => (&fx.remote_dir, &fx.local_dir),
    };
    let original = file_manifest(source);
    let completed_before_resume = tree_hashes(destination);
    let copied = completed_before_resume.len();
    assert!((1..8).contains(&copied), "{completed_before_resume:?}");

    let manager = fx.open_manager();
    let snapshot = manager.snapshot();
    let stopped = snapshot.mappings[0].stopped_first_sync.as_ref().unwrap();
    assert_eq!(stopped.files_copied, copied as u64);
    assert_eq!(stopped.total_files, Some(8));
    assert_eq!(
        snapshot.mappings[0].last_run_outcome,
        Some(RunOutcome::Stopped)
    );
    assert_eq!(snapshot.mappings[0].status_text, "Stopped");
    assert!(!snapshot.mappings[0].scheduling_enabled);
    assert_eq!(snapshot.mappings[0].counters.open_recovery_cases, 0);
    let id = MappingId::new("research");

    // A suffix alone doesn't make a destination-only file an engine partial.
    write_rel(destination, "extra.partial", b"keep this");
    assert_resume_refused(&manager, &id, "extra.partial");
    assert_eq!(
        fs::read(destination.join("extra.partial")).unwrap(),
        b"keep this"
    );
    fs::remove_file(destination.join("extra.partial")).unwrap();

    let sample = completed_before_resume.keys().next().unwrap();
    let path = destination.join(sample);
    let bytes = fs::read(&path).unwrap();
    fs::write(&path, b"unexpected replacement").unwrap();
    assert_resume_refused(&manager, &id, sample);
    assert_eq!(fs::read(&path).unwrap(), b"unexpected replacement");
    fs::write(&path, &bytes).unwrap();
    let mtime = original[sample].1;
    fs::File::open(&path)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(mtime + Duration::from_secs(2)))
        .unwrap();
    assert_resume_refused(&manager, &id, sample);
    fs::File::open(&path)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(mtime))
        .unwrap();

    write_rel(destination, "omit/protected.txt", b"destination exclusion");
    let events = manager.subscribe_events(1024);
    manager.resume_first_sync(id.clone()).unwrap();
    let snapshot = manager.wait_until_idle(Duration::from_secs(90)).unwrap();
    assert_eq!(
        snapshot.mappings[0].readiness,
        Readiness::Ready,
        "{:?}",
        snapshot.mappings[0]
    );
    assert!(snapshot.mappings[0].scheduling_enabled);
    assert_eq!(
        snapshot.mappings[0].active_generation_id.as_ref(),
        Some(&first.generation_id)
    );
    assert_eq!(file_manifest(source), original);
    let expected: BTreeMap<_, _> = original
        .iter()
        .filter(|(path, _)| !path.starts_with("omit/"))
        .map(|(path, value)| (path.clone(), value.clone()))
        .chain([(
            "omit/protected.txt".to_owned(),
            (
                sha256_bytes(b"destination exclusion"),
                fs::metadata(destination.join("omit/protected.txt"))
                    .unwrap()
                    .modified()
                    .unwrap(),
            ),
        )])
        .collect();
    assert_eq!(file_manifest(destination), expected);
    assert!(tree_hashes(&fx.local_recovery).is_empty());
    assert!(tree_hashes(&fx.remote_recovery).is_empty());
    let last = manager.list_runs(&id).unwrap().remove(0);
    assert_eq!(last.mode, first.mode);
    assert_eq!(last.backup_dir1, first.backup_dir1);
    assert_eq!(last.backup_dir2, first.backup_dir2);
    assert_eq!(last.workdir_path, first.workdir_path);
    assert_eq!(last.files_already_present, copied as u64);
    assert_eq!(last.first_sync_total_files, Some(8));
    assert!(
        events
            .try_iter()
            .any(|event| matches!(event, ManagerEvent::RunProgress {
        files_already_present, first_sync_total_files: Some(8), ..
    } if files_already_present == copied as u64))
    );
    manager.shutdown().unwrap();
}

#[test]
fn stopped_first_sync_is_neutral_and_resumes_upload_after_restart() {
    if require_pinned_rclone("resume interrupted upload") {
        verify_stopped_and_resume(InitPreference::Path1);
    }
}

#[test]
fn stopped_first_sync_is_neutral_and_resumes_download_after_restart() {
    if require_pinned_rclone("resume interrupted download") {
        verify_stopped_and_resume(InitPreference::Path2);
    }
}

struct DestinationChangedDuringPrepare {
    destination: PathBuf,
    launcher: RealBisyncLauncher,
}

impl BisyncLauncher for DestinationChangedDuringPrepare {
    fn engine_metadata(&self) -> Result<sync_manager::launcher::EngineMetadata, ManagerError> {
        self.launcher.engine_metadata()
    }

    fn prepare(
        &self,
        plan: &LaunchPlan,
    ) -> Result<sync_manager::launcher::PreparedLaunch, ManagerError> {
        write_rel(
            &self.destination,
            "added-before-launch",
            b"destination author data",
        );
        self.launcher.prepare(plan)
    }
}

#[test]
fn resume_pre_spawn_recheck_refuses_a_new_destination_file_and_changed_filters_require_review() {
    if !require_pinned_rclone("resume second subset check and filter identity") {
        return;
    }
    let fx = RealFixture::new();
    let first = stop_real_first_sync(&fx, InitPreference::Path1, false);
    let id = MappingId::new("research");
    let mut config = ManagerConfig::with_state_dir(&fx.state_dir);
    config.launcher = Arc::new(DestinationChangedDuringPrepare {
        destination: fx.remote_dir.clone(),
        launcher: RealBisyncLauncher::default(),
    });
    let manager = SyncManager::open(config).unwrap();
    assert_resume_refused(&manager, &id, "added-before-launch");
    assert_eq!(
        fs::read(fx.remote_dir.join("added-before-launch")).unwrap(),
        b"destination author data"
    );
    assert!(!fx.local_dir.join("added-before-launch").exists());
    manager.shutdown().unwrap();

    let store = SqliteStateStore::open(&fx.state_dir.join("state.sqlite")).unwrap();
    let mut mapping = store.get_mapping(&id).unwrap().unwrap();
    mapping.exclusions.push("*.changed".into());
    store.update_mapping_runtime(&mapping).unwrap();
    drop(store);
    let manager = fx.open_manager();
    let snapshot = manager.snapshot();
    assert!(snapshot.mappings[0].stopped_first_sync.is_none());
    assert_eq!(
        snapshot.mappings[0].readiness,
        Readiness::NeedsInitialization
    );
    let error = manager.resume_first_sync(id.clone()).unwrap_err();
    assert!(error.cause().contains("exclusions have changed"), "{error}");
    assert_eq!(
        manager.list_runs(&id).unwrap()[0].generation_id,
        first.generation_id
    );
    manager.shutdown().unwrap();
}

#[test]
fn orphaned_first_sync_resumes_only_after_hold_resolution_and_archives_stale_lock() {
    if !require_pinned_rclone("resume a reconciled first sync") {
        return;
    }
    let fx = RealFixture::new();
    let first = stop_real_first_sync(&fx, InitPreference::Path1, true);
    let id = MappingId::new("research");
    let (partial, partial_hash) = tree_hashes(&fx.remote_dir)
        .into_iter()
        .find(|(name, _)| name.ends_with(".partial"))
        .unwrap();
    let pid = first.child_pid.unwrap();
    let lock = fs::read_dir(&first.workdir_path)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "lck"))
        .unwrap_or_else(|| {
            let session = first.workdir_path.join("fixture");
            let lock = session.with_extension("lck");
            fs::write(
                &lock,
                serde_json::json!({ "PID": pid.to_string(), "Session": session }).to_string(),
            )
            .unwrap();
            lock
        });
    let db = rusqlite::Connection::open(fx.state_dir.join("state.sqlite")).unwrap();
    db.execute(
        "UPDATE runs SET status = 'running', finished_at = NULL WHERE id = ?1",
        [first.id.as_str()],
    )
    .unwrap();
    drop(db);

    let inspector = Arc::new(FakeProcessInspector::new());
    inspector.set_process(
        pid,
        ProcessProbeResult::Live(LiveProcessInfo {
            pid,
            start_time: first.child_start_time,
            executable: first.child_executable.clone(),
        }),
    );
    let mut config = ManagerConfig::with_state_dir(&fx.state_dir);
    config.process_inspector = inspector.clone();
    let manager = SyncManager::open(config).unwrap();
    assert!(manager.resume_first_sync(id.clone()).is_err());
    assert!(lock.is_file());
    inspector.set_process(pid, ProcessProbeResult::NotFound);
    assert!(manager.resume_first_sync(id.clone()).is_err());
    manager.complete_recovery(id.clone(), false).unwrap();
    manager.resume_first_sync(id.clone()).unwrap();
    let snapshot = manager.wait_until_idle(Duration::from_secs(90)).unwrap();
    assert_eq!(
        snapshot.mappings[0].readiness,
        Readiness::Ready,
        "{:?}",
        snapshot.mappings[0]
    );
    assert_eq!(snapshot.mappings[0].counters.open_recovery_cases, 0);
    let resumed = manager.list_runs(&id).unwrap().remove(0);
    assert!(resumed.run_dir.join("interrupted-bisync.lck").is_file());
    assert!(!lock.exists());
    assert!(!fx.remote_dir.join(&partial).exists());
    assert!(!fx.local_dir.join(&partial).exists());
    let archived = Path::new(&resumed.backup_dir2)
        .join(format!("partials-{}", resumed.id))
        .join(partial);
    assert_eq!(sha256_bytes(&fs::read(archived).unwrap()), partial_hash);
    manager.shutdown().unwrap();
}

#[test]
#[ignore = "Documents the pinned rclone concurrent-writer window on disposable local fixtures"]
fn rclone_can_replace_a_file_created_during_first_sync_publish() {
    let Some(binary) = pinned_binary_path() else {
        return;
    };
    rclone_adapter::qualify_pinned_binary().unwrap().unwrap();
    let fx = RealFixture::new();
    let workdir = fx.temp.path().join("work");
    let config = fx.temp.path().join("rclone.conf");
    fs::create_dir(&workdir).unwrap();
    fs::write(&config, b"").unwrap();
    write_rel(&fx.local_dir, "pending.bin", &vec![b'S'; 4 * 1024 * 1024]);
    let mut child = Command::new(binary)
        .arg("bisync")
        .arg(&fx.local_dir)
        .arg(&fx.remote_dir)
        .arg("--config")
        .arg(config)
        .arg("--workdir")
        .arg(&workdir)
        .arg("--backup-dir1")
        .arg(&fx.local_recovery)
        .arg("--backup-dir2")
        .arg(&fx.remote_recovery)
        .args([
            "--resync-mode",
            "path1",
            "--disable=Copy",
            "--transfers=1",
            "--bwlimit=2Mi",
            "--immutable",
            "--no-update-modtime",
            "--check-sync=true",
        ])
        .env_clear()
        .env("HOME", fx.temp.path())
        .env("FOLDERSYNC_STATE_DIR", &fx.state_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut observed_partial = false;
    while Instant::now() < deadline && child.try_wait().unwrap().is_none() {
        if fs::read_dir(&fx.remote_dir).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".partial")
        }) {
            observed_partial = true;
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    let live = fx.remote_dir.join("pending.bin");
    let injected = if observed_partial {
        use std::io::Write;
        fs::File::create_new(&live).and_then(|mut file| file.write_all(b"independent data"))
    } else {
        child.kill().ok();
        Err(std::io::Error::other("no engine partial observed"))
    };
    let status = child.wait().unwrap();
    injected.unwrap();
    assert!(status.success());
    assert_eq!(
        fs::read(&live).unwrap(),
        fs::read(fx.local_dir.join("pending.bin")).unwrap()
    );
    assert!(tree_hashes(&fx.local_recovery).is_empty());
    assert!(tree_hashes(&fx.remote_recovery).is_empty());
}

#[test]
fn suggested_directory_rules_exclude_root_and_nested_directories_only() {
    if !require_pinned_rclone("suggested_directory_rules_exclude_root_and_nested_directories_only")
    {
        return;
    }
    let fx = RealFixture::new();
    let mgr = fx.open_manager();
    mgr.register_local_fixture_account("local-1", "Local Fixture")
        .unwrap();
    let mut command = fx.add_mapping_cmd();
    for suggestion in SUGGESTED_EXCLUSIONS {
        let name = suggestion.pattern.strip_suffix("/**").unwrap();
        command
            .extra_exclusions
            .insert(suggestion.pattern.to_owned());
        for dir in [name.to_owned(), format!("a/b/{name}")] {
            write_rel(&fx.local_dir, &format!("{dir}/x.o"), b"excluded");
        }
        write_rel(&fx.local_dir, &format!("keep/{name}"), b"ordinary file");
        write_rel(
            &fx.local_dir,
            &format!("{name}-notes/x"),
            b"ordinary directory",
        );
    }
    write_rel(&fx.local_dir, "buildings/x", b"ordinary directory");
    write_rel(&fx.local_dir, "repo/.git/objects/fixture", b"git object");
    write_rel(&fx.local_dir, "repo/.gitignore", b"ignore rules");
    write_rel(&fx.local_dir, "repo/.github/workflow.yml", b"workflow");
    mgr.add_mapping(command).unwrap();
    let id = MappingId::new("research");
    mgr.initialize(InitializeCommand {
        mapping_id: id,
        expected_direction: None,
    })
    .unwrap();
    let snapshot = mgr.wait_until_idle(Duration::from_secs(30)).unwrap();
    let generation = mgr
        .get_generation(snapshot.mappings[0].active_generation_id.as_ref().unwrap())
        .unwrap()
        .unwrap();
    let rendered = fs::read_to_string(generation.filters_file_path).unwrap();
    assert!(rendered.lines().any(|line| line == "- .git/**"));
    assert!(!fx.remote_dir.join("repo/.git").exists());
    assert_eq!(
        fs::read(fx.remote_dir.join("repo/.gitignore")).unwrap(),
        b"ignore rules"
    );
    assert_eq!(
        fs::read(fx.remote_dir.join("repo/.github/workflow.yml")).unwrap(),
        b"workflow"
    );
    for suggestion in SUGGESTED_EXCLUSIONS {
        let name = suggestion.pattern.strip_suffix("/**").unwrap();
        assert!(rendered.lines().any(|line| line == format!("- {name}/**")));
        assert!(!fx.remote_dir.join(name).exists());
        assert!(!fx.remote_dir.join(format!("a/b/{name}")).exists());
        assert_eq!(
            fs::read(fx.remote_dir.join(format!("keep/{name}"))).unwrap(),
            b"ordinary file"
        );
        assert_eq!(
            fs::read(fx.remote_dir.join(format!("{name}-notes/x"))).unwrap(),
            b"ordinary directory"
        );
    }
    assert_eq!(
        fs::read(fx.remote_dir.join("buildings/x")).unwrap(),
        b"ordinary directory"
    );
    mgr.shutdown().unwrap();
}

#[test]
fn upload_initialization_propagates_files_and_persists_generation_and_run_artifacts() {
    if !require_pinned_rclone(
        "upload_initialization_propagates_files_and_persists_generation_and_run_artifacts",
    ) {
        return;
    }

    let fx = RealFixture::new();
    write_rel(&fx.local_dir, "notes.txt", b"upload-init-notes-v1");
    write_rel(&fx.local_dir, "sub/report.md", b"upload-init-report-v1");

    let mgr = fx.open_manager();
    mgr.register_local_fixture_account("local-1", "Local Fixture")
        .unwrap();
    mgr.add_mapping(fx.add_mapping_cmd()).unwrap();

    let ack = mgr
        .initialize(InitializeCommand {
            mapping_id: MappingId::new("research"),
            expected_direction: None,
        })
        .unwrap();
    assert_eq!(
        ack.outcome,
        CommandOutcome::InitializationQueued {
            mapping_id: MappingId::new("research"),
            direction: InitPreference::Path1,
        }
    );

    let snap = mgr.wait_until_idle(Duration::from_secs(30)).unwrap();
    assert_eq!(snap.mappings[0].readiness, Readiness::Ready);
    assert_eq!(snap.mappings[0].execution, Execution::Idle);
    assert!(snap.mappings[0].scheduling_enabled);
    assert!(snap.mappings[0].active_generation_fingerprint.is_some());

    let generation = mgr
        .get_generation(snap.mappings[0].active_generation_id.as_ref().unwrap())
        .unwrap()
        .unwrap();
    // Baseline bytes from before wizard suggestions were introduced.
    assert_eq!(
        fs::read(generation.filters_file_path).unwrap(),
        b"# Frozen FolderSync generation filters\n- .DS_Store\n- .Spotlight-V100/**\n- .TemporaryItems/**\n- .Trashes/**\n- ._*\n- .fseventsd/**\n- .~lock.*#\n- Thumbs.db\n- ~$*\n"
    );

    // Verify files propagated with exact hashes and recognizable RCLONE_TEST marker created on both sides.
    assert_eq!(tree_hashes(&fx.local_dir), tree_hashes(&fx.remote_dir));
    assert_eq!(tree_hashes(&fx.remote_dir).len(), 2);

    let local_marker = AccessMarker::parse(
        &fs::read_to_string(fx.local_dir.join(ACCESS_MARKER_FILENAME)).unwrap(),
    )
    .unwrap();
    let remote_marker = AccessMarker::parse(
        &fs::read_to_string(fx.remote_dir.join(ACCESS_MARKER_FILENAME)).unwrap(),
    )
    .unwrap();
    assert_eq!(local_marker, remote_marker);

    // Run artifacts exist under runs/<run-id>/.
    let runs = mgr.list_runs(&MappingId::new("research")).unwrap();
    assert_eq!(runs.len(), 1);
    let expected = rclone_adapter::qualify_pinned_binary().unwrap().unwrap();
    assert_eq!(runs[0].engine_version.as_deref(), Some(expected.version()));
    assert_eq!(runs[0].engine_sha256.as_deref(), Some(expected.sha256()));
    assert_eq!(
        runs[0].engine_platform.as_deref(),
        Some(expected.platform())
    );
    let argv: serde_json::Value =
        serde_json::from_slice(&fs::read(runs[0].run_dir.join("argv.json")).unwrap()).unwrap();
    assert_eq!(
        argv["engine"]["executable"],
        expected.path().to_string_lossy().as_ref()
    );
    assert!(runs[0].run_dir.join("output.ndjson").is_file());
    assert!(runs[0].run_dir.join("outcome.json").is_file());

    mgr.shutdown().unwrap();
}

#[test]
fn changing_filters_initializes_with_a_fresh_workdir_and_keeps_excluded_files() {
    if !require_pinned_rclone(
        "changing_filters_initializes_with_a_fresh_workdir_and_keeps_excluded_files",
    ) {
        return;
    }
    let fx = RealFixture::new();
    write_rel(&fx.local_dir, "notes.txt", b"included");
    write_rel(&fx.local_dir, "archive/old.txt", b"preserved");
    let manager = fx.open_manager();
    manager
        .register_local_fixture_account("local-1", "Local fixture")
        .unwrap();
    manager.add_mapping(fx.add_mapping_cmd()).unwrap();
    let id = MappingId::new("research");
    manager
        .initialize(InitializeCommand {
            mapping_id: id.clone(),
            expected_direction: None,
        })
        .unwrap();
    let original = manager.wait_until_idle(Duration::from_secs(60)).unwrap();
    let generation = manager
        .get_generation(original.mappings[0].active_generation_id.as_ref().unwrap())
        .unwrap()
        .unwrap();
    let original_listing_hashes = tree_hashes(&generation.workdir_path);
    assert!(!original_listing_hashes.is_empty());

    let selection = std::collections::BTreeSet::from(["/archive/".to_owned()]);
    assert!(
        manager
            .propose_filter_change(&id, selection.clone())
            .unwrap()
            .preflight()
            .direction
            .is_err()
    );
    let preserved = fx.temp.path().join("preserved-remote");
    fs::create_dir(&preserved).unwrap();
    for path in ["notes.txt", "archive"] {
        fs::rename(fx.remote_dir.join(path), preserved.join(path)).unwrap();
    }

    let preview = manager.propose_filter_change(&id, selection).unwrap();
    assert_eq!(preview.preflight().direction, Ok(InitPreference::Path1));
    manager.apply_filter_change(preview).unwrap();
    let migrated = manager.wait_until_idle(Duration::from_secs(60)).unwrap();
    let active = migrated.mappings[0].active_generation_id.as_ref().unwrap();
    assert_ne!(active, &generation.id);
    assert!(migrated.mappings[0].scheduling_enabled);
    assert_eq!(
        tree_hashes(&generation.workdir_path),
        original_listing_hashes
    );
    assert_eq!(
        fs::read(fx.local_dir.join("archive/old.txt")).unwrap(),
        b"preserved"
    );
    assert_eq!(
        fs::read(preserved.join("archive/old.txt")).unwrap(),
        b"preserved"
    );
    assert_eq!(
        fs::read(fx.remote_dir.join("notes.txt")).unwrap(),
        b"included"
    );
    assert!(!fx.remote_dir.join("archive/old.txt").exists());
    let runs = manager.list_runs(&id).unwrap();
    assert_eq!(runs.len(), 2);
    assert!(
        runs.iter()
            .any(|run| &run.generation_id == active && run.mode == "init_path1")
    );
}

#[test]
fn removing_custom_exclusion_uploads_local_only_directory_without_deleting_files() {
    if !require_pinned_rclone(
        "removing_custom_exclusion_uploads_local_only_directory_without_deleting_files",
    ) {
        return;
    }

    let fx = RealFixture::new();
    write_rel(&fx.local_dir, "proj/.git/HEAD", b"ref: refs/heads/main\n");
    write_rel(
        &fx.local_dir,
        "proj/.git/objects/data",
        b"local-only object",
    );
    let expected_files = tree_hashes(&fx.local_dir);
    let manager = fx.open_manager();
    manager
        .register_local_fixture_account("local-1", "Local fixture")
        .unwrap();
    let mut cmd = fx.add_mapping_cmd();
    cmd.extra_exclusions.insert(".git/".to_owned());
    manager.add_mapping(cmd).unwrap();
    let id = MappingId::new("research");
    manager
        .initialize(InitializeCommand {
            mapping_id: id.clone(),
            expected_direction: Some(InitPreference::Path1),
        })
        .unwrap();
    let original = manager.wait_until_idle(Duration::from_secs(60)).unwrap();
    let original = &original.mappings[0];
    assert_eq!(original.readiness, Readiness::Ready);
    assert_eq!(tree_hashes(&fx.local_dir), expected_files);
    assert!(tree_hashes(&fx.remote_dir).is_empty());
    let marker_path = fx.remote_dir.join(ACCESS_MARKER_FILENAME);
    let original_marker = fs::read(&marker_path).unwrap();

    let preview = manager
        .propose_filter_change(&id, Default::default())
        .unwrap();
    assert_eq!(preview.removed_exclusions(), [".git/"]);
    assert!(preview.added_exclusions().is_empty());
    assert_eq!(preview.preflight().direction, Ok(InitPreference::Path1));
    assert!(tree_hashes(&fx.remote_dir).is_empty());
    manager.apply_filter_change(preview).unwrap();

    let migrated = manager.wait_until_idle(Duration::from_secs(60)).unwrap();
    let migrated = &migrated.mappings[0];
    assert_eq!(migrated.readiness, Readiness::Ready);
    assert_eq!(migrated.last_run_outcome, Some(RunOutcome::Success));
    assert_ne!(migrated.active_generation_id, original.active_generation_id);
    assert_eq!(tree_hashes(&fx.local_dir), expected_files);
    assert_eq!(tree_hashes(&fx.remote_dir), expected_files);
    assert_eq!(fs::read(marker_path).unwrap(), original_marker);
    assert!(tree_hashes(&fx.local_recovery).is_empty());
    assert!(tree_hashes(&fx.remote_recovery).is_empty());
    manager.shutdown().unwrap();
}

#[test]
fn download_initialization_propagates_remote_files_to_empty_local() {
    if !require_pinned_rclone("download_initialization_propagates_remote_files_to_empty_local") {
        return;
    }

    let fx = RealFixture::new();
    write_rel(&fx.remote_dir, "cloud.txt", b"download-init-cloud-v1");
    write_rel(&fx.remote_dir, "deep/data.bin", b"download-init-binary-v1");

    let mgr = fx.open_manager();
    mgr.register_local_fixture_account("local-1", "Local Fixture")
        .unwrap();
    mgr.add_mapping(fx.add_mapping_cmd()).unwrap();

    let ack = mgr
        .initialize(InitializeCommand {
            mapping_id: MappingId::new("research"),
            expected_direction: None,
        })
        .unwrap();
    assert_eq!(
        ack.outcome,
        CommandOutcome::InitializationQueued {
            mapping_id: MappingId::new("research"),
            direction: InitPreference::Path2,
        }
    );

    let snap = mgr.wait_until_idle(Duration::from_secs(30)).unwrap();
    assert_eq!(snap.mappings[0].readiness, Readiness::Ready);
    assert_eq!(tree_hashes(&fx.local_dir), tree_hashes(&fx.remote_dir));
    assert_eq!(tree_hashes(&fx.local_dir).len(), 2);

    mgr.shutdown().unwrap();
}

#[test]
fn refuses_both_populated_trees_with_section9_message() {
    if !require_pinned_rclone("refuses_both_populated_trees_with_section9_message") {
        return;
    }

    let fx = RealFixture::new();
    write_rel(&fx.local_dir, "local_only.txt", b"local-data");
    write_rel(&fx.remote_dir, "remote_only.txt", b"remote-data");

    let mgr = fx.open_manager();
    mgr.register_local_fixture_account("local-1", "Local Fixture")
        .unwrap();
    mgr.add_mapping(fx.add_mapping_cmd()).unwrap();

    let err = mgr
        .initialize(InitializeCommand {
            mapping_id: MappingId::new("research"),
            expected_direction: None,
        })
        .unwrap_err();
    assert!(
        matches!(err, ManagerError::BothSidesPopulated { .. }),
        "expected BothSidesPopulated, got {err:?}"
    );
    assert!(
        err.next_step().to_lowercase().contains("empty destination")
            || err.next_step().to_lowercase().contains("consolidat"),
        "next_step should reflect §9 guidance: {}",
        err.next_step()
    );
    assert_eq!(
        mgr.snapshot().mappings[0].readiness,
        Readiness::NeedsInitialization
    );
    // Neither tree was modified or given a marker.
    assert!(!fx.local_dir.join(ACCESS_MARKER_FILENAME).exists());
    assert!(!fx.remote_dir.join(ACCESS_MARKER_FILENAME).exists());
    mgr.shutdown().unwrap();
}

#[test]
fn refuses_unrecognized_access_marker_without_overwriting() {
    let fx = RealFixture::new();
    write_rel(
        &fx.local_dir,
        ACCESS_MARKER_FILENAME,
        b"important user file",
    );

    let mgr = fx.open_manager();
    mgr.register_local_fixture_account("local-1", "Local Fixture")
        .unwrap();
    mgr.add_mapping(fx.add_mapping_cmd()).unwrap();

    let err = mgr
        .initialize(InitializeCommand {
            mapping_id: MappingId::new("research"),
            expected_direction: None,
        })
        .unwrap_err();
    assert!(
        matches!(err, ManagerError::AccessMarkerConflict { .. }),
        "expected AccessMarkerConflict, got {err:?}"
    );
    assert_eq!(
        fs::read(fx.local_dir.join(ACCESS_MARKER_FILENAME)).unwrap(),
        b"important user file"
    );
    mgr.shutdown().unwrap();
}

#[test]
fn bandwidth_limit_allows_pinned_local_bisync_to_complete() {
    if !require_pinned_rclone("bandwidth_limit_allows_pinned_local_bisync_to_complete") {
        return;
    }
    let fx = RealFixture::new();
    let initial = vec![17; 1024 * 1024];
    write_rel(&fx.local_dir, "notes.bin", &initial);
    let manager = fx.open_manager();
    manager.set_bandwidth_limit(Some(1)).unwrap();
    manager.shutdown().unwrap();

    let manager = fx.open_manager();
    assert_eq!(manager.snapshot().bandwidth_limit_mib_s, Some(1));
    manager
        .register_local_fixture_account("local-1", "Local fixture")
        .unwrap();
    manager.add_mapping(fx.add_mapping_cmd()).unwrap();
    let id = MappingId::new("research");
    manager
        .initialize(InitializeCommand {
            mapping_id: id.clone(),
            expected_direction: None,
        })
        .unwrap();
    manager.wait_until_idle(Duration::from_secs(30)).unwrap();
    assert_eq!(fs::read(fx.remote_dir.join("notes.bin")).unwrap(), initial);

    write_rel(&fx.remote_dir, "new.bin", b"downloaded");
    manager.run_now(id).unwrap();
    manager.wait_until_idle(Duration::from_secs(30)).unwrap();
    assert_eq!(
        fs::read(fx.local_dir.join("new.bin")).unwrap(),
        b"downloaded"
    );

    let runs = manager.list_runs(&MappingId::new("research")).unwrap();
    assert_eq!(runs.len(), 2);
    for run in runs {
        assert_eq!(run.outcome_kind.as_deref(), Some("success"));
        let argv: serde_json::Value =
            serde_json::from_slice(&fs::read(run.run_dir.join("argv.json")).unwrap()).unwrap();
        assert!(
            argv["argv"]
                .as_array()
                .unwrap()
                .windows(2)
                .any(|pair| pair[0] == "--bwlimit" && pair[1] == "1M")
        );
    }
    manager.shutdown().unwrap();
}

#[test]
fn run_once_propagates_edit_and_captures_recovery_backup() {
    if !require_pinned_rclone("run_once_propagates_edit_and_captures_recovery_backup") {
        return;
    }

    let fx = RealFixture::new();
    let v1 = b"original-doc-v1";
    write_rel(&fx.local_dir, "doc.txt", v1);

    let mgr = fx.open_manager();
    mgr.register_local_fixture_account("local-1", "Local Fixture")
        .unwrap();
    mgr.add_mapping(fx.add_mapping_cmd()).unwrap();
    mgr.initialize(InitializeCommand {
        mapping_id: MappingId::new("research"),
        expected_direction: None,
    })
    .unwrap();
    mgr.wait_until_idle(Duration::from_secs(30)).unwrap();

    // Advance mtime past filesystem granularity and edit locally.
    thread::sleep(Duration::from_millis(1100));
    let v2 = b"updated-doc-v2-with-more-content";
    write_rel(&fx.local_dir, "doc.txt", v2);

    mgr.run_now("research").unwrap();
    let snap = mgr.wait_until_idle(Duration::from_secs(30)).unwrap();
    assert_eq!(snap.mappings[0].readiness, Readiness::Ready);
    assert_eq!(fs::read(fx.remote_dir.join("doc.txt")).unwrap(), v2);

    // Verify backup_dir2 captured the overwritten v1 file and was recorded on the run row.
    let runs = mgr.list_runs(&MappingId::new("research")).unwrap();
    let latest = &runs[0];
    let backup2_doc = PathBuf::from(&latest.backup_dir2).join("doc.txt");
    assert!(
        backup2_doc.is_file(),
        "backup_dir2 must preserve overwritten copy"
    );
    assert_eq!(fs::read(&backup2_doc).unwrap(), v1);

    mgr.shutdown().unwrap();
}

#[test]
fn deletion_guard_abort_is_recorded_as_recovery_hold_surviving_restart() {
    if !require_pinned_rclone("deletion_guard_abort_is_recorded_as_recovery_hold_surviving_restart")
    {
        return;
    }

    let fx = RealFixture::new();
    for i in 0..10 {
        write_rel(
            &fx.local_dir,
            &format!("item_{i:02}.txt"),
            format!("protected-item-{i:02}").as_bytes(),
        );
    }

    {
        let mgr = fx.open_manager();
        mgr.register_local_fixture_account("local-1", "Local Fixture")
            .unwrap();
        mgr.add_mapping(fx.add_mapping_cmd()).unwrap();
        mgr.initialize(InitializeCommand {
            mapping_id: MappingId::new("research"),
            expected_direction: None,
        })
        .unwrap();
        mgr.wait_until_idle(Duration::from_secs(30)).unwrap();

        // Delete 4 of 10 files (40% > 10% deletion guard).
        for i in 0..4 {
            fs::remove_file(fx.local_dir.join(format!("item_{i:02}.txt"))).unwrap();
        }

        mgr.run_now("research").unwrap();
        let snap = mgr.wait_until_idle(Duration::from_secs(30)).unwrap();
        assert_eq!(snap.mappings[0].readiness, Readiness::RecoveryRequired);
        assert_eq!(snap.mappings[0].counters.open_recovery_cases, 1);

        // Remote still has all 10 files untouched.
        assert_eq!(tree_hashes(&fx.remote_dir).len(), 10);
        mgr.shutdown().unwrap();
    }

    // Restart and confirm the recovery hold persists.
    {
        let mgr = fx.open_manager();
        assert_eq!(
            mgr.snapshot().mappings[0].readiness,
            Readiness::RecoveryRequired
        );
        let report = mgr.inspect_recovery("research").unwrap();
        assert_eq!(report.open_cases.len(), 1);
        assert_eq!(
            report.open_cases[0].case.reason_kind,
            "deletion_guard_aborted"
        );
        mgr.shutdown().unwrap();
    }
}

#[test]
fn sanitizing_an_already_synced_name_preserves_the_deletion_guard() {
    if !require_pinned_rclone("sanitizing_an_already_synced_name_preserves_the_deletion_guard") {
        return;
    }

    let id = MappingId::new("research");
    let old = "Meeting 10:30.txt";
    let new = "Meeting 10-30.txt";
    for percent in [10, 5] {
        let fx = RealFixture::new();
        for i in 0..11 {
            write_rel(&fx.local_dir, &format!("item-{i:02}.txt"), b"keep me");
        }
        let mut config = ManagerConfig::with_state_dir(&fx.state_dir);
        config.launcher = Arc::new(RealBisyncLauncher::with_process_runner(
            None,
            Arc::new(SeedLegacyName(fx.local_dir.clone())),
        ));
        let mgr = SyncManager::open(config).unwrap();
        mgr.register_local_fixture_account("local-1", "Local Fixture")
            .unwrap();
        let mut mapping = fx.add_mapping_cmd();
        mapping.max_delete_percent = percent;
        mgr.add_mapping(mapping).unwrap();
        mgr.initialize(InitializeCommand {
            mapping_id: id.clone(),
            expected_direction: Some(InitPreference::Path1),
        })
        .unwrap();
        let initialized = mgr.wait_until_idle(Duration::from_secs(30)).unwrap();
        assert_eq!(initialized.mappings[0].readiness, Readiness::Ready);
        let before = tree_hashes(&fx.remote_dir);
        assert_eq!(before, tree_hashes(&fx.local_dir));
        assert_eq!(before.len(), 12);
        assert_eq!(before[old], sha256_bytes(b"meeting notes"));

        mgr.run_now(id.clone()).unwrap();
        let checked = mgr.wait_until_idle(Duration::from_secs(30)).unwrap();
        let mut renamed = before.clone();
        let hash = renamed.remove(old).unwrap();
        assert!(renamed.insert(new.to_owned(), hash).is_none());
        assert_eq!(tree_hashes(&fx.local_dir), renamed);

        // One deletion out of 12 files (13 with the marker) is inside the
        // 10% limit, but exceeds 5%. No other file should change.
        if percent == 10 {
            assert_eq!(checked.mappings[0].readiness, Readiness::Ready);
            assert_eq!(tree_hashes(&fx.remote_dir), renamed);
            let run = mgr.list_runs(&id).unwrap().remove(0);
            assert_eq!(
                fs::read(Path::new(&run.backup_dir2).join(old)).unwrap(),
                b"meeting notes"
            );
        } else {
            assert_eq!(checked.mappings[0].readiness, Readiness::RecoveryRequired);
            assert_eq!(tree_hashes(&fx.remote_dir), before);
            let recovery = mgr.inspect_recovery(id.clone()).unwrap();
            assert_eq!(
                recovery.open_cases[0].case.reason_kind,
                "deletion_guard_aborted"
            );
        }
        mgr.shutdown().unwrap();
    }
}

#[derive(Clone, Copy, Debug)]
enum NormalStopPoint {
    Listing,
    Transfer,
    ForceAfterTransfer,
}

#[derive(Default)]
struct StopLockProbe {
    expected: Mutex<Option<(u32, PathBuf)>>,
    dead_while_locked: Mutex<bool>,
}

impl ProcessInspector for StopLockProbe {
    fn inspect(&self, pid: u32) -> ProcessProbeResult {
        let result = OsProcessInspector.inspect(pid);
        if let Some((expected_pid, lock)) = &*self.expected.lock().unwrap()
            && pid == *expected_pid
            && matches!(result, ProcessProbeResult::NotFound)
            && lock.is_file()
        {
            *self.dead_while_locked.lock().unwrap() = true;
        }
        result
    }

    fn find_processes_referencing_workdir(&self, workdir: &Path) -> Option<Vec<u32>> {
        OsProcessInspector.find_processes_referencing_workdir(workdir)
    }
}

fn verify_normal_stop_and_resume(point: NormalStopPoint) {
    const TIMEOUT: Duration = Duration::from_secs(30);
    let id = MappingId::new("research");
    let fx = RealFixture::new();
    write_rel(&fx.local_dir, "baseline.txt", b"unchanged baseline");
    if matches!(point, NormalStopPoint::ForceAfterTransfer) {
        // Give the engine time to update listings after it publishes the one
        // complete transfer. This stop boundary has no active scratch copy.
        for i in 0..8192 {
            write_rel(
                &fx.local_dir,
                &format!("previous/file-{i:04}.txt"),
                format!("existing file {i}").as_bytes(),
            );
        }
    }
    let mut config = ManagerConfig::with_state_dir(&fx.state_dir);
    config.launcher = Arc::new(RealBisyncLauncher::with_process_runner(
        None,
        Arc::new(SlowNormalSync),
    ));
    let inspector = Arc::new(StopLockProbe::default());
    config.process_inspector = inspector.clone();
    let mgr = SyncManager::open(config).unwrap();
    mgr.register_local_fixture_account("local-1", "Local Fixture")
        .unwrap();
    mgr.add_mapping(fx.add_mapping_cmd()).unwrap();
    mgr.initialize(InitializeCommand {
        mapping_id: id.clone(),
        expected_direction: None,
    })
    .unwrap();
    let initialized = mgr.wait_until_idle(TIMEOUT).unwrap();
    assert_eq!(initialized.mappings[0].readiness, Readiness::Ready);
    let baseline = tree_hashes(&fx.remote_dir);

    match point {
        NormalStopPoint::Listing => {
            // Give the sync a substantial local listing to enumerate with one checker.
            for i in 0..4096 {
                write_rel(
                    &fx.local_dir,
                    &format!("batch/dir-{i:04}/note.txt"),
                    format!("distinct listing fixture {i}").as_bytes(),
                );
            }
        }
        NormalStopPoint::Transfer => {
            for i in 0..6 {
                write_rel(
                    &fx.local_dir,
                    &format!("blob-{i}.bin"),
                    &vec![i; 512 * 1024],
                );
            }
        }
        NormalStopPoint::ForceAfterTransfer => {
            write_rel(&fx.local_dir, "blob.bin", &vec![42; 512 * 1024]);
        }
    }
    let mut truth = tree_hashes(&fx.local_dir);
    let events = mgr.subscribe_events(1024);
    mgr.run_now(id.clone()).unwrap();

    let start = Instant::now();
    let phase = match point {
        NormalStopPoint::Listing => "Building Path1 and Path2 listings",
        NormalStopPoint::Transfer | NormalStopPoint::ForceAfterTransfer => "Copied (new)",
    };
    loop {
        let event = events
            .recv_timeout(TIMEOUT.saturating_sub(start.elapsed()))
            .unwrap();
        match event {
            ManagerEvent::RunOutputLine { line, .. } if line.contains(phase) => break,
            ManagerEvent::RunFinished { .. } => panic!("normal run finished before {phase}"),
            _ => {}
        }
    }

    let run = mgr.list_runs(&id).unwrap().remove(0);
    let pid = run.child_pid.expect("normal run must record its child PID");
    let start_time = run
        .child_start_time
        .expect("normal run must record child start time");
    let lock = fs::read_dir(&run.workdir_path)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "lck"))
        .expect("bisync lock must exist while its child is active");
    assert!(matches!(OsProcessInspector.inspect(pid),
        ProcessProbeResult::Live(ref child) if child.start_time == Some(start_time)
    ));
    if matches!(point, NormalStopPoint::ForceAfterTransfer) {
        assert!(
            fx.remote_dir.join("blob.bin").is_file(),
            "the only transfer must be fully published before forcing exit"
        );
        let owner: serde_json::Value = serde_json::from_slice(&fs::read(&lock).unwrap()).unwrap();
        assert_eq!(owner["PID"], pid.to_string());
        assert_eq!(owner["Session"], lock.with_extension("").to_str().unwrap());
        *inspector.expected.lock().unwrap() = Some((pid, lock.clone()));
        mgr.force_stop(id.clone()).unwrap();
    } else {
        mgr.stop_run(id.clone()).unwrap();
    }

    let stopped = mgr.wait_until_idle(TIMEOUT).unwrap();
    assert!(matches!(
        OsProcessInspector.inspect(pid),
        ProcessProbeResult::NotFound
    ));
    let run = mgr.list_runs(&id).unwrap().remove(0);
    assert_eq!(run.mode, "normal");
    let log = fs::read_to_string(&run.log_path).unwrap();
    let stopped_remote = tree_hashes(&fx.remote_dir);
    match point {
        NormalStopPoint::Listing => {
            assert!(
                log.contains("Graceful shutdown completed successfully"),
                "{log}"
            );
            assert!(!log.contains("Applying changes"), "{log}");
            assert_eq!(stopped_remote, baseline);
        }
        NormalStopPoint::Transfer => {
            // Partial cleanup can race the active copy. In that case either
            // bisync's fatal exit or the SIGINT handler can exit first.
            let partial_removed = log.contains("Bisync aborted. Must run --resync to recover.")
                && log.lines().any(|line| {
                    line.contains("Failed to copy:")
                        && line.contains(".partial")
                        && line.contains("no such file or directory")
                });
            assert!(
                run.exit_code == Some(130)
                    || (run.exit_code == Some(8)
                        && log.contains("Graceful shutdown completed successfully"))
                    || (run.exit_code == Some(7) && partial_removed),
                "unexpected transfer stop exit: {:?}, signal {:?}\n{log}",
                run.exit_code,
                run.exit_signal
            );
            assert!(
                log.contains("Signal received: interrupt")
                    && log.contains("Attempting to gracefully shutdown"),
                "{log}"
            );
            assert!(baseline.len() < stopped_remote.len() && stopped_remote.len() < truth.len());
        }
        NormalStopPoint::ForceAfterTransfer => {
            assert_eq!(run.exit_signal, Some(2), "{log}");
            assert!(
                !log.contains("Graceful shutdown completed successfully"),
                "{log}"
            );
            assert_eq!(stopped_remote, truth);
            // New changes must still reconcile after restarting from the
            // interrupted listing update.
            let bytes = b"added on the remote side while stopped";
            write_rel(&fx.remote_dir, "remote-note.txt", bytes);
            truth.insert("remote-note.txt".into(), sha256_bytes(bytes));
        }
    }
    assert_eq!(run.outcome_kind.as_deref(), Some("stopped"));
    assert_eq!(stopped.mappings[0].readiness, Readiness::Ready);
    assert_eq!(stopped.mappings[0].execution, Execution::Idle);
    assert_eq!(stopped.mappings[0].counters.open_recovery_cases, 0);
    assert!(!lock.exists(), "stop left a stale lock at {lock:?}");
    if matches!(point, NormalStopPoint::ForceAfterTransfer) {
        assert!(*inspector.dead_while_locked.lock().unwrap());
    }

    mgr.shutdown().unwrap();

    let mgr = fx.open_manager();
    let snapshot = mgr.snapshot();
    assert_eq!(snapshot.mappings[0].readiness, Readiness::Ready);
    assert_eq!(snapshot.mappings[0].last_run_id.as_ref(), Some(&run.id));
    assert_eq!(snapshot.mappings[0].counters.open_recovery_cases, 0);
    mgr.run_now(id.clone()).unwrap();
    let finished = mgr.wait_until_idle(TIMEOUT).unwrap();
    let resumed = mgr.list_runs(&id).unwrap().remove(0);
    let retry_log = fs::read_to_string(&resumed.log_path).unwrap();
    let recovered_transfer = matches!(point, NormalStopPoint::Transfer)
        && (log.contains("Bisync aborted. Must run --resync to recover.")
            || retry_log.contains("Reverting to prior backup as --recover is set."));
    if recovered_transfer {
        assert!(
            retry_log.contains("Backup listing is valid."),
            "continuation did not validate the backup listings\n\
             resumed run: {resumed:#?}\ncontinuation log:\n{retry_log}\nstopped run log:\n{log}"
        );
        eprintln!(
            "Validated the backup listings after exit {:?}",
            run.exit_code
        );
    }
    match finished.mappings[0].last_run_outcome {
        Some(RunOutcome::Success) => {}
        Some(RunOutcome::SuccessWithConflicts)
            if recovered_transfer || matches!(point, NormalStopPoint::ForceAfterTransfer) =>
        {
            // From the prior baseline, each published copy is new on both
            // sides. Bisync logs a conflict before checking byte equality.
            let published: Vec<_> = stopped_remote
                .keys()
                .filter(|path| !baseline.contains_key(*path))
                .cloned()
                .collect();
            let mut conflicts = resumed.conflict_paths.clone();
            conflicts.sort();
            assert_eq!(conflicts, published, "{retry_log}");
            for path in conflicts {
                assert_eq!(stopped_remote[&path], truth[&path]);
                assert!(
                    retry_log.contains(&format!("Files are equal! Skipping: {path}")),
                    "{retry_log}"
                );
            }
        }
        outcome => {
            let workdir = fs::read_dir(&resumed.workdir_path).and_then(|entries| {
                let mut names = entries
                    .map(|entry| entry.map(|entry| entry.file_name()))
                    .collect::<Result<Vec<_>, _>>()?;
                names.sort();
                Ok(names)
            });
            panic!(
                "normal continuation was unsuccessful: {outcome:?}\n\
                 resumed run: {resumed:#?}\nworkdir: {workdir:?}\n\
                 continuation log:\n{retry_log}\nstopped run: {run:#?}\nstopped run log:\n{log}"
            );
        }
    }
    assert_eq!(resumed.mode, "normal");
    let argv: serde_json::Value =
        serde_json::from_slice(&fs::read(resumed.run_dir.join("argv.json")).unwrap()).unwrap();
    assert!(
        argv["argv"]
            .as_array()
            .unwrap()
            .iter()
            .any(|arg| arg == "--recover")
    );
    assert_eq!(tree_hashes(&fx.local_dir), truth);
    assert_eq!(tree_hashes(&fx.remote_dir), truth);
    mgr.shutdown().unwrap();
}

#[test]
fn normal_stop_during_listing_resumes_to_truth() {
    if require_pinned_rclone("normal stop during listing") {
        verify_normal_stop_and_resume(NormalStopPoint::Listing);
    }
}

#[test]
fn normal_stop_during_transfer_resumes_to_truth() {
    if require_pinned_rclone("normal stop during transfer") {
        verify_normal_stop_and_resume(NormalStopPoint::Transfer);
    }
}

#[test]
fn normal_stop_forced_after_transfer_clears_lock_and_resumes_to_truth() {
    if require_pinned_rclone("force stop at the transfer boundary") {
        verify_normal_stop_and_resume(NormalStopPoint::ForceAfterTransfer);
    }
}

#[test]
fn narrowing_populated_mapping_catches_up_and_keeps_excluded_local_fixture_files() {
    if !require_pinned_rclone("narrowing_populated_mapping") {
        return;
    }
    let fx = RealFixture::new();
    write_rel(&fx.local_dir, "proj/build/x.o", b"original object");
    write_rel(&fx.local_dir, "proj/node_modules/m.js", b"original module");
    write_rel(&fx.local_dir, "proj/src/a.txt", b"original source");
    let mgr = fx.open_manager();
    mgr.register_local_fixture_account("local-1", "Local fixture")
        .unwrap();
    let mut cmd = fx.add_mapping_cmd();
    cmd.extra_exclusions.insert("archive/**".to_owned());
    mgr.add_mapping(cmd).unwrap();
    let id = MappingId::new("research");
    mgr.initialize(InitializeCommand {
        mapping_id: id.clone(),
        expected_direction: None,
    })
    .unwrap();
    let before = mgr.wait_until_idle(Duration::from_secs(60)).unwrap();
    mgr.set_scheduling_paused(true).unwrap();
    let old_id = before.mappings[0].active_generation_id.as_ref().unwrap();
    let old_generation = mgr.get_generation(old_id).unwrap().unwrap();
    let old_filters = fs::read(&old_generation.filters_file_path).unwrap();

    let mixed = mgr
        .propose_filter_change(&id, ["build/**".to_owned()].into())
        .unwrap();
    assert!(
        mgr.apply_filter_change(mixed)
            .unwrap_err()
            .cause()
            .contains("already contain data")
    );

    let included = "proj/src/notes\nnew.txt";
    let renamed = "proj/src/notes-new.txt";
    let newly_excluded = "proj/build/new:object.o";
    write_rel(&fx.local_dir, included, b"new source notes");
    write_rel(&fx.local_dir, newly_excluded, b"new build object");
    let before_preview = tree_hashes(&fx.local_dir);
    let preview = mgr
        .propose_filter_change(
            &id,
            ["archive/**", "build/**", "node_modules/**"]
                .map(str::to_owned)
                .into(),
        )
        .unwrap();
    let previewed = &preview
        .preflight()
        .local_inventory
        .as_ref()
        .unwrap()
        .name_renames;
    assert_eq!(previewed.len(), 1);
    assert_eq!(previewed[0].from, included);
    assert_eq!(previewed[0].to, renamed);
    assert_eq!(
        previewed[0].label(),
        "proj/src/notes\\nnew.txt → proj/src/notes-new.txt"
    );
    assert_eq!(tree_hashes(&fx.local_dir), before_preview);
    assert!(mgr.name_rename_history(&id).unwrap().is_empty());
    write_rel(&fx.local_dir, "proj/src/a.txt", b"pending source edit");
    mgr.apply_filter_change(preview).unwrap();
    let after = mgr.wait_until_idle(Duration::from_secs(60)).unwrap();
    let mapping = &after.mappings[0];
    assert_eq!(mapping.readiness, Readiness::Ready);
    assert_ne!(mapping.active_generation_id.as_ref(), Some(old_id));
    assert!(mapping.scheduling_enabled);
    assert_eq!(tree_hashes(&fx.local_dir), tree_hashes(&fx.remote_dir));
    assert!(!fx.local_dir.join(included).exists());
    assert_eq!(
        fs::read(fx.local_dir.join(renamed)).unwrap(),
        b"new source notes"
    );
    assert_eq!(
        fs::read(fx.local_dir.join(newly_excluded)).unwrap(),
        b"new build object"
    );
    assert!(!fx.local_dir.join("proj/build/new-object.o").exists());
    let history = mgr.name_rename_history(&id).unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].renamed.len(), 1);
    assert_eq!(history[0].renamed[0].from, included);
    assert!(
        history[0]
            .summary()
            .contains("proj/src/notes\\nnew.txt → proj/src/notes-new.txt")
    );
    assert!(!history[0].summary().contains('\n'));
    assert_eq!(
        fs::read(fx.remote_dir.join("proj/src/a.txt")).unwrap(),
        b"pending source edit"
    );
    assert_eq!(
        fs::read(&old_generation.filters_file_path).unwrap(),
        old_filters
    );
    assert!(
        tree_hashes(&fx.remote_recovery)
            .keys()
            .all(|path| path.ends_with("/proj/src/a.txt"))
    );

    write_rel(&fx.local_dir, "proj/build/x.o", b"local-only build change");
    write_rel(&fx.local_dir, "proj/src/a.txt", b"included source change");
    mgr.run_now(id.clone()).unwrap();
    mgr.wait_until_idle(Duration::from_secs(60)).unwrap();
    assert_eq!(
        fs::read(fx.remote_dir.join("proj/build/x.o")).unwrap(),
        b"original object"
    );
    assert_eq!(
        fs::read(fx.remote_dir.join("proj/src/a.txt")).unwrap(),
        b"included source change"
    );
    fs::remove_file(fx.remote_dir.join("proj/build/x.o")).unwrap();
    mgr.run_now(id).unwrap();
    mgr.wait_until_idle(Duration::from_secs(60)).unwrap();
    assert_eq!(
        fs::read(fx.local_dir.join("proj/build/x.o")).unwrap(),
        b"local-only build change"
    );
    mgr.shutdown().unwrap();
}

fn fake_narrowing_fixture() -> (
    RealFixture,
    SyncManager,
    std::sync::Arc<sync_manager::FakeBisyncLauncher>,
) {
    let fixture = RealFixture::new();
    write_rel(&fixture.local_dir, "proj/build/x.o", b"built");
    write_rel(&fixture.local_dir, "proj/src/a.txt", b"source");
    let launcher = std::sync::Arc::new(sync_manager::FakeBisyncLauncher::new());
    let mut config = ManagerConfig::with_state_dir(&fixture.state_dir);
    config.launcher = launcher.clone();
    let manager = SyncManager::open(config).unwrap();
    manager
        .register_local_fixture_account("local-1", "Local fixture")
        .unwrap();
    manager.add_mapping(fixture.add_mapping_cmd()).unwrap();
    launcher.push_script(Default::default());
    manager
        .initialize(InitializeCommand {
            mapping_id: MappingId::new("research"),
            expected_direction: None,
        })
        .unwrap();
    manager.wait_until_idle(Duration::from_secs(15)).unwrap();
    write_rel(&fixture.remote_dir, "proj/build/x.o", b"built");
    write_rel(&fixture.remote_dir, "proj/src/a.txt", b"source");
    (fixture, manager, launcher)
}

#[test]
fn catch_up_retryable_failure_keeps_the_active_generation_and_scheduling() {
    use rclone_adapter::{ExitStatusInfo, OutputLine, StreamKind};
    use sync_manager::FakeLaunchScript;

    let (_fixture, manager, launcher) = fake_narrowing_fixture();
    let id = MappingId::new("research");
    let original = manager.snapshot();
    launcher.push_script(FakeLaunchScript {
        exit_status: ExitStatusInfo {
            code: Some(5),
            signal: None,
        },
        lines: vec![OutputLine {
            stream: StreamKind::Stderr,
            text: "temporary network error".to_owned(),
            truncated: false,
        }],
        ..Default::default()
    });
    manager
        .apply_filter_change(
            manager
                .propose_filter_change(&id, ["build/**".to_owned()].into())
                .unwrap(),
        )
        .unwrap();
    let snapshot = manager.wait_until_idle(Duration::from_secs(15)).unwrap();
    let mapping = &snapshot.mappings[0];
    assert_eq!(mapping.readiness, Readiness::Ready);
    assert_eq!(
        mapping.active_generation_id,
        original.mappings[0].active_generation_id
    );
    assert_eq!(mapping.exclusions, original.mappings[0].exclusions);
    assert_eq!(
        mapping.scheduling_enabled,
        original.mappings[0].scheduling_enabled
    );
    assert_eq!(mapping.last_run_outcome, Some(RunOutcome::RetryableFailure));
    assert!(
        mapping
            .last_run_summary
            .as_deref()
            .unwrap()
            .contains("Catch-up sync stopped")
    );
    assert_eq!(launcher.launched_plans().len(), 2);
}

#[test]
fn stop_during_catch_up_or_rebaseline_keeps_the_old_generation() {
    use std::sync::{Arc, mpsc};
    use sync_manager::{FakeLaunchScript, FilterMigrationPhase};

    if !require_pinned_rclone("stop_during_catch_up_or_rebaseline") {
        return;
    }
    for phase in [
        FilterMigrationPhase::CatchUp,
        FilterMigrationPhase::Rebaseline,
    ] {
        let (fixture, manager, launcher) = fake_narrowing_fixture();
        let id = MappingId::new("research");
        let original = manager.snapshot();
        let generation = manager
            .get_generation(original.mappings[0].active_generation_id.as_ref().unwrap())
            .unwrap()
            .unwrap();
        let filters = fs::read(&generation.filters_file_path).unwrap();
        if phase == FilterMigrationPhase::Rebaseline {
            launcher.push_script(Default::default());
        }
        let (entered, receiver) = mpsc::channel();
        launcher.push_script(FakeLaunchScript {
            wait_for_stop: true,
            on_wait: Some(Arc::new(move || {
                entered.send(()).unwrap();
            })),
            ..Default::default()
        });
        let preview = manager
            .propose_filter_change(&id, ["build/**".to_owned()].into())
            .unwrap();
        manager.apply_filter_change(preview).unwrap();
        receiver.recv_timeout(Duration::from_secs(30)).unwrap();
        assert_eq!(
            manager.snapshot().mappings[0].filter_migration_phase,
            Some(phase)
        );
        manager.stop_run(id).unwrap();
        let after = manager.wait_until_idle(Duration::from_secs(30)).unwrap();
        let mapping = &after.mappings[0];
        assert_eq!(
            mapping.active_generation_id,
            original.mappings[0].active_generation_id
        );
        assert_eq!(mapping.exclusions, original.mappings[0].exclusions);
        assert_eq!(
            mapping.scheduling_enabled,
            original.mappings[0].scheduling_enabled
        );
        assert_eq!(mapping.last_run_outcome, Some(RunOutcome::Stopped));
        assert_eq!(fs::read(&generation.filters_file_path).unwrap(), filters);
        assert_eq!(
            tree_hashes(&fixture.local_dir),
            tree_hashes(&fixture.remote_dir)
        );
        assert_eq!(launcher.stop_calls(), 1);
    }
}
