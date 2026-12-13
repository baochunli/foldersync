# Using FolderSync

Use disposable files until the owner completes the [pilot](pilot-and-rollback.md).
A mapping is one Google Drive folder paired with a folder on this Mac.

## Set up your first folder

1. Ask the owner for the desktop OAuth client details and shared parent folder
   ID. In **Accounts**, choose **Connect Google Drive…**. For **Account ID**,
   choose a name for this Mac, such as `personal`. Use 1–128 letters (A–Z or
   a–z), digits, hyphens, or underscores, starting with a letter or digit. Fill in
   the rest of the form and choose **Open browser to sign in**. Use your own
   Google account and wait for **Connected**. Let the owner set up the client
   and sharing first.
2. Choose **Add mapping…** and pick a folder under the shared `Data` folder.
   Compare its estimated size with the free space on the disk you want to use.
   Connect an external disk before selecting a folder on it. After choosing a
   local folder, wait for the disk and free-space checks before continuing.
3. Under **Choose what to include**, clear the subfolders you want to skip.
   **Suggested exclusions** shows matching Git, build, and cache folders with
   their folder count, file count, and size. They start checked and are left
   out. Clear individual checkboxes or use the heading checkbox to change
   them all. You can change your choices when you resume a saved draft.
   In **Pattern (optional)**, separate custom exclusions with spaces, commas,
   or new lines. Choose **Add** or press Return. Use **Remove** beside a
   custom pattern to include matching files again.
   When a step needs a check, FolderSync shows its progress before you continue.
   Review the suggested local location for **Recovery copies** and change it
   if needed. To use the same parent folder for future mappings, set
   **Default recovery folder** in **Preferences**. Leave room for both synced
   files and earlier versions. FolderSync warns when a single drive failure
   could take both folders. A green drive check names the two different drives.
4. Review the first sync. If both folders already contain files, FolderSync
   compares the included files. Matching folders start without copying
   files. For different versions, **Keep both** keeps the Mac filename and
   adds a numbered conflict copy of the Drive version. **Use Drive’s** or
   **Use this Mac’s** saves the displaced version in Recovery. Files on
   just one side default to **Copy to both folders**. Choose **Move to
   Recovery** if you want to take one out of the synced folders.
   Choose **Start first sync** once the setup checks pass. The first-sync screen shows elapsed time,
   transferred bytes and files, and a progress bar. The bar fills as bytes
   transfer when the expected byte total is known. FolderSync can estimate
   time left after two minutes. Keep the destination folder unchanged until
   first sync finishes, and ask others with access to wait before editing it.
   If the estimated first upload exceeds about 750 GB, **Review** explains
   that Google Drive's daily upload limit can spread the upload over several
   days.
5. If you stop after FolderSync saves your choices, choose **Continue folder
   setup** in the wizard. After reopening FolderSync,
   choose **Continue folder setup** on **Overview** or in **Mapping Detail**.
   If the folders changed before setup started, choose **Compare again** in
   the wizard and review the changes.
   For an ordinary upload or download, open the mapping to see when it will continue.
   FolderSync resumes it at the next scheduled time while scheduling is enabled
   and the required disk is connected. Before it resumes, it checks that files
   already on the destination still match the source and that the folder
   selection still matches the original setup. If a check fails, preserve
   both folders and review the paths shown.

### Continue a large first upload

When Google Drive reaches its daily upload limit, the mapping shows
**Paused — Google Drive daily upload limit** and the expected time it can
continue. FolderSync keeps files that already uploaded and tries again 24 hours
after it first saw the limit. Leave FolderSync running, scheduling enabled,
and the required disk connected for it to continue automatically. You can
choose **Continue now** to try sooner. If Drive still blocks uploads, the
mapping pauses again. First-sync progress includes files already verified on
Drive and shows the remaining bytes when the total is known.

[Google Drive upload limits](https://developers.google.com/workspace/drive/api/guides/quotas#upload_and_storage_limits)

### Troubleshoot a stopped sync

- **Network lost** means the sync stopped after losing its connection to
  Google Drive. Restore the connection and leave scheduling enabled for
  FolderSync to check both folders and retry when it can safely continue.
- **Sign-in failed** means Google Drive access needs attention. Reconnect the
  account in **Accounts**, then choose **Resume first sync** for an unfinished
  setup.
- **Google Drive has 2 folders named `ssl` in `a/b`** means both folders have
  the same path relative to the mapped folder. This can happen when a
  connection drops during a first upload and Drive receives a repeated folder
  creation request. FolderSync pauses at the ambiguous path.

To fix duplicates, choose **Open cloud folder** under **Locations** in
**Mapping Detail**. If the button is unavailable, open Google Drive in a
browser and go to the **Cloud folder** path shown there. Go to the parent
named in the message and inspect each same-name item. For duplicate folders,
move the contents you want to keep into one folder.
If file names overlap, give each copy a distinct name before moving it and
verify that you've kept all the contents. Move the redundant folder out of
the mapped tree once it's empty. For duplicate files, rename or move the
copies you want to keep. If you were uploading from this Mac, keep only the
files that match the Mac source at their original paths in the Drive mapping.
Save additional versions in a separate Drive folder outside the mapping.
Check that every reported path is unique, then choose **Resume first sync**.
FolderSync checks what has already copied and reports any remaining duplicates
before continuing.

## File and folder name changes

FolderSync replaces each `:`, `\`, `<`, `>`, `"`, `|`, `?`, `*`, and control
character with `-` in included names inside the mapping on this Mac. The
rest of the name keeps its original spelling, case, and spacing. A name
already in use, including a case or Unicode equivalent, gets a numbered
suffix. For example, `Meeting 10:30.docx` becomes `Meeting 10-30.docx`, or
`Meeting 10-30 (2).docx` if the first name is taken. Existing clashing names
or names that exceed the length limit still need your attention.

During setup, **Show all names** expands the preview. The changes happen when
you choose **Start first sync**. FolderSync also checks names before changing
subfolder selections and before each scheduled or manual sync of an enabled
mapping. A folder rename that would change which items your exclusions cover
is skipped. If a custom pattern uses advanced syntax such as character
classes, review it and change affected names by hand. If a rename fails
during a regular sync, the run continues and FolderSync can retry the item
on the next run. A changed name that has already
synced counts as a deletion of the old name and creation of the new name.
The usual deletion limit still applies.

Open Mapping Detail and look under **Name changes on this Mac**. **Show
details** lists the original and new names and any skipped changes. `sync-cli
init` and `sync-cli run-once` print their new name changes as well. To undo a
rename, change the name by hand. FolderSync can change it again the next time
it checks that folder. If FolderSync flags a name on Drive, rename the item
directly in Google Drive.

## Archive folders during setup

Before a first upload to an empty Drive folder, use **Upload as one archive**
beside any included top-level subfolder with files. FolderSync checks the box
by default for folders with at least 100 included files and no included file
modified in the past 12 months. Other folders start unchecked. The count
applies your exclusions, including suggested Git, build, and cache folders.
Folders with no included files have a disabled checkbox. If the top-level
folder name or the ZIP name it would produce is invalid, rename the top-level
folder and review it again. FolderSync fixes eligible names inside each folder
before making the ZIP. **Review** lists those fixes, and both the ZIP and the
retained originals use the repaired names.

**Tick all** checks every available archive. **Tick all suggested** checks
the suggested archives and keeps your other choices. FolderSync checks those
suggestions against the count and age rule again in **Review**. **Untick all**
clears the included folders’ archive selections. With an archive selected,
choose **Change…** beside **Originals move to** to pick a folder on the same
drive outside all synced folders and recovery locations. Saving a draft keeps
the selection and location. **Review** lists the selected archives, marks
folders outside the suggestions as **your choice**, and shows where the
originals will go. The ZIP keeps the folder’s date and is readable like your
other files.

Leave folders you edit often as ordinary files to keep syncing individual
changes. Once a folder is archived, make future changes in the ZIP for them to
sync. The original kept on the disk is a separate copy.

When you start first sync, FolderSync checks that the disk has room to make
and verify each ZIP while the original is still present. ZIPs contain the
included files. Git repository data is left out by default. Untick `.git/`
under **Suggested exclusions** to include it. Standalone `.git` files used by
worktrees and submodules stay included under this rule. The complete original
moves to the selected location. The default is
**FolderSync Archived Originals** on the same disk. The ZIP takes the
original's place in the mapping and syncs as an ordinary file. First-sync
progress shows ZIP creation before upload and then counts each ZIP as one file
at its on-disk size. Resuming a stopped
transfer reuses the finished ZIPs. Keep the source folders quiet while the
ZIPs are made.

If the holding folder is inaccessible or the ZIP name is already in use,
review the error before starting. If the app stops during a move, reopen
FolderSync with the same disk connected so it can recover the archive before
you resume first sync.

After setup, open the synced folder's page and look under **Archive suggestions**.
FolderSync suggests top-level folders with at least 100 included files and no
included file modified in the past 12 months. It shows the file count, size,
and estimated time saved. Choose **Check for suggestions** to refresh the list
or **Not now** to hide a suggestion until its included files change. Suggestions
leave your files untouched.

### Archive a folder after setup

Sync the folder, open its page, and choose **Archive this folder…**. You can
choose any eligible top-level folder, including one that is too recent or too
small to be suggested. Review the file count, size, newest change, time saved,
and **Archived Originals** location. **Change…** lets you choose another
location on the same disk.
Review compares the space the ZIP needs with the free space on the sync disk
and blocks archiving if it won’t fit.

When you choose **Archive**, FolderSync applies eligible name repairs during
the sync before it creates and verifies the ZIP. It keeps the Mac originals in
**Archived Originals** with the repaired names and puts the matching Drive
copies in the mapping's **Recovery** folder. The ZIP syncs in place of the
included files. Google Docs, shortcuts, and other files outside the archive
stay where they are.
FolderSync stops before archiving a folder when it finds any of these items
inside it on Drive.

Empty folders can remain in Google Drive after the files move. The ZIP is the
synced copy of the archived files.

Keep the folder quiet during the archive. Use **Stop** to stop the operation
and let FolderSync continue at the next scheduled sync or when you choose
**Sync now**. If FolderSync cannot verify a moved file, watch for **Archive needs
review** on the folder's page. **Put the moved files back** returns verified
copies to their available original names.

Open the mapping’s **Archived originals** section to see their sizes and
reveal them in Finder. After the archive finishes, the originals are yours to
move or delete in Finder. Open a ZIP to retrieve an included file.

## Everyday use

- After first sync, a watched APFS mapping starts syncing about 45 seconds
  after local editing stops, or after five minutes of continuous edits.
  FolderSync checks each Google Drive account every 90 seconds. Drive edits
  normally start syncing in about two minutes once Drive reports them.
  Edits and deletions can sync in either direction. Watch status and last
  check times appear in Mapping Detail, and Activity shows what prompted a run.
  **Change noticed — waiting to sync** appears while changes are pending. If
  FolderSync sees a local change during a successful sync, it can queue a
  follow-up right away.
  Watching pauses while the Mac sleeps or is offline.
- **Safety check** in Mapping Detail defaults to 24 hours after a folder's
  last completed check. The same interval applies if changes can't be
  watched. Restarting preserves the deadline, and overdue folders are checked
  a few minutes apart. Daily checks that come due close together are also
  spread out. You can set a shorter interval. Mapping Detail shows watch
  status and the latest Google Drive check error. A skipped check stays in
  diagnostic history. Activity and **Last run** show sync runs. Choose **Run
  details** to see the result of a run.
- Choose **Sync now** for one ready mapping or **Sync all now** in the menu
  bar or Overview to queue every ready mapping. Overview shows **Queued**
  for folders waiting their turn and tells you when FolderSync is checking them.
- Use **Stop** to end the current run. Choose **Force stop** if you need it
  to end sooner. Mapping Detail shows **Stopped** and the next scheduled time
  when one is available. Edits on this Mac or in Drive wait until the mapping
  continues, when FolderSync checks both folders. For a stopped regular sync,
  **Resume** or reconnecting the expected disk can bring the check forward.
  **Sync now** continues an eligible regular sync immediately.
- **Pause scheduling** holds automatic runs on this Mac. An active run can
  finish, and **Sync now** still works for eligible mappings. A mapping's
  **Pause** button stops its active run gracefully and keeps that mapping on
  hold until you choose **Resume**. Use **Resume scheduling** in the sidebar
  to restart automatic runs across this Mac.
- In **Change subfolders…**, choose **Add suggested exclusions** or add your
  own patterns. Saved exclusions stay in effect until you apply a change.
  Choose **Review changes** to see the matched Drive file counts and sizes.
  After catch-up, FolderSync moves those Drive copies
  into Recovery and leaves the copies on this Mac in place. Another Mac may
  move its copies into its own recovery folder on its next successful sync.
  Removing an exclusion from a mapping populated on both sides still requires
  reviewing both folders.
- FolderSync appears in the Dock and app switcher while its window is open.
  Closing the window leaves it running in the menu bar. Choose **Show window**
  from the FolderSync menu bar icon or the **Window** menu (⌘0) to bring it
  to the front. This also restores a minimized or hidden window. If the
  window was on another desktop Space, it comes to your current Space.
  **Quit FolderSync** stops new runs and exits the app. If a
  run is active, **Stop and quit** requests a clean stop. Open FolderSync again
  to continue on schedule. When you plan to eject a disk, pause scheduling and
  wait for the current run to finish first.

With **FolderSync Finder** enabled in System Settings, badges appear on the
mapped folder itself. **Synced** shows the last reported ready status.
**Syncing** means work is queued or in progress. **Needs attention** means
check **Attention**. **Paused** means sync is on hold. **Disk missing** means
check the expected disk. **FolderSync unavailable** means Finder lacks current
status. Open FolderSync to check.

## Routine fixes

Open **Attention** and read **Cause**, **What FolderSync did**, and **Next**
on the card for your folder.

- If you see **Waiting for** followed by your disk’s name, reconnect the disk
  you used during setup and wait for the automatic check. A manual pause or
  recovery hold stays in effect.
- If you see **A different disk named … is connected**, reconnect the original
  disk. If the right disk still shows a folder change or mounts at a new
  location, leave the mapping held and ask the owner.
- If an exclusion change stops during or after a Drive move, open Recovery.
  Choose **Finish excluding** to continue or **Put the moved files back** to
  return the verified copies to Data. The mapping stays held until one of
  these actions succeeds.
- For **Can’t access** messages, check the disk and folder permissions, then
  choose **Check again**. Ask the owner if the check still fails.
- A **Low space** advisory names the mappings on the volume that needs space.
  **Reveal recovery folder** appears when one of those mappings keeps its
  recovery folder on that volume.
- For **Sign-in required**, choose **Reconnect…** in **Accounts** and sign in again
  with the same Google account. If macOS Keychain is locked, unlock your login
  keychain and choose **Check access**. Ask the owner if access still fails.
- On a **Conflicts** card, read the paths and choose **Reveal in
  Finder** or **Run details**. Look next to the original file for numbered copies
  such as `notes.txt.conflict1` and `notes.txt.conflict2`. Keep both copies in a
  separate folder while you compare them. Agree on which content to keep, save
  it under the intended name, then choose **Mark as reviewed**. This clears the
  notice. Ask the owner if you cannot account for both versions.

## Change where recovery copies are kept

After first sync, open the mapping and go to **Recovery locations**. When the
mapping is idle, choose **Change…** next to **On this Mac** and pick a folder on
a connected drive, outside all synced folders. If FolderSync reports a problem
with the new location, it keeps using the existing folder.

The next run uses the new local folder. Earlier copies stay in their original
folder. Choose **Reveal** beside an earlier location to open it in Finder when
the folder is available and contains copies. Recovery copies preserve some
earlier versions, so keep a separate backup of files you can't replace.

## Restore an earlier version

1. Use **Activity** to open the relevant run, or choose **Show recovery copies**
   on its recovery card in **Attention**.
2. Under **Recovery copies from this run**, select the file and choose **Copy to
   inspection folder…**. Pick an existing folder outside all synced folders
   and choose **Copy here**.
3. Open the inspected copy and confirm it is the version you want. Leave the
   live file intact. To bring the recovered version back into sync, use an
   unused filename. Ask the owner to look in the shared Drive `Recovery`
   folder if the version you need is on the cloud side.

## Read run details

Open **Run details** from Overview, Activity, Attention, Recovery, or **Last
run** in Mapping Detail. The page shows the result, when the run took place,
what was copied, affected file paths, and the next step. Open the raw log for
the latest engine messages. **Reveal log in Finder** locates the saved log.
**Copy details** copies the details so you can share them privately with the
owner. They can include file paths.

On macOS, use **Enable notifications** in Preferences and allow the system
prompt. Click a **Run details** notification to open the run it reports.

## When FolderSync asks for recovery

FolderSync asks for recovery when it can't safely continue, such as when an
automatic restart fails or an unexpected interruption damages the saved sync
state. Check **Attention** for the cause and the next action.

The default **Deletion limit** is 10% of tracked files. Even one deletion can
trip it in a small folder. If a run shows **Stopped by deletion limit**, check
what was removed on both sides and ask the owner to review the changes and the
independent backup before resuming. Have the owner review planned bulk
deletions ahead of time.

1. For **Recovery required**, open **Attention** and choose **Start recovery…**
   on the affected mapping. Sync stays on hold during the review.
2. Check the disk and both folder identities. If an earlier sync is still
   running, wait for it to finish and choose **Check again**. If FolderSync
   cannot confirm the process status or the folders fail verification, get
   the owner’s help.
3. Choose **Run details**. Compare both folders with what
   you expected and copy any needed versions to an inspection folder. Preserve
   the live folders, sync state, logs, and recovery copies while investigating.
4. Once you understand the cause and the checklist allows it, choose **Run
   normally and resume**. Choose **Keep paused** if you have finished the
   checklist and want to leave the mapping paused. Leave the recovery hold in
   place when you still need a diagnosis.

For an unexplained stop, repeat sign-in failure, unexpected deletion, or disk
or folder mismatch, use **Preferences** → **Diagnostics** → **Export diagnostics…**
and share the export privately with the owner. It can include folder paths.
