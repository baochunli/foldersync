# Get started with FolderSync

FolderSync syncs the Google Drive folders you choose with folders on your Mac.
After the first sync, edits and deletions can travel in either direction.
Each mapping can use a different disk, including an external disk. Finder
shows status badges on mapped folders.

**FolderSync is a prototype. Use only files you have backed up elsewhere.
Start with one small folder.**

## Requirements

- macOS 14 or later on Apple silicon (`arm64`) or Intel (`x86_64`). The
  rclone fetch script also supports Linux `x86_64` for development.
- Xcode command-line tools. Install them with `xcode-select --install` if
  needed. These include Git and the platform build tools.
- [rustup](https://rustup.rs/) on your PATH. It selects the pinned Rust
  toolchain when you build in the repository.
- Python 3 on your PATH for the packaging script.
- [NSH 0.6.1](https://nsh.dev/docs/installation/). Use the installer to pin
  that version.

  ```sh
  curl -fsSL https://nsh.dev/install.sh | NSH_VERSION=v0.6.1 sh
  ```

- Free disk space for the Rust toolchain, build files, and app bundle. Plan
  separately for your synced files and recovery copies.

## Build and install

1. Clone the repository from the directory where you want to keep it.

   ```sh
   git clone https://github.com/baochunli/foldersync.git
   cd foldersync
   ```

2. From the checkout, download and verify the pinned sync engine, then
   build the app with its bundled Sky Loop icon.

   ```sh
   scripts/fetch-rclone.sh
   packaging/build-app.sh
   ```

   The build prints `Packaged and verified successfully:` followed by the
   app path, bundle and extension IDs, signing mode, rclone path and
   checksums, and notices. The default app path is
   `target/package/FolderSync.app`.

   The default ad hoc signature works on the Mac that built the app. You
   can build and install it without an Apple account. Each rebuild changes
   the ad hoc signature, so expect macOS to ask for Keychain access again.

3. Install the bundle in Applications and open it. These commands ask
   FolderSync to quit first. If prompted, choose **Stop and quit**. If it
   hasn’t quit after a minute, the install stops before moving anything.
   Wait for FolderSync to exit, then repeat the block. Moving the old bundle
   to the Trash keeps leftover files from invalidating the new signature.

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
     ditto target/package/FolderSync.app /Applications/FolderSync.app &&
     open /Applications/FolderSync.app
   ```

## Google sign-in

You need a desktop OAuth client ID and secret before you can sign in.

1. **Create your own client.** Use the client ID and secret in the app. The
   later CLI qualification steps are optional developer work.
   [Step 1 in the accounts guide](accounts.md#step-1-create-your-own-google-oauth-client)
2. **Use a client shared privately by the repository owner.** Sign in with
   your own Google account. If the client is published and unverified, Google
   shows an unverified-app warning. If you recognize the client, choose
   **Advanced → Go to FolderSync**. The link uses the app name set by the
   owner and may end in `(unsafe)`.
   Google caps unverified access at 100 users over the life of the project.
   The owner can revoke the client, which can interrupt your sync.
   [Google's unverified app limits](https://support.google.com/cloud/answer/7454865)

Keep the client ID and secret private. Never post them publicly or commit
them to Git.

See [If Google sign-in fails](accounts.md#if-google-sign-in-fails) for
help with consent, test users, or expired access.

## Prepare your Google Drive folders

1. In Drive, create a parent folder for your own sync. Keep it separate from
   any disposable folder created for qualification.
2. In the parent, create two folders named `Data` and `Recovery`. Put the
   folders you want to sync directly inside `Data`, such as `Data/Research`.
   FolderSync uses `Recovery` for earlier cloud copies.
3. Open the parent folder. In the browser address bar, copy the value after
   `/folders/` and before any `?` in the URL. For example,
   `https://drive.google.com/drive/folders/<PARENT_ID>` contains
   `<PARENT_ID>`. Use the ID of the parent that contains both folders.

## Connect your account and sync your first folder

1. In **Accounts**, choose **Connect Google Drive…**. Enter an **Account ID**
   such as `personal-drive` and an **Account display name** you'll recognize.
   Fill in **Shared parent folder ID**, **OAuth client ID**, and
   **OAuth client secret**.
2. Choose **Open browser to sign in** and approve access using your Google
   account. Return to FolderSync and wait for **Connected**. If macOS asks
   for access to the FolderSync item in your login Keychain, choose
   **Always Allow**.
3. In **Overview**, choose **Choose a folder…** to start your first mapping.
   Pick one folder from `Data` and a local folder. Connect your external disk
   first if you're using one. Compare the download size with the disk's free
   space. Under **Choose what to include**, clear any subfolders you want to skip.
   Don't map a local folder that another sync client, such as Google Drive
   for Desktop, already manages.

   Once you have a mapping, **Add mapping…** appears in **Overview**. You can
   also choose **Mappings** → **Add mapping…** from the menu bar.
4. Pick where this folder will live on the Mac. The first sync depends on
   what each folder already contains.

   | Where your files are | Destination | Message in Review |
   | --- | --- | --- |
   | On this Mac | An empty folder inside Drive's `Data` | **First sync: upload to the cloud** |
   | In Drive | An empty local folder | **First sync: download from the cloud** |

   If both folders contain files, Review compares the included files by
   content. Matching folders can start syncing without copying files. For
   differences, keep both versions or pick which copy should keep the
   original name. A file on only one side is copied to both folders by
   default. You can move it to Recovery instead. FolderSync saves replaced
   copies in Recovery. Keep both folders unchanged until setup finishes.

   In **Choose what to include**, review **Suggested exclusions**. Matching
   folders such as `.git/`, `build/`, and `.venv/` start checked and are left out
   of sync. Untick `.git/` to keep Git history, including in any ZIPs created
   during setup. Standalone `.git` files used by worktrees or submodules stay
   included under this rule. Use the heading checkbox to change all suggestions.
   Existing mappings keep their saved exclusions until you change them.
   **Review** shows the file count and size of each suggestion still left out.
   Add custom patterns separated by spaces, commas, or new lines with **Add**
   or Return. While FolderSync checks a step, it shows what it is checking and
   pauses step navigation. **Check again** refreshes both folder listings.

   If an included name on this Mac contains reserved punctuation or a control
   character, **Choose what to include** and **Review** preview its replacement.
   Choose **Show all names** to see every change. `Meeting 10:30.docx` becomes
   `Meeting 10-30.docx`, or `Meeting 10-30 (2).docx` if that name is taken.
   If a name is flagged on Drive, rename the item in Google Drive and check again.

   Before a first upload to an empty Drive folder, you can choose **Upload as
   one archive** beside any included top-level subfolder with files. Suggested
   folders start checked. **Tick all** selects all available archives.
   **Tick all suggested** adds the suggestions. FolderSync checks their file
   count and age again in **Review**. **Untick all** clears the selection.
   **Review** marks folders you chose outside the suggestions as **your choice**.
   When an archive is selected, choose **Change…** beside **Originals move to**
   to pick a different folder on the same drive, outside synced folders and
   recovery locations. **Review** shows the same path, and saved drafts keep
   your choice. After first sync, you can move or delete the originals in Finder.
   Leave active folders as ordinary files if you want individual edits to sync.
   After setup, find **Archive suggestions** on the synced folder's page.
   **Not now** hides a suggestion until its included files change. To archive
   an eligible top-level folder later, choose **Archive this folder…**, review
   the destinations, and choose **Archive**.
   [Archiving folders](household-guide.md#archive-folders-during-setup)
5. In **Recovery copies**, review both paths. By default, local recovery uses
   `FolderSyncRecovery/<local-folder-name>` in the mapped folder's parent.
   If you have chosen a **Default recovery folder**, FolderSync suggests a
   subfolder there named after the local folder. If the chosen drive is
   unavailable, FolderSync explains why it is using the usual location.
   Use **Change…** to choose a different local recovery folder outside every
   synced folder. FolderSync warns when the two folders share a drive because
   a drive failure can take both the synced files and their local recovery
   copies. If they use different drives, the check names both. If the recovery
   disk is unavailable, reconnect it and choose **Check again**. Cloud copies
   go under `Recovery/<Drive-folder-ID>` in your Drive parent.
6. In **Review**, check the direction shown and confirm that no other sync
   app manages the local folder. Choose **Start first sync** when the
   checks pass. Keep the destination folder unchanged until the first sync
   finishes. If it stops, choose **Resume first sync** on the mapping to check
   and continue from the files already copied. The first-sync screen shows
   elapsed time, transferred bytes and files, and progress across the whole
   first sync, including files already present. FolderSync starts checking the
   mapping automatically after it verifies the first sync. The default
   deletion limit stops a run that would delete more than 10% of tracked
   files. Check both folders and your backup if a run stops.

   On a watched APFS folder, automatic sync usually starts about 45 seconds
   after editing stops, or after five minutes of continuous edits.
   **Change noticed — waiting to sync** appears while changes are pending.
   Choose **Sync now** to queue the folder immediately.

   FolderSync applies the previewed local name changes when you start first
   sync. Find the old and new names in Mapping Detail under **Name changes on
   this Mac**. To undo a change, rename the item by hand. FolderSync can change
   the name again during the next sync.
7. In macOS **System Settings → General → Login Items & Extensions**, scroll
   to **Extensions** and turn on FolderSync's Finder extension. Recent macOS
   versions list it under **File Providers** as **FolderSync**, not under
   **Finder**. On macOS 14, look under **Privacy & Security → Extensions**.
   You can also enable it in Terminal with
   `pluginkit -e use -i dev.foldersync.app.finder-extension`.
   Then relaunch Finder (hold Option, right-click Finder in the Dock, and
   choose **Relaunch**) and open the parent folder. The badge appears on the
   mapped folder itself.

On a watched APFS mapping to a My Drive folder, local changes usually start
syncing within a minute after editing stops. Google Drive changes normally
start syncing in about two minutes once Drive reports them. Keep FolderSync
running with the Mac awake and online. Transfer time depends on the files and
the connection.

Open Mapping Detail to see watch status, recent check times, and the latest
Google Drive check error. The **Safety check** interval defaults to 24 hours
after the last completed check and applies even when a folder can't be
watched. Restarting keeps the deadline. FolderSync spreads out overdue
checks and daily checks that come due close together. You can choose a
shorter interval in Mapping Detail. Detected changes can sync sooner.

After first sync finishes, open the mapping and choose **Change…** next to
**On this Mac** under **Recovery locations** while the mapping is idle. The
next run uses the new local folder. Earlier copies stay in their original
folder.

## Preferences

- **Bandwidth** caps how fast FolderSync uploads and downloads on this Mac.
  Choose **No limit**, or enter a whole number from 1 to 1000 MiB/s and
  apply it. A MiB is 1,048,576 bytes. The change applies to syncs that
  start afterward. **Activity** shows the cap for the running sync.
  CLI syncs use the same saved limit and `sync-cli status --json` reports it.
- **Default recovery folder** suggests local recovery locations for new
  mappings. Choose an existing folder outside every synced folder. For
  example, choosing `~/Backup` suggests `~/Backup/Chairs` for the local
  folder `Chairs`. If another mapping uses that path, FolderSync suggests
  `Chairs (2)`, `Chairs (3)`, and so on. **Clear** restores the usual
  suggestion. Existing mappings and saved drafts keep their chosen paths.

## Update FolderSync

1. Choose **Quit FolderSync** from the menu bar. Quit stops scheduling
   automatically. If prompted, choose **Stop and quit** to request a clean
   stop. Wait for FolderSync to exit.
2. Update your checkout. From the repository root, run
   `scripts/fetch-rclone.sh` and then `packaging/build-app.sh` again.
3. After the build succeeds, repeat the install block above to move the old
   bundle to the Trash and open the rebuilt app.
4. If macOS asks for Keychain access again, choose **Always Allow**. Check
   your mappings. If scheduling was already paused, choose
   **Resume scheduling** when you're ready.

If you replace the app while it’s running, the next sync check may show
**FolderSync was updated. Restart FolderSync to finish the update.**
Choose **Restart FolderSync**. The old app quits and opens the copy in
Applications. The blocked sync never started, so no recovery is needed.
After restarting, choose **Sync now** or wait for the next scheduled check.

## Uninstall FolderSync

1. Choose **Quit FolderSync**. Turn off **FolderSync Finder** in the same
   System Settings location where you enabled it.
2. Move `/Applications/FolderSync.app` to the Trash. Keep your synced files
   on both sides.
3. To preserve your settings and run history, keep
   `~/Library/Application Support/FolderSync`. If you want to remove the
   state from that location, archive it while the app is closed.
4. If you want to remove the app's credentials, use Keychain Access to locate
   the generic password items in your login Keychain with service
   `dev.foldersync` and account `<install-id>/<account-id>`. Remove only items
   belonging to the installation you're uninstalling.
5. Keep any versions you may need from your local recovery folders and the
   Drive parent's `Recovery` folder. They are separate from the app bundle.

## Where to go next

- [Household guide](household-guide.md#everyday-use) for day-to-day use and
  common fixes.
- [State and recovery](state-and-recovery.md) for logs, recovery copies, and
  interrupted runs.
- [Qualification checklist](qualification.md) for optional developer checks.
