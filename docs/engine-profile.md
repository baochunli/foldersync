# Engine profile

## Pinned engine

FolderSync pins **rclone `1.76.0`** in
[`packaging/qualification-manifest.toml`](../packaging/qualification-manifest.toml),
recording both archive and executable SHA-256 digests for macOS arm64
(`osx-arm64`), macOS amd64 (`osx-amd64`), and Linux amd64 (`linux-amd64`).
[Upstream release](https://github.com/rclone/rclone/releases/tag/v1.76.0) ·
[Official checksums](https://downloads.rclone.org/v1.76.0/SHA256SUMS)

Call `rclone_adapter::qualify_pinned_binary()` at startup and retain the
returned `EngineIdentity` for subsequent launches. Resolution follows this order.

1. In a macOS app, derive the bundle from the running executable under
   `<App>.app/Contents/MacOS/`. Refuse symlinked path components and use that
   bundle's `Contents/Helpers/rclone`. Verify the bundle with
   `/usr/bin/codesign --verify --strict` before trusting
   `Contents/Resources/rclone-manifest.json`. The sealed manifest must match the
   pinned version, host platform, helper path, upstream archive digest, and
   upstream executable digest. Its post-signing SHA-256 qualifies the helper.
   A bundle verification error stops resolution. [Apple code-signing guide](https://developer.apple.com/library/archive/technotes/tn2206/)
2. Outside an app, use the absolute workspace path for
   `.tools/rclone/1.76.0/rclone`. Run `scripts/fetch-rclone.sh` to provision it.
   Debug builds use `FOLDERSYNC_RCLONE` when set. Release builds ignore that
   environment variable. Compare the executable SHA-256 to the host
   platform's upstream `binary_sha256` pin.

Both paths check SHA-256 before running
`<binary> version --config <throwaway-temp-config> --ask-password=false` with
closed stdin, a cleared environment, and an isolated `HOME`. The version must
equal `1.76.0`. The immutable `EngineIdentity` records the resolved path, host
platform, version, and verified digest. Before each spawn, the adapter
compares the current binary's digest with the pin. It reuses the SHA-256 in
process while the canonical path, size, and modification time match. On Unix,
the device, inode, and change time must also match. A changed file is hashed
again before launch.

`rclone selfupdate` and `rclone` on `PATH` are never used.

## Process and credential isolation

- **Cleared environment (`env_clear`):** Every `RealProcessRunner` spawn clears
  the inherited environment and forwards only a minimal allowlist (`PATH`,
  `TMPDIR`, `LANG`, `LC_ALL`, `TZ`), plus `HOME` directed to a run-owned or
  throwaway directory (`workdir` for bisync runs, temp dir for version probes).
  Ambient `RCLONE_*` variables (including `RCLONE_FORCE` and `RCLONE_RESYNC`)
  and `XDG_*` variables cannot reach rclone.
- **Credential-helper contract (`PasswordCommand`):** `--password-command`
  accepts only an absolute path to a dedicated helper executable (shell
  interpreters such as `sh`, `bash`, `zsh`, `cmd`, and `powershell` are
  rejected) plus non-secret lookup arguments (e.g.
  `sync-cli credential-helper --account <install-id>/<account-id>`), encoded as
  an RFC4180 CSV `SpaceSepList`. The helper retrieves the account passphrase
  from the OS credential store (`SecretStore`, macOS Keychain generic password
  under service `dev.foldersync` keyed by `<install-id>/<account-id>`), prints
  the passphrase solely to stdout on success, never prompts on stdin, and exits
  with code `3` (`authentication_required`) when the store is locked or
  unavailable. `rclone-adapter` additionally redacts
  `--password-command stderr:` payloads before capture storage or live observer
  delivery.
- **App-owned encrypted configs and per-account locking:** Each account uses
  `<state-dir>/accounts/<id>/rclone.conf` (`0600`). Setup builds the config in
  a unique random `0600` `O_EXCL` temp file (`.foldersync-setup-tmp-*`) inside
  `<state-dir>/accounts/<id>/`, encrypts and verifies it in place via pinned
  `rclone config encryption set` and `rclone config encryption check`
  (`RCLONE_ENCRYPT_V0:`), and publishes `rclone.conf` via atomic `rename(2)`
  only after verification. Cleanup removes only `.foldersync-setup-tmp-*` temp
  files — never `rclone.conf`, never rclone's `rclone.conf.old*` backups, and
  never other user files; if `rclone.conf` is missing while an
  `rclone.conf.old*` backup exists, FolderSync reports recovery needed and
  leaves all files untouched. One per-account lock
  (`<state-dir>/accounts/<id>/config.lock`, in-process mutex + Unix
  `flock(LOCK_EX)`) spans add/import existence checks, credential registration,
  config publication, OAuth `config reconnect` (which checks saved token
  presence via `config redacted` — never `config dump` — and verifies the
  configured root via `lsjson --max-depth 1 --dirs-only` before marking
  `ready`), and refresh-capable `lsjson` / `check` runs. OAuth `client_secret`,
  tokens, config passphrases, and config-command child stdout are never passed
  in argv or exposed in errors/logs. See [`docs/accounts.md`](accounts.md).
- **Drive change feed credential handoff:** After an authenticated pinned
  listing, FolderSync can run `config show <exact-remote>` under the same
  account lock. This command uses a dedicated bounded stdout pipe with closed
  stdin and discarded stderr. It accepts only a private encrypted config and
  extracts only the access token and expiry in memory. Pinned rclone remains
  responsible for refresh and encrypted writes. The bearer goes only to the
  fixed Google Drive HTTPS origin, with verified TLS, no redirects or proxy,
  and bounded requests. Unchanged checks share a 25-second budget across
  preflight, private token reads, refresh attempts, and feed requests. Wire
  diagnostics are compiled out. Config inspection
  continues to use `config redacted`.
- **Live change polling:** An idle account normally uses one `changes.list`
  request per 90-second interval. Each bounded poll holds the same account
  lock as rclone. If the next poll would outlast the bearer's safe request
  window, FolderSync schedules a poll near expiry so rclone can renew it.
  An ordinary renewal can defer mapping fallbacks for up to 60 seconds
  after the usual poll deadline. An unsuccessful poll ends that grace
  immediately. The account-root check is reused for up to 30 minutes. It is
  repeated after wake, network return, or account maintenance, on HTTP
  401/403/404, and when a batch touches the account root, a mapping root, or
  a known ancestor. A bisync still verifies its full endpoints before launch.
  Bootstrap, pagination, root verification, and rclone token refresh can
  add requests. The owner must qualify the reused root evidence and steady
  idle rate against real Drive. See [Live change triggers](qualification.md#live-change-triggers).
- **Live local evidence:** For Drive mappings, the per-volume APFS stream
  drives a 45-second quiet period capped at five minutes. If the mapping
  changes between the flushed checkpoints before and after a successful
  normal bisync, FolderSync queues one prompt normal follow-up. A download
  can also advance the checkpoint. Non-Drive hints use a 20-second quiet
  period with the same five-minute cap and a 30-second cooldown. Manual
  sync can queue immediately.
- **Periodic safety checks:** The default interval is 24 hours after the
  last completed check, regardless of watch health. An explicit shorter
  interval applies in either watch state. The manager restores the last
  completed run or unchanged check on restart. Overdue checks and nearby
  daily deadlines are spread by a small, stable delay. An unchanged check
  can reuse a recent successful account poll. Evidence from a full check
  expires for skipping after 24 hours. Endpoint and deletion guards still
  apply to full runs.
- **Drive observation failures:** Failed observations leave the saved cursor
  and mapping change versions intact. Live polls back off on failure. A
  rejected cursor uses a replacement checkpoint and requests a covering
  reconciliation once. Mapping Detail shows the latest error. The private
  `diagnostics/drive-feed.log` retains 64 entries with time, error kind,
  HTTP status when available, and a fixed message.
- **Bounded capture and observer delivery:** Stdout/stderr lines are bounded by
  line length, line count, and total bytes. Live observer delivery uses a
  bounded, nonblocking `SyncSender::try_send` with drop accounting. Capture
  preserves the beginning and end of the output and reserves space for
  fatal, critical, and error messages. The adapter keeps recognized diagnostics
  separately from progress traffic and records capture loss alongside the
  retained output. A decisive retained diagnostic can establish the outcome
  even when earlier messages were dropped.

## Implemented argument profile (`BisyncRequest`)

`rclone-adapter` constructs arguments strictly through the validating builder
`BisyncRequest::builder()`, returning `Vec<OsString>` (never a shell string).
There is no free-form extra-arguments field; `--force`, `--inplace`,
`--copy-links`, `--download-hash`, `--track-renames`, and automatic resync
cannot be expressed.

### Normal bidirectional run (`RunMode::Normal`)

```text
bisync
  <absolute-path1-local-dir>
  <remote:collection-path | absolute-path2-local-dir>
  --config <absolute-app-owned-config-path>
  [--password-command <validated-helper-argv-as-SpaceSepList>]
  --ask-password=false
  --workdir <absolute-generation-workdir>
  --filters-file <absolute-frozen-filters-file>
  --check-access
  --check-filename <check-filename>        # default: RCLONE_TEST
  --max-delete <max_delete_percent>        # 1..=100; percent of tracked files, default: 10
  --compare size,modtime
  --conflict-resolve none
  --conflict-loser num
  --check-sync true
  --resilient
  --recover
  --backup-dir1 <absolute-local-recovery-dir>
  --backup-dir2 <same-remote:recovery-path | absolute-local-recovery-dir>
  --use-json-log
  --log-level INFO
  --stats 2s
  [--bwlimit <N>M]                                       # optional device cap in MiB/s
  [--fast-list --drive-skip-gdocs --drive-skip-shortcuts --drive-stop-on-upload-limit]  # Drive only
```

### Initialization run (`RunMode::Initialize(InitPreference::Path1 | Path2)`)

Initialization uses the same validated base profile, except:

- `--resilient` and `--recover` are omitted.
- `--resync-mode path1` for a first upload or `--resync-mode path2` for a
  first download is emitted instead. A continuation uses the original
  direction after the manager verifies the partially copied destination.
- A first upload to Drive uses `--low-level-retries 1`. Drive's folder create
  is retried by the same pacer as other Drive requests. A lost response can
  make that retry create another folder. One attempt prevents that replay
  within the request and surfaces transient API failures earlier. Drive can
  still contain duplicate names, so first-sync resume checks the listing.
- Ordinary runs never carry `--resync` or `--resync-mode`.

### Adopt two populated folders

Review uses `lsjson <endpoint> --recursive --files-only --hash-type=md5
--filter-from <frozen-filter-file> --log-level=ERROR` with the qualified binary.
Mac-only review, staging checks, and verification use a private empty config.
Commands that access Drive use the encrypted account config and its password
command. Drive listings add `--fast-list --drive-skip-gdocs
--drive-skip-shortcuts`. MD5 is read from Drive file metadata. The comparison
requires equal size and a common checksum. A missing hash is a difference.
If setup cannot verify a required copy, it stops before moving that file.

Each Drive command in adoption gets its own deadline when it starts. Routine
checks and moves get two minutes. Recursive inventories stop after five
minutes without progress. The Drive baseline gets 30 minutes. Staged file
transfers get 30 minutes plus the time estimated from the file size and
configured bandwidth cap, using 1 MiB/s when there is no cap. The Mac
checksum pass uses its own cancellation control.

After the chosen copies agree, the Mac file dates are aligned with the Drive
dates for the usual `--compare size,modtime --check-sync true` profile.
Adoption seeds a fresh baseline using `--resync-mode path1 --immutable
--no-update-modtime --no-update-dir-modtime --max-transfer=0 --cutoff-mode=hard`.
It retains the access check, Recovery paths, the configured `--max-delete`,
and the usual filters. The two resync copy passes cannot transfer a file
under the hard zero budget. The manager checks both included checksum trees
before and after the baseline and requires zero transfer, rename, and
deletion counters before enabling normal sync.

### Optional bandwidth cap

FolderSync captures the device preference when each transfer run starts.
If set, it passes `--bwlimit <N>M` for first sync, resumed first sync,
normal bisync, and the transfer phases of an exclusion change. First-sync
archive uploads use the same bisync command. Rclone 1.76.0 interprets `M`
as MiB/s (1,048,576 bytes per second) and applies the same rate to uploads
and downloads. The allowed range is 1–1000 MiB/s. **No limit** omits the
flag. A preference change takes effect on the next run without changing
the active process or its configuration generation.

Listings, marker checks, and config or authentication commands omit the
flag. Exclusion moves retain their server-side-only safeguard
(`--max-transfer=0`, `--cutoff-mode=hard`). The cap governs data moved by
rclone on this device. Drive's server-side moves stay within Drive.

### Google Drive listing profile

| Option | FolderSync policy |
| --- | --- |
| `--fast-list` | Enabled for normal and initialization bisync with a Drive endpoint. |
| `--checkers` | Uses the pinned default of 8. |
| `--drive-pacer-min-sleep`, `--drive-pacer-burst` | Use the pinned defaults of 100 ms and 100. |

rclone 1.76.0 bisync selects batched recursive Drive listing when `--fast-list`
is set. Drive combines up to 50 parent IDs in a query, with pagination as
needed. This can reduce API calls on nested trees. The recursive tree keeps
one entry per listed file and directory in memory, including path and metadata.
It can also fetch entries from excluded subtrees before applying directory
filters, so savings depend on the tree and its exclusions. Bisync applies
the frozen filters, checks access markers, and validates the saved listings.
A private OAuth client has its own quota, and the pinned pacing settings
handle throttling.
[Bisync traversal](https://github.com/rclone/rclone/blob/v1.76.0/fs/march/march.go#L132-L168) ·
[Drive batching](https://github.com/rclone/rclone/blob/v1.76.0/backend/drive/drive.go#L2099-L2123) ·
[Recursive tree filtering](https://github.com/rclone/rclone/blob/v1.76.0/fs/walk/walk.go#L467-L558) ·
[Drive pacing](https://github.com/rclone/rclone/blob/v1.76.0/backend/drive/drive.go#L1398-L1408)

Unfiltered recursive `lsjson` inventories, including endpoint inspection,
already use Drive's recursive listing. Shallow identity and access checks
use per-directory listing. Filtered inventories can prune excluded subtrees
during traversal.
[rclone listing dispatch](https://github.com/rclone/rclone/blob/v1.76.0/fs/walk/walk.go#L149-L170)

### Interrupted first-sync qualification

Resume uses the original direction, work directory, frozen filters, and
backup paths. Both before request preparation and immediately before
launch, FolderSync requires the destination's included files to match a
subset of the source by path, size, and modification time. Local-to-local
checks compare exact times. With Drive, the allowed difference is strictly
less than 1 ms, matching rclone's Drive timestamp precision. FolderSync
checks paths from both inventories for symlink ancestors on local endpoints.
Drive Resume uses `--fast-list`. For preflight and resume inventories,
including the root listing that checks for duplicate markers, FolderSync
monitors output and the `listed` count from JSON stats every ten seconds.
Five minutes without progress ends the check. A timeout while resuming
uses the normal retry backoff. Drive Stop uses the saved transfer evidence
so completion does not wait for another inventory. Scheduling
becomes eligible only after normal bisync verification succeeds.

First sync and resume share a concurrent-writer window. The local backend
looks for an existing destination before staging a copy and publishes the
staged file with a rename. If someone creates that pathname after the
check, the rename can replace it. In both preferred directions a
local-to-local fixture reproduced replacement with exit status 0 and
empty recovery folders, even with `--immutable` and
`--no-update-modtime`. Keep the destination folder unchanged until the
first sync finishes, including when resuming.

The opt-in test `rclone_can_replace_a_file_created_during_first_sync_publish`
in `crates/sync-manager/tests/local_rclone_e2e.rs` records this behavior on
disposable local directories.
[Resync copy passes](https://github.com/rclone/rclone/blob/v1.76.0/cmd/bisync/resync.go#L104-L119) ·
[Local file publication](https://github.com/rclone/rclone/blob/v1.76.0/backend/local/local.go#L1114-L1148)

### Google Drive daily upload limit

The pinned Drive backend's `--drive-stop-on-upload-limit` turns the specific
upload-limit response into a fatal engine error so bisync can stop instead of
retrying transfers in the same window. The flag also stops on storage and
shared-drive limits. FolderSync applies the 24-hour upload pause only when
the Drive diagnostics identify the upload rate limit. A `403` alone is
insufficient. The backend relies on error message text that can change.
[Pinned Drive backend](https://github.com/rclone/rclone/blob/v1.76.0/backend/drive/drive.go#L951-L974) ·
[Pinned flag documentation](https://github.com/rclone/rclone/blob/v1.76.0/docs/content/drive.md#--drive-stop-on-upload-limit) ·
[Google Drive upload limits](https://developers.google.com/workspace/drive/api/guides/quotas#upload_and_storage_limits)

A continued first upload reuses the original `--resync-mode path1` and
compares files by path, size, and modification time. Matching completed
files are skipped and the copy passes transfer the remaining files. In a
resumable Drive transfer, an incomplete chunk response keeps the upload in
progress. Rclone treats the file as uploaded after Drive returns a completed
file. FolderSync rechecks the visible destination before resuming and holds
the mapping for review if a visible file is unexpected or differs.
[Pinned resumable upload implementation](https://github.com/rclone/rclone/blob/v1.76.0/backend/drive/upload.go) ·
[Google Drive resumable uploads](https://developers.google.com/workspace/drive/api/guides/manage-uploads#resumable)

### Comparison policy and known `--compare size,modtime` limitation (§10)

The initial profile uses `--compare size,modtime` and retains normal
post-transfer verification without silently enabling full-library checksum
hashing or `--download-hash`. **Known limitation:** an in-place edit that
preserves **both** exact byte length and modification timestamp is not selected
for transfer by `--compare size,modtime`, and post-transfer verification cannot
detect a file never selected. This limitation is demonstrated explicitly by
`demonstrates_same_size_same_mtime_edit_is_missed_by_size_modtime_compare` in
`crates/rclone-adapter/tests/local_bisync.rs`. Workflows that require detecting
same-size, same-mtime mutations must wait for a qualified checksum comparison
policy or explicit content-audit command.

### Validation boundaries

`BisyncRequestBuilder::build()` rejects:

- An engine identity outside the pinned version, host platform, or qualified
  digest policy.
- Relative or empty local paths (`path1`, `config_path`, `workdir`,
  `filters_file`, `backup_dir1`, and local `path2`/`backup_dir2`).
- Identical or nested paths across `path1`, `path2`, `backup_dir1`,
  `backup_dir2`, and `workdir`, resolving the longest existing ancestor via
  `canonicalize` before appending absent tail components (catching symlink
  aliases to live trees and rejecting dangling/unresolvable ancestors).
- Mismatched `backup_dir2` kind or remote alias, or overlapping remote paths.
- `max_delete_percent` outside `1..=100`.
- Invalid remote names/paths or invalid `check_filename` values.
- Relative, shell-interpreter, non-UTF-8, or control-character-bearing
  `PasswordCommand` arguments.

### Drive recovery path and folder-identity APIs (pending `connect-t4` manager wiring)

The following Drive helpers are implemented and tested as adapter/account-service
APIs; `SyncManager`'s normal `LaunchPlan` does not invoke them automatically yet
and will be wired by the `connect-t4` lane:

- `BackupDir2::drive_recovery` constructs the opt-in same-remote cloud recovery
  path `<remote>:Recovery/<collection>/<device>/<run>` and rejects cross-remote
  or overlapping destinations.
- Drive account creation and Drive import bind `root_folder_id` directly to the
  shared parent folder ID in the encrypted remote config; Drive import accepts
  only unquoted allowlisted options (`type`, `client_id`, `client_secret`,
  `scope`, `token`, `root_folder_id`) and rejects `starred_only`,
  `shared_with_me`, `team_drive`, quoted syntax, and unknown options.
- `AccountService::verify_collection_identity` and `rclone_adapter::lsjson`
  provide the `rclone lsjson --max-depth 1 --dirs-only` (with
  `--drive-skip-gdocs --drive-skip-shortcuts` for Drive remotes) pre-run
  folder-identity guard that resolves each path component's folder ID, rejects
  ambiguous duplicate sibling names, and confirms expected folder and ancestor
  IDs have not changed.

## Exit-code and diagnostic classification (`1.76.0`)

`rclone-adapter` keeps the pinned rclone `v1.76.0` exit-code table in a single
module (`crates/rclone-adapter/src/outcome.rs`), matching
[rclone `v1.76.0` `lib/exitcode/exitcode.go`](https://github.com/rclone/rclone/blob/v1.76.0/lib/exitcode/exitcode.go#L13-L18),
and always combines exit status with pinned-prefix `--use-json-log` diagnostics:

- `0` (`Success`) / `9` (`NoFilesTransferred`) → `Success`, or
  `SuccessWithConflicts { paths }` when conflict rename/detection markers were
  logged.
- Signal termination, exit `130`/`137`/`143`, or a non-zero exit after
  `request_stop()` / interrupt log markers → `Interrupted { graceful, needs_recovery, reason }`.
- Holds that never auto-retry take precedence over resilient-retry notices and
  coarse exit codes: `DeletionGuardAborted`, `AccessCheckFailed`, `AuthFailure`
  (including listing-time OAuth token expiry and `invalid_grant`),
  `InvalidConfig` (and exit `2`), `EndpointMismatch` (and exit `3`), and an
  unusable baseline (missing, unreadable, or out-of-sync prior listings or a
  changed filters hash).
- A recognized Drive upload-limit error yields `DriveUploadLimit`. That
  diagnosis also applies when bisync appends its generic resync instruction
  after the failed transfer.
- When none of those hold conditions are present (and exit code is not `6`),
  rclone's explicit `--resilient` retryable notice (e.g. transient listing
  failure exiting `7`) classifies as `Outcome::Retryable`.
- Exit `5` (`RetryError`) or `stats.retryError` (without holds or exit `6`) →
  `Retryable`.
- Exit `6` is `NoRetryError` in rclone `v1.76.0` and is **never** classified as
  `Retryable`, regardless of `stats.retryError`.
- If diagnostics were lost and the retained evidence cannot establish the
  cause, `classify_run_outcome` reports `IncompleteDiagnosis`.

## Observed local qualification results (rclone `1.76.0`)

Verified locally on macOS arm64 (`osx-arm64`) using local-to-local fixtures in
disposable temp directories with throwaway empty `--config` files, cleared
environments, uniquely identifiable file contents, external truth sets, SHA-256
verification, and a second clean sync cycle
(`crates/rclone-adapter/tests/local_bisync.rs`):

| Scenario | Result | Observed details |
| --- | --- | --- |
| Binary SHA-256 + isolated `version` qualification + launch digest check | Passed | Exact host manifest digest and `rclone v1.76.0` match using throwaway `--config` and isolated env; binary replacement detected both before qualification and between qualification and sync launch. |
| Parent `RCLONE_FORCE=true` & `RCLONE_RESYNC=true` isolation | Passed | `env_clear` + allowlist prevented parent `RCLONE_RESYNC=true` from initializing an uninitialized workdir (`Critical { requires_resync: true }`) and prevented `RCLONE_FORCE=true` from bypassing `--max-delete 10` (`DeletionGuardAborted`, zero deletes). |
| Initialization (`--resync-mode path1` and `--resync-mode path2`) | Passed | Propagated initial tree in the chosen direction and remained clean on the second normal cycle. |
| First upload after a partial transfer | Passed | A local transfer budget stopped `--resync-mode path1` after copying a strict subset. Repeating the original profile and workdir copied only the remainder with zero deletions. Previously copied files kept the same inode, modification time, and content, and both trees matched the expected paths and hashes. |
| Bidirectional add / edit / delete + `--backup-dir1/2` | Passed | Changes propagated both ways; overwritten and deleted files were captured in `--backup-dir1` and `--backup-dir2` with exact pre-change SHA-256 hashes; second cycle preserved truth set without resurrection. |
| Same-file edit conflict (`--conflict-resolve none --conflict-loser num`) | Passed | Exercised `notes/draft - final.txt` (containing ` - `) alongside benign `notes/must run --resync.txt`; exited `0`, classified as `SuccessWithConflicts` with exact `.conflict1`/`.conflict2` paths, preserved both contents by SHA-256 across two cycles, and did not misclassify the benign filename. |
| Deletion guard (`--max-delete 10` as 10%) | Passed | Deleting 4 of 10 files aborted with `DeletionGuardAborted`; zero files were deleted on Path2; restoring files allowed a clean subsequent cycle. |
| Access check (`--check-access --check-filename RCLONE_TEST`) | Passed | Removing Path2's `RCLONE_TEST` aborted with `AccessCheckFailed` and left all synced files untouched. |
| Graceful `SIGINT` during larger batch (400 × 32 KiB) + next run | Passed | First `SIGINT` triggered graceful shutdown (`exit 130`, `Signal received: interrupt`, `Graceful shutdown completed successfully`), leaving `.lst-new` files in `workdir`; classified as `Interrupted { graceful: true, needs_recovery: true }`. The subsequent normal `--resilient --recover` run completed with `exit 0` (`Outcome::Success`), converged all 400 files to exact truth-set hashes, and stayed clean on the following cycle. |
| Same-size, same-mtime in-place edit (`--compare size,modtime`) | Known limitation verified | Overwriting a 9-byte file with different 9-byte contents while restoring its exact mtime exited `0` (`Outcome::Success`) without propagating the edit to Path2, confirming §10's documented limitation. |
| Encrypted app-owned config (`config encryption set` + `check` + `redacted`) | Passed | Built single-section config in a unique random `0600` `O_EXCL` temp file (`.foldersync-setup-tmp-*`), encrypted and verified it in place via `--password-command` (`RCLONE_ENCRYPT_V0:`) before atomic `rename(2)` to `0600` `rclone.conf`, inspected via `config redacted` (never `config dump`), kept secrets and config child stdout out of argv/errors/logs, preserved `rclone.conf.old*` backups with recovery-needed reporting, and verified `AccountConfigLock` serializes concurrent mutations. |
| Single-remote import (`local` + Drive fixtures) + `lsjson --max-depth 1 --dirs-only` | Passed | Imported one named `local` remote into an encrypted config while leaving the multi-section source byte-identical, refused default config locations (including rclone's executable directory) without explicit opt-in, enforced the strict unquoted Drive import allowlist (rejecting `starred_only`, `shared_with_me`, `team_drive`, quoted syntax, and unknown options), verified the effective root via `lsjson --max-depth 1 --dirs-only` before recording, and verified Drive folder-ID and duplicate-name logic with recorded JSON fixtures. |

### Surprises and engine quirks observed in `1.76.0`

1. **ANSI escape codes inside `--use-json-log` messages**: rclone `1.76.0`
   embeds ANSI SGR escape sequences (such as `\u001b[31m`, `\u001b[36m`) inside
   JSON `msg` fields. `log_parser::strip_ansi_codes` strips CSI sequences
   before prefix matching while preserving the raw `msg` for diagnostics.
2. **`--max-delete` aborts with exit code `1` and `stats.retryError: true`**:
   In `1.76.0`, exceeding `--max-delete` exits `1` and sets `"retryError": true`
   in the final stats JSON. Matching the `"too many deletes"` / `"Safety abort"`
   diagnostic before retryable heuristics prevents misclassifying a
   deletion-guard abort as `Retryable`.
3. **`--resilient` emits a retryable notice on both transient errors and some
   holds**: On transient listing errors, rclone exits `7` with a generic
   `Bisync critical error:` plus `"Error is retryable without --resync due to
   --resilient mode."`, which is legitimately `Retryable`. It also emits that
   notice on missing `RCLONE_TEST` and missing `filters.txt.md5`, so explicit
   hold diagnostics (`AccessCheckFailed`, `MustResync`, `AuthFailure`,
   `EndpointMismatch`) must always win over the resilient notice.
4. **`--resync-mode path1|path2` implies resync without `--resync`**: Passing
   `--resync-mode path1` or `--resync-mode path2` alone performs initialization
   in `1.76.0` and honors the specified winner preference.
5. **`--password-command` uses RFC4180 CSV `SpaceSepList` quoting and logs
   helper stderr on failure**: Tokens containing spaces or quotes must use CSV
   double-quote escaping (`""`), and rclone logs failing helper stderr verbatim
   at error level, so `rclone-adapter` redacts `--password-command stderr:`
   payloads at the capture boundary.

## Remaining qualification TODO

See [`docs/qualification.md`](qualification.md) for the full pending matrix. In
particular, **Real Google Drive** qualification (`--drive-skip-gdocs`,
`--drive-skip-shortcuts`, shared-parent root IDs, same-remote `Recovery/...`
moves, two separately authenticated accounts, OAuth token refresh with encrypted
`--config` + Keychain `--password-command`, concurrent clients, offline return,
and removable-volume unplug races) remains **TODO**; local tests do not satisfy
real-Drive qualification.
