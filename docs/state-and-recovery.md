# State and recovery

The app owns private local mapping, configuration generation, run, and recovery
records on the internal system disk. Each mapping generation keeps its own
opaque rclone bisync work directory and frozen filter file. Preserve that work
directory after an interrupted run and keep recovery copies separate from live
sync trees.

After a crash or disconnect, revalidate endpoints and volume identity before
continuing. An app-requested stop can continue on schedule once the child
has exited and state checks pass. A failed continuation, damaged state
without a safe continuation path, or a deletion-guard abort requires review.
Identity changes must be resolved before another run. A new initialization or
resync requires a deliberate decision.

## Replacing FolderSync while it’s running

If you replace the running app, FolderSync blocks new syncs across all
mappings when it detects the change at a sync check. The banner says
**FolderSync was updated. Restart FolderSync to finish the update.**
Choose **Restart FolderSync** to use the normal Quit process and reopen
the app in Applications. The blocked sync never started. No recovery is
needed for that attempt.

On launch, FolderSync also checks for an older version’s mistaken recovery
hold. It clears the hold only when the last run explicitly refused to
launch the helper, no child or sync activity was recorded, the sync work
folder is intact and unchanged, and no other recovery case is open.
**Activity** notes that sync did not start. Other holds stay in place.

## Implemented state dimensions (`sync-core`)

`sync_core::state::MappingState` models readiness, execution, and user intent
as three separate dimensions:

| Dimension | Implemented states |
| --- | --- |
| `Readiness` | `Unconfigured`, `NeedsInitialization`, `Ready`, `VolumeUnavailable`, `AuthenticationRequired`, `EndpointChanged`, `RecoveryRequired` |
| `Execution` | `Idle`, `Queued`, `Running`, `Stopping`, `Interrupted` |
| `Intent` | `Enabled`, `Paused` |

## User actions

| Action | Implemented transition |
| --- | --- |
| `CloseWindow` | No mapping state change; manager continues running. |
| `Pause` | Sets `Intent::Paused`, cancels a `Queued` run to `Idle`, and moves a `Running` run to `Stopping` with a graceful stop request. |
| `Resume` | Sets `Intent::Enabled` and requests an automatic check when the mapping is eligible. |
| `RunNow` | Transitions `Idle` to `Queued` (`ScheduleRun`) only when `Ready` and `Enabled`. |
| `StopRun` | Moves `Running` to `Stopping` (`RequestGracefulStop`) or `Queued` to `Idle`. |
| `ForceStop` | Requests immediate child termination (`ForceTerminateChild`) and waits for confirmed exit before another run can start. |
| `QuitRequested` | Stops scheduling (`StopScheduling`); moves `Running` to `Stopping` (`StopSchedulingAndRequestGracefulStop`) and drops `Queued` back to `Idle` without altering `Intent`. |

## Observed outcomes and recovery invariants

| Outcome (`RunOutcome`) | Implemented transition |
| --- | --- |
| `Success`, `SuccessWithConflicts`, `RetryableFailure`, `Stopped` | Returns to `Execution::Idle` and preserves current `Readiness` and `Intent`. |
| `EngineCheckFailed` | Returns to `Idle` without changing readiness or intent. New runs wait for an app restart. |
| `AuthenticationFailure` | `Execution::Idle`; activates the `AuthenticationRequired` hold while preserving other unresolved holds. |
| `VolumeMismatch` | `Execution::Idle`; activates only the `VolumeUnavailable` hold (reconnecting the verified known volume clears it without extra endpoint approval). |
| `EndpointMismatch` | `Execution::Idle`; always activates the `EndpointChanged` hold (even while `VolumeUnavailable` is active); only `EndpointValidated` clears it. |
| `InvalidConfiguration`, `CriticalFailure`, `UnknownFailure`, `CorruptState` | `Execution::Idle`; latches `Readiness::RecoveryRequired`. |
| `Interrupted` | `Execution::Interrupted`; latches `Readiness::RecoveryRequired`. |

Key enforced invariants:

- Unresolved readiness gates (`NeedsInitialization`, `AuthenticationRequired`, `EndpointChanged`, `VolumeUnavailable`, `RecoveryRequired`) remain active independently until each gate's own check passes.
- Reconnecting a volume (`ObservedEvent::VolumeAvailable`) never clears `Intent::Paused`.
- No transition clears `Intent::Paused` except `UserAction::Resume`.
- Once `Readiness::RecoveryRequired` is set, no user action or other event clears it except `ObservedEvent::RecoveryCompleted`.
- `status_text` reports explicit household status (`"Waiting for <volume>"`, `"Scanning <name>"`, `"Last completed at HH:MM"`, `"Completed with conflicts"`, `"Recovery required"`) and never claims `"Everything is up to date"`.

## Stopping and continuing a sync

**Stop** requests a graceful exit. **Force stop** terminates the child when
waiting for that exit is impractical. A run stopped by FolderSync records
`stopped` after the child exits. Stop preserves the mapping's enabled or paused
intent. **Pause** requests the same graceful stop and holds that mapping
until **Resume**. Mapping Detail shows **Stopped — will continue at**
followed by the next scheduled time when one is available. For a stopped
regular sync, choosing **Resume** or reconnecting the expected disk can bring
that check forward after the short cooldown. **Sync now** can start an
eligible regular sync immediately.

After a stop, the manager can remove a stale bisync lock only after confirming
that it belonged to the exact child and that the child has exited. It preserves
a copy of the lock. Regular syncs use `--resilient --recover` on the next run
after the usual endpoint and volume checks. FolderSync opens a recovery case if
the run fails in a way that needs review or there is no safe way to resume from
the preserved work directory.

In rclone 1.76.0, bisync compares fresh listings against the last usable
baseline. If neither backup listing exists before a regular sync, FolderSync
copies both valid current listings into rclone's backup filenames. This gives
rclone a baseline even if a Stop interrupts transfers before its first backup.
If a current listing is missing after an interrupted run, `--recover`
validates and restores both `.lst-old` files when available. This fallback
is triggered by missing listings, so corrupt current listings can still
prevent continuation. The new scan writes fresh `.lst-new` staging files.
An abrupt stop can leave a lock that bisync rejects on the next run.
If rclone is forced to exit while writing a file, it can also leave a
temporary `.partial` file in the destination. The normal continuation can
see that file as a new file and copy it to the other folder. This is a
limitation of forced stops during an unfinished write.
[Bisync recovery](https://github.com/rclone/rclone/blob/e982ff36668f5130d94b4f70409babb3d964df42/cmd/bisync/operations.go#L295-L345),
[listing generation](https://github.com/rclone/rclone/blob/e982ff36668f5130d94b4f70409babb3d964df42/cmd/bisync/march.go#L26-L71),
[lock handling](https://github.com/rclone/rclone/blob/e982ff36668f5130d94b4f70409babb3d964df42/cmd/bisync/lockfile.go#L27-L61),
[temporary transfer cleanup](https://github.com/rclone/rclone/blob/e982ff36668f5130d94b4f70409babb3d964df42/fs/operations/copy.go#L244-L251).

A stopped first sync uses the existing resume path at the next scheduled
time. It revalidates the original setup and checks files already copied
before continuing. For large folders, checking what is already in Google
Drive can take several minutes. If a check times out, FolderSync waits and
tries again automatically. Manual pause and other readiness holds still apply.

On startup, FolderSync closes a first-sync recovery case if the only problem
was a timeout before transfers started. Any later attempts must have stopped
at the same check with the same timeout. FolderSync keeps the run history,
records why it closed the case, and repeats the checks before resuming.
**Run details** shows retry guidance for the affected runs.

First sync also continues after a retryable engine failure. Transient failures
use the usual backoff. A Google Drive daily upload-limit response pauses the
run until 24 hours after the first observed limit in that upload window.
**Continue now** can start the same verified continuation sooner. The mapping
keeps its original generation, filters, and direction. The manager checks
the volume, folder identities, ownership of the previous job, and the partial
destination before launching another transfer. It enables regular scheduling
only after successful verification. The upload limit alone opens no recovery
case.

On startup, FolderSync closes legacy graceful-interruption cases for regular
syncs when the current listings pass validation and no bisync lock remains.
It records the note `Closed automatically: graceful stop, work folder healthy`.

For an unfinished first sync with a single open incomplete-diagnosis case,
FolderSync checks the original run's saved output on open. If it identifies
the daily upload limit and the run still belongs to the same first-sync
generation, it records the corrected diagnosis and closes that case. The
original log and case history are preserved. The mapping then uses the
checked continuation path. Cases without enough saved evidence remain in
Recovery for review.

### Network loss, sign-in failures, and duplicate Drive paths

For first sync and regular sync, FolderSync watches the engine's live output
for a connection failure or rejected credentials. It asks the engine to stop
immediately and escalates after 45 seconds if it has not exited. **Network
lost** uses the existing retry backoff when the mapping has safe recovery
state. **Sign-in failed** holds the mapping pending reconnect. A regular sync
without a usable saved listing pair opens a recovery case.

Drive allows different objects to have the same name under one parent. A
connection drop during a first upload can leave two same-name folders if
Drive accepted a folder creation request and its reply was lost before the
request was retried. A first-sync check reports the affected relative path,
count, and whether the duplicates are folders or files. It shows up to five
paths and counts any additional findings. It stops before continuing an
ambiguous transfer. First upload uses one attempt per low-level Drive request
to reduce the chance of a repeated create.

Choose **Open cloud folder** under **Locations** in **Mapping Detail**. If
the button is unavailable, open Google Drive in a browser and go to the
**Cloud folder** path shown there. Follow the parent path reported by
FolderSync and review every copy. Consolidate folder contents while giving
same-name files distinct names, and move any redundant empty folders out of
the mapped tree. Resolve duplicate files by
renaming or moving copies after reviewing their contents. For an upload,
keep the Drive files that match the Mac source at their original paths and
preserve any additional versions outside the mapped Drive folder. Then
choose **Resume first sync**. The manager checks endpoints and the copied
subset again before transferring files. [Household troubleshooting](household-guide.md#troubleshoot-a-stopped-sync)

## Durable state layout and exclusive locking (`sync-manager`)

`sync-manager` resolves the state directory through platform APIs (macOS
`~/Library/Application Support/FolderSync`, Linux XDG state/data directory),
always overridable via constructor configuration (`ManagerConfig::state_dir`)
or `FOLDERSYNC_STATE_DIR`, normalizing overrides to canonical absolute paths
before creating any directory or marker. Tests and the fixture `sync-cli`
always require an explicit non-empty `--state-dir` and never open or create
the real application directory.

- **Safe path identifiers, containment & symlink refusal:** Mapping, account,
  device, and run IDs are validated as single path components
  (`[A-Za-z0-9][A-Za-z0-9_-]*`) and every derived directory or file path under
  the state root (`accounts`, `mappings`, `filters.txt`, `bisync`, `runs`,
  `argv.json`, `output.ndjson`, `outcome.json`) is verified to remain strictly
  inside its root with no symbolic link component (`symlink_metadata` /
  `O_NOFOLLOW`) before any directory creation, chmod, or file write.
- **Private permissions:** Directories under the state directory use `0700`;
  SQLite database, lock file, account configs, frozen filters, run artifacts,
  and Finder snapshots use `0600`.
- **Single-instance OS lock:** `StateLock::acquire` takes a non-blocking
  exclusive `flock` on `<state_dir>/manager.lock` before opening SQLite or
  creating subdirectories. A second GUI or `sync-cli` instance fails
  immediately with an actionable `StateLocked` error.
- **On-disk layout:**
  - `manager.lock` — exclusive OS `flock` file.
  - `state.sqlite` — bundled SQLite database (WAL mode, `synchronous = FULL`,
    foreign keys enabled) with forward-only `schema_migrations` and the §6
    tables: `devices`, `accounts`, `mappings`, `mapping_generations`, `runs`,
    and `recovery_cases` (no per-file sync table). Opening a database with a
    newer schema version fails rather than downgrading silently.
  - `accounts/<id>/rclone.conf` — app-owned per-account configuration.
  - `mappings/<id>/generation-<N>/filters.txt` — frozen exclusion filters.
  - `mappings/<id>/generation-<N>/volume-binding` — private local marker
    recording the generation ID and fingerprint. The fingerprint includes the
    mounted filesystem identity and the mount-relative folder.
  - `mappings/<id>/generation-<N>/bisync/` — opaque rclone bisync workdir.
  - `runs/<run-id>/` — `argv.json` (sanitized argv + engine identity, written
    only after child identity is committed), `output.ndjson` (valid NDJSON
    streamed live to disk during the run and atomically finalized with the
    retained beginning, tail, and prioritized error lines, wrapping plain
    or truncated lines as JSON objects and recording dropped lines), and
    `outcome.json` (written before
    each terminal commit on completion, pre-spawn abort, launch failure, child
    identity failure, and startup reconciliation, with startup repair rewriting
    any missing `outcome.json` for committed terminal rows).
  - `finder/status.json` (or configured `--finder-dir`) — atomically written
    (temp + `sync_all` + rename) v1 Finder status snapshot matching ADR 0002,
    refusing symlinked handoff directories or symlinked parent paths. Reflects
    global scheduling pause (`paused` / `"Scheduling paused"`) and refreshes
    `generated_at` every minute, even during long preflight checks and
    transfers. Finder expires snapshots after five minutes. After
    every successful `status.json` write, `sync-manager` invokes
    an injectable `FinderNotifier` (`NoopFinderNotifier` by default in
    `ManagerConfig::with_state_dir` so tests never post live notifications;
    `DarwinFinderNotifier` in the real interactive desktop app; tests inject
    `RecordingFinderNotifier`). Finder publication failures are logged as
    non-fatal warnings and never suppress stop signals or undo committed state.
  - `finder/actions/*.json` — ADR 0002 v1 Finder action files (`sync_now`,
    `pause`, `open_app`, `show_last_run`) drained by the manager/UI on a
    background thread. Symlinks are refused (`symlink_metadata` / `O_NOFOLLOW`),
    temporary/hidden files are ignored, unknown JSON fields and invalid IDs or
    timestamps are rejected, and each file is atomically claimed via `rename`
    to a hidden `.processing-*` name before dispatch (unclaimable files are
    rejected without dispatch) and deleted only after dispatch completes.

## Desktop UI wiring, recovery inspection, and controlled quit (`apps/sync-ui`)

- **Real manager by default (`ManagerSource`):** `apps/sync-ui` defaults to
  `ManagerSource` for interactive app runs, owning `SyncManager` strictly on a
  dedicated background worker thread (`foldersync-ui-manager`). Immutable
  `StatusSnapshot` updates flow through a coalescing latest-snapshot slot
  (never replaying older snapshots or queuing commands behind log output) and
  are marshaled onto the NSH main thread via `run_on_main_thread`. Headless
  test opens without an explicit `FOLDERSYNC_STATE_DIR` and runs with
  `FOLDERSYNC_DEMO=1` or `--demo` use the in-memory `DemoSource`.
- **Off-mutex & background preflight:** Initialization layout/inventory checks
  and engine qualification run off the manager state mutex on the background
  worker thread (`StartInitialize`) with per-attempt IDs so a cancelled attempt
  never writes or hijacks a later Start. Snapshot rebuilds use bounded
  per-mapping latest-run queries (`LIMIT 1`), and the exclusive OS `flock`
  stays held until after the worker thread joins and SQLite closes.
- **Run-specific inspection & safe local recovery copies:** **Run details**
  opens the selected run's result, timings, copy totals when known, key error
  lines, and next step. It opens the run-specific log (`output.ndjson`) from
  the newest retained output and lists local recovery
  copies preserved on disk (`backup_dir1` and local-fixture `backup_dir2`;
  remote Google Drive recovery copy enumeration is not implemented in this
  build). Copying a recovery file (`Copy to inspection folder…`) checks path
  types with `lstat` before canonicalizing, refuses symlinked recovery roots
  and inspection directories, writes with `create_new` into a user-chosen
  separate folder, and refuses any destination overlapping a live synced
  mapping root.
- After first sync, **Recovery locations** in Mapping Detail offers **Change…**
  while the mapping is idle. The new local folder must be writable and on a
  connected volume, separate from synced folders and other recovery roots. The
  next run uses the saved local path. Each earlier run keeps its own recovery
  paths, and earlier copies stay in place. Mapping Detail offers **Reveal** for
  earlier local folders that are present and non-empty.
- A mapping can store a custom **Archived originals folder** on the synced
  volume, separate from synced folders and recovery locations. FolderSync
  validates the destination again before first sync and uses the journal's
  recorded path to recover any interrupted move. After first sync, you can
  move or delete the originals in Finder. Mapping Detail shows **Original
  deleted** when the original is missing from its saved path. The mapping
  syncs the verified ZIPs.
- **Unreviewed conflict persistence:** `mappings.unreviewed_conflict_run_id`
  (SQLite schema v2, backfilling existing `SuccessWithConflicts` mappings on
  upgrade) tracks unreviewed conflicts independently of `Pause`, `Resume`, or
  restart; acknowledging conflicts clears only the review notice while
  preserving `RunOutcome::SuccessWithConflicts` in run history.
- **Main-thread desktop actions & injectable `SystemActions`:** In the real
  desktop app, Reveal in Finder, Open URL (restricted to `https://` and
  `x-apple.systempreferences:`), and Launch at Login are sent over a channel
  to execute strictly on the NSH main thread and report their actual outcomes
  back to the worker; tests and demo mode inject `RecordingSystemActions`.
- **Single controlled-stop Quit:** Tray Quit, ⌘Q, and `on_quit_request` share
  one handler that prompts when a run is active, displays an honest `"Stopping…"`
  state, suspends scheduling for shutdown, and requests a graceful stop.
  If the bounded wait expires, FolderSync keeps the unfinished run and
  delivers `QuitReady`. Startup reconciliation checks the child's identity
  and whether it exited before scheduling another run.

## Run records, crash recovery, and orphan reconciliation

1. **Pre-spawn persistence & no-gap launch:** Before spawning rclone,
   `sync-manager` atomically dequeues, rechecks eligibility (pause, stop,
   shutdown, global orphan block, storage-blocked mappings), claims the active
   job slot, inserts a `runs` row (`status = "starting"`,
   `last_verified_phase = "pre_spawn"`) with workdir and per-run
   `backup_dir1`/`backup_dir2` recovery paths, and qualifies the rclone engine
   and `BisyncRequest`. Volume identity, roots, markers, recovery destinations,
   and capacity are checked outside the manager mutex before request preparation
   and again immediately before launch. The worker then checks the active run
   identity and cancellation under the mutex and holds it through spawn and
   the child identity commit. When **Stop** or **Force stop** cancels a claimed
   run before launch, the manager records the stop and starts the
   next polling interval when the run is marked finished.
2. **Post-spawn child identity:** Immediately after spawn, `sync-manager`
   commits `child_pid`, OS process start time (`proc_pidinfo(PROC_PIDTBSDINFO)`
   on macOS, `/proc/<pid>/stat` on Linux), executable path (`proc_pidpath` /
   `/proc/<pid>/exe`), and verified engine identity to SQLite **before**
   writing `argv.json`. If committing child identity fails, `sync-manager`
   immediately force-stops the child, skips `argv.json`, writes `outcome.json`,
   and records an `Interrupted` / `RecoveryRequired` outcome.
3. **Startup reconciliation:** On every `SyncManager::open`, unfinished `runs`
   rows (`starting` or `running`) are reconciled against live OS processes,
   writing `outcome.json` and committing atomically in one SQLite transaction
   for the terminal run status and any required mapping hold or recovery case.
   It rewrites missing `outcome.json` files on previously committed terminal rows.
   - **Missing PID (crash between spawn and PID record):** Investigates
     surviving processes referencing the run's exact workdir and workdir `.lck`
     evidence, recording `orphan_ambiguous` (`reconciled_ambiguous`) and
     blocking the **global** worker until ownership is positively resolved.
   - **PID alive with matching start time and executable:** Recorded as a live
     orphan (`reconciled_orphan_running`, `orphan_running` case with
     `orphan_pid`), blocking the **global** worker from launching any second
     job on any mapping. FolderSync never kills processes by name.
   - **PID alive with different start time or conclusively different executable
     (reused PID):** FolderSync leaves the unrelated process alone and checks
     the preserved workdir as it would for a child that has exited.
   - **Inconclusive probe or identity comparison (e.g. permission denied,
     ` (deleted)` executable suffix, or canonicalization failure):** Treated as
     possibly alive (`orphan_still_alive = None`, `orphan_ambiguous`) and
     continues to block the global worker.
   - **PID gone:** A healthy workdir allows the run to be recorded as stopped
     and the mapping to continue on schedule. Damaged state that cannot be
     resumed safely goes to recovery.
4. **Durable holds and intent:** `Pause`, `Resume`, `StopRun`, `ForceStop`, and
   run outcomes (including deletion-guard aborts, recorded as
   `deletion_guard_aborted` recovery cases) commit to SQLite **before**
   mutating in-memory control flags, acknowledging commands, or publishing
   snapshots. Terminal DB commit failures propagate to `wait_until_idle`
   callers and keep the mapping blocked. Stop signals are delivered before
   Finder snapshot publication.
5. **Single global mutating job:** `SyncManager` runs at most one mutating
   rclone job globally on its dedicated worker thread, publishing immutable
   `StatusSnapshot` updates and a bounded event stream without assuming any UI
   async runtime.

## Bound volumes and reconnect

FolderSync records the filesystem identity, the mount path reviewed during
setup, and the folder relative to that mount. macOS uses `statfs` for the
mount and capacity and Disk Arbitration for the volume UUID, display name,
and connection type. For startup APFS Data paths such as `/Users`, the
generation keeps the user-visible path and verifies the underlying Data
volume UUID. Linux uses `statfs` and the mount ID in `/proc/self/mountinfo`,
with the filesystem UUID from `/dev/disk/by-uuid` when available. Without a
filesystem UUID, Linux needs a unique kernel mount ID and binds it to the
current boot, so remounting or restarting requires review. Earlier
device-number bindings need setup review before another run.

- A missing disk displays **Waiting for <volume>**. Permission and inspection
  errors display **Can’t access <volume>** with the cause. A replacement at the same
  mount displays **A different disk named <volume> is connected**. Mounting
  the expected UUID at a new location requires endpoint review. FolderSync
  keeps the saved path until the user reviews setup.
- The manager rechecks mounts every three seconds, including while rclone
  runs. It probes outside the state mutex and compares the current binding and
  generation before applying the result. It records a disk loss before
  requesting a graceful stop and preserves the workdir and logs. If the child
  already exited when FolderSync detects the loss, a healthy, unlocked
  baseline allows automatic continuation. Reconnect revalidates the saved
  roots and markers. Manual pause and recovery holds persist independently of
  disk availability.
- Launch requires the saved local binding marker, the collection's
  `RCLONE_TEST` access marker, writable local directories, and at least
  **100 MiB available** on the sync volume and each local recovery
  destination. FolderSync establishes recovery roots and access markers
  during first setup. Ordinary launches refuse missing roots or markers.
  A directory containing only the recognized access marker can still sync.
- Manager snapshots provide `volume_space` (available and total bytes) and
  `volume_filesystem` for the observed matching volume. These fields are
  absent when the disk identity cannot be verified. Capacity-only updates
  reach manager subscribers at most once every 30 seconds and skip the Finder
  status write. Finder still receives readiness updates and its heartbeat.

The free-space floor is a preflight check. Transfers or recovery copies can
need more space. A disk can also disconnect after the launch check or between
polls, and rclone may already have sent requests before it receives the stop.
See the [physical unplug qualification](qualification.md#2-physical-external-disk--unplug-tests-owner-only--plan-11-20).

## Initialization and manual Run once

- **Initialization (`Initialize` / `sync-cli init <mapping> --state-dir <dir>`):**
  Validates the complete layout (Path1, Path2, both recovery roots, state dir,
  Finder dir, and other mappings) through `sync-core` and manager layout checks
  before creating any directory or marker; inspects both endpoints without
  following symlinks (preserving literal backslashes for core name validation,
  rejecting special files such as FIFOs/sockets, and honoring explicit
  exclusions for symlinks); detects existing `RCLONE_TEST` case-insensitively
  and creates new markers strictly with `create_new` (`O_EXCL`, never
  truncating); refuses both-populated trees with the §9 message; freezes the
  `ConfigGeneration` and its SHA-256 fingerprint; runs rclone through
  `rclone-adapter`; and marks the mapping `Ready` and eligible for scheduling
  after verified success.
- **Run once (`RunNow` / `sync-cli run-once <mapping> --state-dir <dir>`):**
  Rechecks the bound volume, saved roots, markers, recovery destinations, and
  available space before launch, starts a validated normal bisync run with per-run backup
  directories, feeds the classified `rclone-adapter` outcome into `sync-core`,
  commits atomically, and updates both `StatusSnapshot` and Finder
  `status.json`. A manual request moves the mapping to the front of the queue
  and lets the current job finish.

### Drive mappings and first sync

The manager verifies the selected Drive folder ID and its ancestry through
the ready account before saving a mapping. Collections in different
accounts are checked against each other by ID and ancestry. Scheduled runs
and manual runs recheck the folder identity, the cloud access marker, and the
recovery path. A renamed, moved, ambiguous, or replaced folder requires
review. Drive paths are resolved by name after these checks. Keep the tree
quiet during setup and avoid moving or renaming it during a run.

Drive shares the same generation and initial-direction workflow as local
mappings. The local folder is Path1 and Drive is Path2. Use an empty
destination to upload or download. When both sides hold data, Review
compares the included files and asks how to resolve each difference.
If that comparison times out, choose **Check again** in Review.
Preflight checks the names rclone exposes and excludes native Google
documents and shortcuts. For first uploads, downloads and resumes, a recursive
inventory stops after five minutes without new entries or an increase in the
listing count. An incomplete inventory blocks transfer.
Transfer estimates omit excluded files and rely on backend-reported sizes.

Adoption checks the reviewed fingerprint again with the mapping claimed and
the account locked. A stale review stops before any change to the folders.
Once changes begin, a private journal retains the chosen operations and the
last verified step. Choose **Continue folder setup** in the wizard after
Stop, or on **Overview** or in **Mapping Detail** after restart. FolderSync
checks the exact source, live destination and Recovery files against the
journal before continuing. Scheduling remains off until both folders pass the
checksum check and the engine records the baseline without transfers.
If the sync engine cannot decrypt its configuration during folder setup,
retry setup and open diagnostics if the error persists. If Google Drive
access expires or is revoked, choose **Reconnect** and sign in again.

First sync establishes a disjoint recovery path on the same account remote
at `Recovery/<folder-id>/<device-id>`. Each run uses a separate directory
under that path. A recognized cloud `RCLONE_TEST` marker identifies the
collection by folder ID and its exact bytes are reused on a joining device.
When the collection has no marker, the manager stages one in Recovery,
moves it within the same remote, and checks the result before creating the
local marker. An unrecognized or ambiguous cloud marker blocks first sync.
If a failed or concurrent setup leaves a staged marker in Recovery, it is
available for inspection there.

### Local name change journal

FolderSync records each batch in private mapping state before renaming. The
journal records the original and new relative paths and the local identities
used to verify the operation. The mapping’s `name-renames` directory contains
the pending batch and a record for each completed batch. FolderSync works from
the deepest paths up and uses exclusive renames so an occupied destination is
preserved. The next eligible sync after a restart reconciles the journal
against the bound folder before it launches the sync engine. It skips an item
whose identity has changed.

Included file and folder names have reserved punctuation and control
characters replaced with `-`. If the new name is taken, FolderSync adds a
suffix such as ` (2)` before the extension. Rename flagged Drive items in
Google Drive. Existing bisync listings remain opaque. Changing an
already-synced name appears to bisync as one deletion and one creation, so
the configured deletion limit stays in force.

Mapping Detail keeps the list under **Name changes on this Mac**. Use **Show
details** to see both names and any skipped changes. To restore a local name,
rename it by hand. The next sync can apply the change again.

## Automatic scheduling

The manager schedules regular syncs when mappings are Ready and Enabled. A
stopped or retryable first sync can also be scheduled through its checked
resume path.
The default safety check is due 24 hours after the last completed check. A
restart restores the most recent completed run or unchanged check for the
active configuration. It checks already-overdue folders oldest first, up
to two minutes apart within 30 minutes. Daily mappings have stable offsets
of up to 30 minutes based on mapping order so checks due together can spread
out. Shorter configured intervals apply whether or not live watching is
available. An upgrade treats stored five-minute intervals as the previous
default and changes them to 24 hours. Users can select five minutes again.
A full check's evidence expires for skipping after 24 hours.

Live local events and matching Drive changes can queue a run after 45 seconds
of quiet, capped at five minutes. A local event can still prompt a sync while
Drive change observations are failing. Non-Drive mappings use local change
hints, with 20 quiet seconds, a five-minute cap, and at least 30 seconds after
the last run. **Sync now** checks endpoints before queueing a ready mapping.
The Drive check, including the root marker listing, has a two-minute limit.
The manager queues each mapping once. On a watched APFS mapping, a successful
normal sync that saw local changes can queue one prompt follow-up. Wake and
network return prompt fresh change evidence.

A file edited during a sync can reach Drive with newer contents than the
engine recorded for that transfer. If another save lands before the follow-up
checks both copies, the engine may see changes on both sides and preserve
numbered conflict copies. The same window exists if the local watch is
unavailable or the follow-up is delayed or paused.

A failed Drive observation leaves the saved checkpoint and mapping change
versions intact. The account poll backs off. A genuinely rejected checkpoint
is replaced and affected mappings get one covering reconciliation. The
latest error appears in Mapping Detail. The rotating private
`diagnostics/drive-feed.log` keeps the last 64 errors using fixed messages
and omits credentials and identifiers. New run rows record their admission
cause as manual, local change, Drive change, scheduled, or retry.

Transient engine outcomes classified as retryable enter backoff. The next
attempt is due in 30 to 36 seconds at first, doubling the base delay up to a
30-minute maximum with jitter. The manager restores retry timing from
classified run history on restart. The daily upload limit has its own
scheduled continuation. Readiness holds block runs until their checks pass.
The mapping snapshot exposes `next_poll_at` for its regular poll or
`retry_at` during backoff. Times are available for eligible idle mappings.
Local change hints can bring the next check forward.

Global **Pause scheduling** survives restart and holds automatic work.
Active runs can finish, and **Sync now** stays available for enabled mappings.
Per-mapping **Pause** requests a graceful stop for that mapping's active run
and holds both manual and automatic runs across restart and reconnect.
SQLite schema 3 enables scheduling for existing generations with a
recorded successful initialization.

## Changing exclusions

Review shows added and removed exclusions. On Drive, Review takes priority
over automatic change checks while it reads the folder and counts the files
to move. For an established mapping with files on both sides, adding
exclusions runs one migration while the mapping holds its run slot. The old
generation first catches up under its frozen filters. Then a check compares
the remaining sync scope under the new filters.

For Drive, FolderSync derives the move list from a fresh rclone inventory and
records it in the run log. Before the first move, it saves a recovery hold
and a manifest of paths, object IDs, sizes, and hashes. It moves the matched
files to the device and run folder in Drive Recovery, verifies their IDs
and bytes there, and verifies their absence in Data. The Mac copies stay in
place. Local-directory fixtures keep the excluded files on both sides.

FolderSync checks the remaining scope again before setting up a separate,
narrower generation. The re-baseline uses Path1 preference and both recovery
directories. A final check must pass before FolderSync activates the new
generation and restores scheduling eligibility. Previous generation files
stay available for inspection.

If a Drive move could have occurred, the recovery hold survives Stop, failures,
and restart. The old generation and scheduling preference stay saved while
the hold blocks normal runs. **Finish excluding** verifies the files already
moved and continues with any remaining moves. **Put the moved files back**
restores the verified files to Data before making the old generation eligible
again. If a path is occupied or its identity differs, FolderSync holds the
mapping for review.

Removing exclusions uses the existing first-sync checks. If both folders
contain data, preserve and review both copies before choosing an empty
destination or consolidating to one side.

## Runtime engine

The manager uses the adapter's bundle-aware qualification. Packaged macOS apps
use their sealed helper. Development resolves the pinned engine from `.tools`.
The sync launcher and account service cache successful qualification for
their lifetimes. Bisync checks the executable's digest once immediately
before spawning. Account commands also verify the executable at launch.
Each launched sync records the engine version, digest, and platform in SQLite
and the executable path in `argv.json`.

## CLI companion (`sync-cli`)

`sync-cli` uses the same `SyncManager` and exclusive state lock. In Group 3,
all fixture commands require a non-empty `--state-dir <dir>` (never falling
back to the real application state directory), and `init` / `run-once` exit
non-zero on any failure outcome (including retryable failures):

- `sync-cli status --state-dir <dir> [--json]`
- `sync-cli add-mapping --state-dir <dir> --id <id> --local-dir <dir> --remote-dir <dir> --recovery-dir <dir> [--remote-recovery-dir <dir>]` (defaults `--remote-recovery-dir` to a sibling `<recovery-dir>-remote` directory)
- `sync-cli init <mapping> --state-dir <dir>`
- `sync-cli run-once <mapping> --state-dir <dir>` (ties exit status to the newly started run ID and exits non-zero on any run failure or terminal DB commit error)
- `sync-cli pause <mapping> --state-dir <dir>`
- `sync-cli resume <mapping> --state-dir <dir>`

## Remaining verification TODO

Physical removable-volume behavior still needs the owner-run unplug matrix.
Real Google Drive initialization, packaged helper validation, and live host
sleep and network transitions still need qualification.
