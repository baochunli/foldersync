# FolderSync

FolderSync is a macOS desktop app that syncs selected Google Drive folders
in both directions. Each Drive folder can sync to a different local folder,
including one on an external disk. Finder shows badges on your mapped folders.

**FolderSync is a prototype. Use only files you have backed up elsewhere.
Start with one small folder.**

[Get started](docs/getting-started.md)

1. Build and install FolderSync on your Mac.
2. Set up a Google OAuth client and a Drive parent folder.
3. Connect your account and sync one small folder.

## Sign, notarize, and update

`packaging/build-app.sh` signs ad hoc by default. Use that build on the Mac
that built it. Each rebuild changes the signature, so expect macOS to ask for
Keychain access again.

1. For distribution, your team's **Account Holder** must create the local
   Developer ID Application certificate. In Xcode, open **Settings → Accounts**
   and select your account and team. Choose **Manage Certificates → + →
   Developer ID Application**. You can also create a certificate signing
   request in Keychain Access and upload it under **Certificates** on the
   Apple Developer site.
   [Apple's certificate instructions](https://developer.apple.com/help/account/certificates/create-developer-id-certificates)
2. Check the signing identity with `security find-identity -v -p codesigning`.
   If it appears only without `-v`, install Apple's
   [Developer ID G2 intermediate certificate](https://www.apple.com/certificateauthority/DeveloperIDG2CA.cer)
   in your login Keychain and check again. Build from the repository root.

   ```sh
   packaging/build-app.sh --sign "Developer ID Application: <Name> (<TEAM_ID>)"
   ```

3. Create the notary profile once. Enter the app-specific password at the
   secure prompt. Never put it on the command line.

   ```sh
   xcrun notarytool store-credentials "foldersync-notary" \
     --apple-id "<apple-id>" --team-id "<TEAM_ID>"
   ```

4. Submit the signed build and staple its ticket.

   ```sh
   packaging/notarize.sh --app target/package/FolderSync.app \
     --keychain-profile foldersync-notary
   ```

| Where the rebuilt app will run | What to do after each rebuild |
| --- | --- |
| The build Mac only, copied with `ditto` | No notarization needed. |
| Another Mac, via AirDrop, download, or a shared drive | Sign with Developer ID and notarize each build. The ticket covers that exact signed build. |

With the same Developer ID signing identity and bundle ID, Keychain
**Always Allow** and the **FolderSync Finder** setting normally carry over.

The install commands ask FolderSync to quit. If prompted, choose **Stop and
quit**. If the app is still running after a minute, installation stops and
leaves the existing app in place. Moving the old bundle to the Trash keeps
leftover files from invalidating the new app’s signature.

```sh
(
  app_process='^/Applications/FolderSync[.]app/Contents/MacOS/'
  if pgrep -f "$app_process" >/dev/null; then
    osascript -e 'ignoring application responses' \
      -e 'quit app "/Applications/FolderSync.app"' -e 'end ignoring' || exit 1
    remaining=60
    while pgrep -f "$app_process" >/dev/null; do
      if [ "$remaining" -eq 0 ]; then
        echo "FolderSync is still running. Quit it and retry the install." >&2
        exit 1
      fi
      sleep 1
      remaining=$((remaining - 1))
    done
  fi
) &&
if [ -e /Applications/FolderSync.app ] || [ -L /Applications/FolderSync.app ]; then
  old_app_dir="$(mktemp -d "$HOME/.Trash/FolderSync-old.XXXXXX")" &&
    mv /Applications/FolderSync.app "$old_app_dir/"
fi &&
  ditto target/package/FolderSync.app /Applications/FolderSync.app
```

See the [release guide](docs/release.md) for interactive credential setup and
the full release checklist.

## Desktop interface (`apps/sync-ui`)

The desktop app uses the live manager by default. It supports Drive account
setup, selective folder sync, automatic scheduling after first sync, run and
recovery inspection, and Finder status badges on mapped folder roots. Set
`FOLDERSYNC_DEMO=1` or pass `--demo` to open the in-memory demo. `sync-cli`
supports Drive account checks and local sync fixtures with an explicit
`--state-dir <dir>`.

In **Preferences**, choose **Bandwidth** to cap uploads and downloads for
syncs that start after the change. Choose **Default recovery folder** to
suggest a local recovery subfolder for each new mapping. You can override the
suggestion in setup.

Use disposable data during prototype qualification. Local fixtures exercise
sync behavior. The owner still needs to qualify real Google Drive OAuth and
transfers, two-account sharing, physical disk unplug behavior, Developer ID
signing and notarization, and the household pilot.
See the [qualification checklist](docs/qualification.md).

- [Household guide](docs/household-guide.md)
- [Pilot, rollback, and maintenance](docs/pilot-and-rollback.md)

The GUI uses NSH 0.6.1 with macOS system sans-serif typography and bundles
Paper Mono for paths, IDs, and logs. Set `FOLDERSYNC_STATE_DIR` for isolated
testing with the live manager. See [Paper Mono](https://github.com/paper-design/paper-mono)
and its [OFL-1.1 license](apps/sync-ui/assets/fonts/OFL.txt).

Overview paths use a single line with a middle ellipsis when space is tight.
The full path remains available in the accessibility label and mapping detail.
Regular scheduling starts after FolderSync verifies a mapping’s first sync.
If both folders already contain files, Review compares their included files.
Matching folders can start syncing without a file transfer. For differences,
you can keep both copies, choose a version, or move files present on only one
side to Recovery. FolderSync saves displaced versions in Recovery.
If you stop the first sync, FolderSync checks the files already copied and
continues with the original folder selection at the next scheduled time.
Large first uploads can span several days because of Google Drive's daily
upload limit. FolderSync shows when it expects to continue. Keep the
destination folder unchanged until the first sync finishes. Use **Run
details** on a run to see what happened and what to do next.

On a watched APFS mapping to a My Drive folder, local edits usually start a
sync about 45 seconds after editing stops, with a five-minute cap if edits
keep coming. FolderSync checks Google Drive about every 90 seconds per account.
Drive edits normally start syncing in about two minutes once Drive reports
them. **Sync all now** queues ready folders immediately. Overview shows when
FolderSync is checking folders and which ones are waiting their turn. Watching
pauses while your Mac sleeps or is offline.
If FolderSync sees local changes during a successful sync, it can queue a
follow-up right away to check those changes.

Safety checks default to 24 hours after each folder's last completed check,
even when live watching is unavailable. Restarting keeps that deadline.
Overdue folders are checked oldest first, a few minutes apart. Daily checks
that come due close together are also spread out. Choose a shorter interval
under **Safety check** in Mapping Detail. Detected changes and manual syncs
can run sooner. Detail shows the latest Google Drive check error when one
occurs.
Overview and Detail show **Change noticed — waiting to sync** when a detected
change is waiting to sync, and the estimated next check or retry otherwise.
Activity shows the queue and why a change-triggered sync started. Checks
that find no changes can skip a full scan. Recent skips appear in the
diagnostics export. Activity omits them and **Last run** keeps its previous
time.

After **Stop**, local and Drive edits wait for the next scheduled continuation,
which checks both folders. For a stopped regular sync, **Sync now** can start
it immediately when the mapping is ready. **Resume** or reconnecting the
expected disk can bring the check forward. Use a mapping’s **Pause** button
to stop its active run and hold that mapping until you resume it. Use
**Pause scheduling** in the sidebar or menu bar to hold automatic runs.
**Sync now** still works for eligible mappings.

For **Network lost**, **Sign-in failed**, or same-name items in a stopped first
sync, see [Troubleshoot a stopped sync](docs/household-guide.md#troubleshoot-a-stopped-sync).

FolderSync runs a full check at least every 24 hours while the mapping is
eligible, including the first automatic check after a restart and any check
with uncertain evidence. **Sync now** requests a full run.

After first sync, use **Change…** under **Recovery locations** in Mapping Detail
while the mapping is idle. If **Change…** is unavailable, the reason appears
below the folder. The next run uses the new local folder. Earlier copies stay
where they were.

Overview and Mapping Detail show reported disk capacity and filesystem.
Use **Change subfolders…** to review a replacement selection. On an established
mapping with files on both sides, you can add exclusions, including suggested
Git, build, and cache folders. Saved exclusions stay in effect until you change
them. After catch-up, FolderSync moves matching Drive files to Recovery and
keeps the copies on this Mac in place.

Accounts supports browser sign-in, import from an explicitly chosen exported
configuration, reconnect, and checking access to the shared parent folder.
Choose **Cancel** in Accounts to stop an in-progress sign-in. Quit also cancels
sign-in as part of controlled shutdown. Both native launchers include the
credential helper.

The wizard lists folders directly inside the selected Drive account's shared
`Data` folder. It explains duplicate and unsupported folder names and lets you
create a new folder with an unused name. **Creating…** appears while Drive
creates the folder. FolderSync selects it when it is ready. Select a folder to
calculate its size and file count before choosing subfolder exclusions.
FolderSync compares that estimate with free space on known volumes and checks
the chosen destination again during setup. Review the first sync before starting it.

FolderSync replaces reserved punctuation and control characters with `-` in
included file and folder names on this Mac. For example, `Meeting 10:30.docx`
becomes `Meeting 10-30.docx`, or `Meeting 10-30 (2).docx` if that name is taken.
The wizard previews changes before **Start first sync**. See completed changes
in Mapping Detail under **Name changes on this Mac**. Rename an affected item
directly in Google Drive if FolderSync flags its name there. To undo a local
rename, change the name by hand. The next sync can change it again.

In **Choose what to include**, review **Suggested exclusions**. Matching Git
data, build outputs, and caches are left out by default. Untick `.git/` to sync
repository history and include it in any ZIPs made during setup. Standalone
`.git` files used by worktrees and submodules stay included under this rule.

Before a first upload to an empty Drive folder, choose **Upload as one archive**
for any included top-level subfolder with files. FolderSync preselects folders with
at least 100 included files and no included file changed in the past 12 months.
Use **Tick all**, **Tick all suggested**, or **Untick all** to change the selection.
Leave folders you edit often as ordinary files to keep syncing individual
changes. **Originals move to** shows the destination, which defaults to
**FolderSync Archived Originals** on the same disk. Choose **Change…** to use
another folder on that disk, outside synced folders and recovery locations.
After first sync, you can move or delete the originals in Finder. Other Macs
receive the same verified ZIPs through ordinary two-way sync.

After setup, open a synced folder's page to see **Archive suggestions** for
top-level folders that meet the same file count and age rule. **Not now** hides
a suggestion until its included files change. Choose **Archive this folder…**
to review the files, size, and destinations before creating a ZIP. FolderSync
moves the Mac originals to **Archived Originals** and the Drive copies to the
mapping's **Recovery** folder.
[Using FolderSync](docs/household-guide.md)

## Development

macOS 14 or later is the first desktop target. The non-UI crates are built in
CI on Linux and macOS. Linux desktop qualification is pending.

Install rustup and the Xcode command-line tools on macOS. Rustup selects the
toolchain in `rust-toolchain.toml` when you run Cargo in this repository.

```sh
scripts/fetch-rclone.sh
cargo test -p sync-core -p sync-manager -p rclone-adapter -p sync-cli
cargo run -p sync-cli -- --help
```

The fetch script verifies a pinned rclone archive and installs its executable
under `.tools/rclone/`. It needs Bash, curl, shasum, and unzip.

Install [NSH 0.6.1](https://nsh.dev/docs/installation/) and use its explicit
path for the desktop app.

```sh
curl -fsSL https://nsh.dev/install.sh | NSH_VERSION=v0.6.1 sh
cd apps/sync-ui
~/.local/bin/nsh build
~/.local/bin/nsh run --target macos
```

See the [scope](docs/scope.md), [engine profile](docs/engine-profile.md),
[state and recovery](docs/state-and-recovery.md),
[qualification](docs/qualification.md), and [release](docs/release.md) notes.
