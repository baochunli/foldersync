//! Local per-device change evidence for automatic sync checks.

use std::path::Path;

use super::MountedVolume;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LocalCheckpoint {
    tree: uuid::Uuid,
    revision: u64,
    pub(crate) journal_id: String,
    pub(crate) event_id: Option<u64>,
}

impl LocalCheckpoint {
    #[cfg(test)]
    pub(crate) fn fixture(tree: uuid::Uuid, revision: u64) -> Self {
        Self {
            tree,
            revision,
            journal_id: "fake-journal".into(),
            event_id: Some(revision),
        }
    }

    pub(crate) fn same_tree(&self, later: &Self) -> bool {
        self.same_watch(later) && self.revision == later.revision
    }

    pub(crate) fn same_watch(&self, later: &Self) -> bool {
        self.tree == later.tree && self.journal_id == later.journal_id
    }
}

pub(crate) trait LocalJournal: Send + Sync {
    fn checkpoint(&self, root: &Path, volume: &MountedVolume) -> Option<LocalCheckpoint>;

    fn live_checkpoint(&self, root: &Path, volume: &MountedVolume) -> Option<LocalCheckpoint> {
        self.checkpoint(root, volume)
    }

    fn set_state_dir(&self, _state_dir: &Path) {}
}

#[cfg(not(target_os = "macos"))]
#[derive(Default)]
pub(crate) struct NativeLocalJournal {}

#[cfg(not(target_os = "macos"))]
impl LocalJournal for NativeLocalJournal {
    fn checkpoint(&self, _root: &Path, _volume: &MountedVolume) -> Option<LocalCheckpoint> {
        None
    }
}

#[cfg(any(target_os = "macos", test))]
use std::{collections::BTreeMap, path::PathBuf};

#[cfg(any(target_os = "macos", test))]
struct WatchedTree {
    instance: uuid::Uuid,
    inode: u64,
    revision: u64,
}

#[cfg(any(target_os = "macos", test))]
struct JournalState {
    id: String,
    lost: bool,
    latest: Option<u64>,
    trees: BTreeMap<PathBuf, WatchedTree>,
    ignored: Option<PathBuf>,
}

#[cfg(any(target_os = "macos", test))]
impl JournalState {
    fn new(id: String) -> Self {
        Self {
            id,
            lost: false,
            latest: None,
            trees: BTreeMap::new(),
            ignored: None,
        }
    }

    fn checkpoint(&mut self, root: &Path, inode: u64) -> Option<LocalCheckpoint> {
        if self.lost {
            return None;
        }
        if self.trees.len() >= 256 && !self.trees.contains_key(root) {
            self.trees.clear();
        }
        let tree = self
            .trees
            .entry(root.to_owned())
            .or_insert_with(|| WatchedTree {
                instance: uuid::Uuid::new_v4(),
                inode,
                revision: 0,
            });
        if tree.inode != inode {
            *tree = WatchedTree {
                instance: uuid::Uuid::new_v4(),
                inode,
                revision: 0,
            };
        }
        Some(LocalCheckpoint {
            tree: tree.instance,
            revision: tree.revision,
            journal_id: self.id.clone(),
            event_id: self.latest,
        })
    }

    fn lose_history(&mut self) {
        self.lost = true;
    }

    fn observe(&mut self, path: Option<&Path>, id: u64, volume_wide: bool) {
        if id != 0 && id != u64::MAX {
            self.latest = Some(self.latest.map_or(id, |known| known.max(id)));
        }
        if let (Some(path), Some(ignored)) = (path, &self.ignored)
            && path.starts_with(ignored)
        {
            return;
        }
        for (root, tree) in &mut self.trees {
            if volume_wide || path.is_none_or(|path| could_overlap(root, path)) {
                tree.revision += 1;
            }
        }
    }
}

#[cfg(any(target_os = "macos", test))]
fn could_overlap(root: &Path, event: &Path) -> bool {
    root.components().zip(event.components()).all(|(a, b)| {
        let a = a.as_os_str().as_encoded_bytes();
        let b = b.as_os_str().as_encoded_bytes();
        // Inexact Unicode spelling is ambiguous on APFS. Treat ancestors and
        // case aliases as relevant even when the bytes differ.
        a.eq_ignore_ascii_case(b) || !a.is_ascii() || !b.is_ascii()
    })
}

#[cfg(target_os = "macos")]
pub(crate) use macos::NativeLocalJournal;

#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use dispatch2::DispatchQueue;
    use objc2_core_foundation::{CFArray, CFString, CFUUID};
    use objc2_core_services::*;
    use std::{
        ffi::{CStr, OsStr, c_char, c_void},
        fs,
        os::unix::{ffi::OsStrExt, fs::MetadataExt},
        path::Component,
        ptr::NonNull,
        sync::{Arc, Mutex, OnceLock, mpsc},
        time::Duration,
    };

    const WAIT: Duration = Duration::from_secs(2);
    type SharedJournal = Mutex<JournalState>;

    struct Request {
        root: PathBuf,
        volume: MountedVolume,
        result: mpsc::SyncSender<Option<LocalCheckpoint>>,
        flush: bool,
    }

    #[derive(Default)]
    pub(crate) struct NativeLocalJournal {
        worker: OnceLock<Option<mpsc::SyncSender<Request>>>,
        state_dir: OnceLock<PathBuf>,
    }

    impl LocalJournal for NativeLocalJournal {
        fn checkpoint(&self, root: &Path, volume: &MountedVolume) -> Option<LocalCheckpoint> {
            self.request(root, volume, true)
        }

        fn live_checkpoint(&self, root: &Path, volume: &MountedVolume) -> Option<LocalCheckpoint> {
            self.request(root, volume, false)
        }

        fn set_state_dir(&self, state_dir: &Path) {
            let _ = self.state_dir.set(state_dir.to_owned());
        }
    }

    impl NativeLocalJournal {
        fn request(
            &self,
            root: &Path,
            volume: &MountedVolume,
            flush: bool,
        ) -> Option<LocalCheckpoint> {
            if !volume.filesystem.eq_ignore_ascii_case("apfs") {
                return None;
            }
            let worker = self
                .worker
                .get_or_init(|| {
                    let state_dir = self.state_dir.clone().into_inner();
                    let (tx, rx) = mpsc::sync_channel::<Request>(1);
                    std::thread::Builder::new()
                        .name("foldersync-fsevents".into())
                        .spawn(move || {
                            let mut streams = BTreeMap::new();
                            while let Ok(request) = rx.recv() {
                                let answer = checkpoint(
                                    &mut streams,
                                    &request.root,
                                    &request.volume,
                                    state_dir.as_deref(),
                                    request.flush,
                                );
                                let _ = request.result.send(answer);
                            }
                        })
                        .ok()?;
                    Some(tx)
                })
                .as_ref()?;
            let (result, answer) = mpsc::sync_channel(1);
            let request = Request {
                root: root.to_owned(),
                volume: volume.clone(),
                result,
                flush,
            };
            // A stalled native worker can retain at most one queued check.
            worker.try_send(request).ok()?;
            answer.recv_timeout(WAIT).ok().flatten()
        }
    }

    pub(super) fn state_ignore_prefix(
        path: &Path,
        volume: &MountedVolume,
        device: u64,
    ) -> Option<PathBuf> {
        let path = fs::canonicalize(path).ok()?;
        let metadata = fs::metadata(&path).ok()?;
        if metadata.dev() != device {
            return None;
        }
        let relative = path
            .strip_prefix(&volume.mount_path)
            .or_else(|_| path.strip_prefix(volume.binding_mount(&path)))
            .ok()?;
        (!relative.as_os_str().is_empty()).then(|| relative.to_owned())
    }

    fn checkpoint(
        streams: &mut BTreeMap<libc::dev_t, Stream>,
        root: &Path,
        volume: &MountedVolume,
        state_dir: Option<&Path>,
        flush: bool,
    ) -> Option<LocalCheckpoint> {
        let root = fs::canonicalize(root).ok()?;
        let identity = fs::metadata(&root).ok()?;
        let device = identity.dev().try_into().ok()?;
        let relative = root
            .strip_prefix(&volume.mount_path)
            .or_else(|_| root.strip_prefix(volume.binding_mount(&root)))
            .ok()?;
        if relative.as_os_str().is_empty() {
            return None;
        }
        let projected = volume.mount_path.join(relative);
        let projected_identity = fs::metadata(&projected).ok()?;
        if identity.dev() != projected_identity.dev()
            || identity.ino() != projected_identity.ino()
            || super::super::volume::has_nested_mount(&root, &projected)
        {
            return None;
        }

        // SAFETY: device is the verified root's current stat device.
        let uuid = unsafe { FSEventsCopyUUIDForDevice(device) }?;
        let journal_id = CFUUID::new_string(None, Some(&uuid))?.to_string();
        let fresh = streams.get(&device).is_none_or(|stream| {
            let state = stream
                .state
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            state.lost || state.id != journal_id || stream.volume != volume.identity.stable_id
        });
        if fresh {
            streams.remove(&device);
            if streams.len() >= 32 {
                streams.clear();
            }
            let ignored =
                state_dir.and_then(|path| state_ignore_prefix(path, volume, identity.dev()));
            streams.insert(
                device,
                Stream::start(
                    device,
                    journal_id,
                    volume.identity.stable_id.clone(),
                    ignored,
                )?,
            );
        }
        let stream = streams.get(&device)?;
        let point = stream
            .state
            .lock()
            .ok()?
            .checkpoint(relative, identity.ino())?;
        if !flush {
            return Some(point);
        }
        // This worker owns the stream and is distinct from its callback queue.
        // The caller times out to unknown without blocking the manager mutex.
        unsafe { FSEventStreamFlushSync(stream.raw) };
        stream
            .state
            .lock()
            .ok()?
            .checkpoint(relative, identity.ino())
    }

    struct Stream {
        raw: FSEventStreamRef,
        state: Arc<SharedJournal>,
        volume: String,
    }

    impl Stream {
        fn start(
            device: libc::dev_t,
            journal: String,
            volume: String,
            ignored: Option<PathBuf>,
        ) -> Option<Self> {
            let mut journal = JournalState::new(journal);
            journal.ignored = ignored;
            let state = Arc::new(Mutex::new(journal));
            let mut context = FSEventStreamContext {
                version: 0,
                info: Arc::as_ptr(&state).cast_mut().cast(),
                retain: Some(retain_state),
                release: Some(release_state),
                copyDescription: None,
            };
            // Relative-to-device streams accept one path. The empty path
            // watches the whole device, including aliases outside a mapping.
            let paths = CFArray::from_retained_objects(&[CFString::from_str("")]);
            let queue = DispatchQueue::new("dev.foldersync.fsevents", None);
            // SAFETY: the context is retained by the stream, the array contains
            // one CFString, and the callback uses the matching raw path format.
            let raw = unsafe {
                FSEventStreamCreateRelativeToDevice(
                    None,
                    Some(events),
                    &mut context,
                    device,
                    paths.as_opaque(),
                    kFSEventStreamEventIdSinceNow,
                    0.1,
                    kFSEventStreamCreateFlagWatchRoot | kFSEventStreamCreateFlagFileEvents,
                )
            };
            if raw.is_null() {
                return None;
            }
            // SAFETY: this thread exclusively owns this non-null stream.
            unsafe {
                FSEventStreamSetDispatchQueue(raw, Some(&queue));
                if !FSEventStreamStart(raw) {
                    FSEventStreamInvalidate(raw);
                    FSEventStreamRelease(raw);
                    return None;
                }
            }
            Some(Self { raw, state, volume })
        }
    }

    impl Drop for Stream {
        fn drop(&mut self) {
            // SAFETY: this is the unique owner of an active stream.
            unsafe {
                FSEventStreamStop(self.raw);
                FSEventStreamInvalidate(self.raw);
                FSEventStreamRelease(self.raw);
            }
        }
    }

    unsafe extern "C-unwind" fn retain_state(info: *const c_void) -> *const c_void {
        // SAFETY: the pointer was borrowed from Arc::as_ptr during stream creation.
        unsafe { Arc::<SharedJournal>::increment_strong_count(info.cast()) };
        info
    }

    unsafe extern "C-unwind" fn release_state(info: *const c_void) {
        // SAFETY: the stream balances this release with the retain callback.
        unsafe { Arc::<SharedJournal>::decrement_strong_count(info.cast()) };
    }

    unsafe extern "C-unwind" fn events(
        _stream: ConstFSEventStreamRef,
        info: *mut c_void,
        count: usize,
        paths: NonNull<c_void>,
        flags: NonNull<FSEventStreamEventFlags>,
        ids: NonNull<FSEventStreamEventId>,
    ) {
        // SAFETY: FSEvents lends these count-element arrays until this callback
        // returns and the stream retains the context for the callback lifetime.
        let (state, paths, flags, ids) = unsafe {
            (
                &*info.cast::<SharedJournal>(),
                std::slice::from_raw_parts(paths.as_ptr().cast::<*const c_char>(), count),
                std::slice::from_raw_parts(flags.as_ptr(), count),
                std::slice::from_raw_parts(ids.as_ptr(), count),
            )
        };
        let Ok(mut state) = state.lock() else {
            return;
        };
        for ((&path, &flag), &id) in paths.iter().zip(flags).zip(ids) {
            let loss = kFSEventStreamEventFlagMustScanSubDirs
                | kFSEventStreamEventFlagUserDropped
                | kFSEventStreamEventFlagKernelDropped
                | kFSEventStreamEventFlagEventIdsWrapped
                | kFSEventStreamEventFlagRootChanged
                | kFSEventStreamEventFlagMount
                | kFSEventStreamEventFlagUnmount;
            if flag & loss != 0 {
                state.lose_history();
                return;
            }
            if flag & kFSEventStreamEventFlagHistoryDone != 0 {
                continue;
            }
            let path = (!path.is_null())
                .then(|| {
                    // SAFETY: callback paths are NUL-terminated by FSEvents.
                    let bytes = unsafe { CStr::from_ptr(path) }.to_bytes();
                    let path = Path::new(OsStr::from_bytes(bytes));
                    path.strip_prefix("/").unwrap_or(path)
                })
                .filter(|path| {
                    path.components()
                        .all(|part| matches!(part, Component::Normal(_)))
                });
            state.observe(path, id, event_is_volume_wide(flag));
        }
    }

    pub(super) fn event_is_volume_wide(flag: FSEventStreamEventFlags) -> bool {
        // FSEvents delivers the source and destination paths of a rename.
        // Hardlinks can also change an inode reachable from a different path.
        flag & (kFSEventStreamEventFlagItemIsHardlink | kFSEventStreamEventFlagItemIsLastHardlink)
            != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fake_journal_tracks_relevant_changes_without_acknowledging_post_fence_edits() {
        let mut journal = JournalState::new("journal".into());
        let root = Path::new("Users/Person/Mapped");
        let fence = journal.checkpoint(root, 7).unwrap();
        assert!(fence.event_id.is_none());
        journal.observe(Some(Path::new("Users/Person/Sibling/a")), 20, false);
        let clean = journal.checkpoint(root, 7).unwrap();
        assert!(fence.same_tree(&clean));
        assert_eq!(clean.event_id, Some(20));
        journal.observe(Some(Path::new("users/Person/mapped/new")), 21, false);
        assert!(!fence.same_tree(&journal.checkpoint(root, 7).unwrap()));
    }

    #[test]
    fn private_state_events_do_not_dirty_even_with_an_ambiguous_hardlink_flag() {
        let mut journal = JournalState::new("journal".into());
        journal.ignored = Some("app-state".into());
        let root = Path::new("Mapped");
        let point = journal.checkpoint(root, 7).unwrap();
        journal.observe(Some(Path::new("app-state/runs/output.ndjson")), 21, true);
        assert!(point.same_tree(&journal.checkpoint(root, 7).unwrap()));
        journal.observe(Some(Path::new("Mapped/from-bisync")), 22, false);
        assert!(!point.same_tree(&journal.checkpoint(root, 7).unwrap()));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn review2_ignores_canonical_state_events_when_state_uses_an_alias() {
        use std::{
            fs,
            os::unix::fs::{MetadataExt, symlink},
        };

        let scratch = tempfile::tempdir().unwrap();
        let mount = fs::canonicalize(scratch.path()).unwrap();
        let state_dir = mount.join("private/state");
        fs::create_dir_all(&state_dir).unwrap();
        symlink(mount.join("private"), mount.join("alias")).unwrap();
        let volume = MountedVolume {
            identity: sync_core::VolumeIdentity::new(sync_core::VolumeKind::Internal, "fixture"),
            mount_path: mount.clone(),
            display_name: "Fixture".into(),
            filesystem: "apfs".into(),
            space: super::super::DiskSpaceInfo {
                free_bytes: 0,
                total_bytes: 0,
            },
        };
        let mut journal = JournalState::new("journal".into());
        journal.ignored = macos::state_ignore_prefix(
            &mount.join("alias/state"),
            &volume,
            fs::metadata(&mount).unwrap().dev(),
        );
        let mapping = Path::new("Mapped");
        let fence = journal.checkpoint(mapping, 7).unwrap();
        journal.observe(
            Some(Path::new("private/state/runs/output.ndjson")),
            21,
            true,
        );
        assert!(fence.same_tree(&journal.checkpoint(mapping, 7).unwrap()));
        journal.observe(Some(Path::new("elsewhere/hardlink")), 22, true);
        assert!(!fence.same_tree(&journal.checkpoint(mapping, 7).unwrap()));
    }

    #[test]
    fn fake_journal_invalidates_for_root_replacement_loss_or_new_session() {
        let mut journal = JournalState::new("journal".into());
        let root = Path::new("Mapped");
        let before = journal.checkpoint(root, 7).unwrap();
        assert!(!before.same_tree(&journal.checkpoint(root, 8).unwrap()));
        journal.lose_history();
        assert!(journal.checkpoint(root, 7).is_none());
        let mut restarted = JournalState::new("journal".into());
        assert!(!before.same_tree(&restarted.checkpoint(root, 7).unwrap()));
    }

    #[test]
    fn ambiguous_unicode_and_outside_hardlinks_are_conservative() {
        let mut journal = JournalState::new("journal".into());
        let root = Path::new("Data/Café");
        let fence = journal.checkpoint(root, 7).unwrap();
        journal.observe(Some(Path::new("Data/Cafe/file")), 25, false);
        let after_alias = journal.checkpoint(root, 7).unwrap();
        assert!(!fence.same_tree(&after_alias));
        journal.observe(Some(Path::new("Unrelated/rename")), 26, true);
        assert!(!after_alias.same_tree(&journal.checkpoint(root, 7).unwrap()));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn item_renames_only_dirty_the_affected_tree() {
        use objc2_core_services::{
            kFSEventStreamEventFlagItemIsHardlink, kFSEventStreamEventFlagItemRenamed,
        };
        let root = Path::new("Users/Person/Mapped");
        let mut journal = JournalState::new("journal".into());
        let rename = macos::event_is_volume_wide(kFSEventStreamEventFlagItemRenamed);
        let fence = journal.checkpoint(root, 7).unwrap();
        journal.observe(Some(Path::new("Users/Person/Sibling/a")), 25, rename);
        journal.observe(
            Some(Path::new(
                "Users/Person/Library/Application Support/FolderSync/runs/output.ndjson",
            )),
            26,
            rename,
        );
        assert!(fence.same_tree(&journal.checkpoint(root, 7).unwrap()));

        for (index, path) in [
            "Users/Person/Mapped/item",
            "Users/Person/Mapped",
            "Users/Person",
        ]
        .iter()
        .enumerate()
        {
            let before = journal.checkpoint(root, 7).unwrap();
            journal.observe(Some(Path::new(path)), 27 + index as u64, rename);
            assert!(
                !before.same_tree(&journal.checkpoint(root, 7).unwrap()),
                "{path}"
            );
        }
        assert!(macos::event_is_volume_wide(
            kFSEventStreamEventFlagItemRenamed | kFSEventStreamEventFlagItemIsHardlink
        ));
    }
}
