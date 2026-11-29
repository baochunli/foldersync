//! Plans and journals same-directory name repairs for one local mapping.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{CStr, OsStr, OsString},
    fs::{self, File, OpenOptions},
    io,
    os::{
        fd::{FromRawFd, IntoRawFd},
        unix::{ffi::OsStrExt, fs::OpenOptionsExt},
    },
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sync_core::{
    ACCESS_MARKER_FILENAME, MAX_COMPONENT_BYTES, MappingId,
    validation::{canonical_case_fold, is_reserved_filename_character},
};

use crate::{
    ManagerError,
    archive_transaction::{
        ARCHIVE_PARTIAL_SUFFIX, Identity, open_absolute_dir, open_child_dir, path_entry,
        rename_exclusive,
    },
    platform::{
        reject_symlinks_under_root, validate_safe_path_id, write_private_file_atomic_under,
    },
};

#[cfg(test)]
mod tests;

const JOURNAL: &str = "local name rename journal";
const SUMMARY_COUNT: usize = 3;

/// One same-parent name change using relative paths from its rename plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NameRename {
    pub from: String,
    pub to: String,
}

impl NameRename {
    /// Renders the pair without sending embedded control codes to a terminal or view.
    pub fn label(&self) -> String {
        format!("{} → {}", display_path(&self.from), display_path(&self.to))
    }
}

/// A completed pass, including any changes that could not be made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NameRenameBatch {
    pub id: String,
    pub renamed: Vec<NameRename>,
    pub failures: Vec<String>,
}

impl NameRenameBatch {
    pub fn summary(&self) -> String {
        let count = self.renamed.len();
        let skipped = self.failures.len();
        let mut summary = if count == 0 {
            String::new()
        } else {
            let noun = if count == 1 { "item" } else { "items" };
            let pairs = self
                .renamed
                .iter()
                .take(SUMMARY_COUNT)
                .map(NameRename::label)
                .collect::<Vec<_>>()
                .join(", ");
            format!("Renamed {count} {noun}: {pairs}")
        };
        if skipped > 0 {
            if !summary.is_empty() {
                summary.push_str(". ");
            }
            let noun = if skipped == 1 { "name" } else { "names" };
            summary.push_str(&format!("Could not change {skipped} {noun}"));
        }
        summary
    }

    pub fn renames_after_summary(&self) -> &[NameRename] {
        &self.renamed[self.renamed.len().min(SUMMARY_COUNT)..]
    }
}

fn display_path(path: &str) -> String {
    let mut text = String::with_capacity(path.len());
    for ch in path.chars() {
        if ch.is_control() {
            text.extend(ch.escape_debug());
        } else {
            text.push(ch);
        }
    }
    text
}

pub(crate) fn is_excluded(path: &str, is_dir: bool, exclusions: &BTreeSet<String>) -> bool {
    exclusions.iter().any(|pattern| {
        let pattern = pattern.trim();
        if pattern.is_empty() || !supports_filter(pattern) {
            return false;
        }
        if pattern == "*" {
            return true;
        }
        let recursive;
        let glob = if pattern.ends_with('/') {
            recursive = format!("{pattern}**");
            &recursive
        } else {
            pattern
        };
        if !is_dir && matches_filter(glob, path) {
            return true;
        }
        glob.contains("**") && {
            let ancestor_match = path
                .match_indices('/')
                .any(|(i, _)| matches_filter(glob, &path[..=i]));
            ancestor_match || (is_dir && matches_filter(glob, &format!("{path}/")))
        }
    })
}

fn supports_filter(pattern: &str) -> bool {
    !pattern.contains(['[', ']', '{', '}', '\\']) && !pattern.contains("***")
}

fn matches_filter(pattern: &str, path: &str) -> bool {
    match pattern.strip_prefix('/') {
        Some(pattern) => matches_glob(pattern, path),
        None => {
            matches_glob(pattern, path)
                || path
                    .match_indices('/')
                    .any(|(i, _)| matches_glob(pattern, &path[i + 1..]))
        }
    }
}

fn matches_glob(glob: &str, path: &str) -> bool {
    let Some(first) = glob.find(['*', '?']) else {
        return glob == path;
    };
    let last = glob.rfind(['*', '?']).expect("wildcard exists");
    if !path.starts_with(&glob[..first]) || !path.ends_with(&glob[last + 1..]) {
        return false;
    }
    let Some(middle) = path.get(first..path.len() - (glob.len() - last - 1)) else {
        return false;
    };
    let wildcard = &glob[first..=last];
    match wildcard {
        "*" => return !middle.contains('/'),
        "**" => return !middle.contains('\n'),
        "?" => return !middle.contains('/') && middle.chars().count() == 1,
        _ => {}
    }
    let name: Vec<_> = middle.chars().collect();
    let mut accepts = vec![false; name.len() + 1];
    accepts[0] = true;
    let mut tokens = wildcard.chars().peekable();
    while let Some(ch) = tokens.next() {
        if ch == '*' {
            let stop = if tokens.next_if_eq(&'*').is_some() {
                '\n'
            } else {
                '/'
            };
            for (i, &name_ch) in name.iter().enumerate() {
                accepts[i + 1] |= accepts[i] && name_ch != stop;
            }
        } else {
            for (i, &name_ch) in name.iter().enumerate().rev() {
                accepts[i + 1] = accepts[i] && (ch == name_ch || (ch == '?' && name_ch != '/'));
            }
            accepts[0] = false;
        }
    }
    accepts[name.len()]
}

fn filters_supported(filters: &[&BTreeSet<String>]) -> bool {
    filters
        .iter()
        .all(|set| set.iter().all(|pattern| supports_filter(pattern)))
}

fn leaf(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

fn join(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_owned()
    } else {
        format!("{parent}/{name}")
    }
}

fn safe_relative(path: &str) -> bool {
    !path.contains('\0') && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

fn protected(path: &str) -> bool {
    path.split('/').any(|part| {
        part.eq_ignore_ascii_case(ACCESS_MARKER_FILENAME) || part.ends_with(ARCHIVE_PARTIAL_SUFFIX)
    })
}

fn sanitized(name: &str) -> String {
    name.chars()
        .map(|ch| {
            if is_reserved_filename_character(ch) {
                '-'
            } else {
                ch
            }
        })
        .collect()
}

fn numbered(name: &str, is_dir: bool, number: usize) -> String {
    if !is_dir
        && let Some((stem, extension)) = name.rsplit_once('.')
        && !stem.is_empty()
        && !extension.is_empty()
    {
        return format!("{stem} ({number}).{extension}");
    }
    format!("{name} ({number})")
}

fn excluded_under(path: &str, is_dir: bool, filters: &[&BTreeSet<String>]) -> bool {
    filters.iter().any(|set| is_excluded(path, is_dir, set))
}

fn keeps_coverage(before: &str, after: &str, is_dir: bool, filters: &[&BTreeSet<String>]) -> bool {
    filters
        .iter()
        .all(|set| is_excluded(before, is_dir, set) == is_excluded(after, is_dir, set))
}

#[cfg(test)]
fn preview<'a>(
    entries: impl IntoIterator<Item = (&'a str, bool, bool)>,
    exclusions: &BTreeSet<String>,
) -> Vec<NameRename> {
    preview_with_filters(entries, exclusions, None)
}

pub(crate) fn preview_with_filters<'a>(
    entries: impl IntoIterator<Item = (&'a str, bool, bool)>,
    exclusions: &BTreeSet<String>,
    proposed: Option<&BTreeSet<String>>,
) -> Vec<NameRename> {
    plan(entries, &filter_sets(exclusions, proposed)).pairs
}

fn filter_sets<'a>(
    exclusions: &'a BTreeSet<String>,
    proposed: Option<&'a BTreeSet<String>>,
) -> Vec<&'a BTreeSet<String>> {
    let mut sets = vec![exclusions];
    sets.extend(proposed.filter(|set| *set != exclusions));
    sets
}

#[derive(Default)]
struct Plan {
    pairs: Vec<NameRename>,
    failures: Vec<String>,
}

impl Plan {
    fn skip(&mut self, path: &str, reason: &str) {
        self.failures.push(format!(
            "Could not rename `{}`: {reason}",
            display_path(path),
        ));
    }
}

fn plan<'a>(
    entries: impl IntoIterator<Item = (&'a str, bool, bool)>,
    filters: &[&BTreeSet<String>],
) -> Plan {
    let mut entries: Vec<_> = entries.into_iter().collect();
    if !entries.iter().any(|(path, _, ordinary)| {
        *ordinary && leaf(path).1.chars().any(is_reserved_filename_character)
    }) {
        return Plan::default();
    }
    let supported = filters_supported(filters);
    let mut names = BTreeMap::<&str, BTreeMap<String, usize>>::new();
    let mut tree = BTreeMap::new();
    for &(path, is_dir, ordinary) in &entries {
        let (parent, name) = leaf(path);
        *names
            .entry(parent)
            .or_default()
            .entry(canonical_case_fold(name))
            .or_default() += 1;
        tree.insert(path.to_owned(), (is_dir, ordinary));
    }
    entries.sort_unstable_by(|left, right| {
        right
            .0
            .matches('/')
            .count()
            .cmp(&left.0.matches('/').count())
            .then_with(|| left.0.cmp(right.0))
    });

    let mut plan = Plan::default();
    for (path, is_dir, ordinary) in entries {
        let (parent, name) = leaf(path);
        if !ordinary
            || !safe_relative(path)
            || protected(path)
            || !name.chars().any(is_reserved_filename_character)
            || excluded_under(path, is_dir, filters)
        {
            continue;
        }
        if !supported {
            plan.skip(path, "A custom exclusion uses advanced syntax. Rename the item manually after checking the exclusion.");
            continue;
        }
        if name.len() > MAX_COMPONENT_BYTES {
            plan.skip(path, "Shorten the name and remove reserved characters.");
            continue;
        }
        let siblings = names.get_mut(parent).expect("all siblings were recorded");
        if siblings[&canonical_case_fold(name)] > 1 {
            plan.skip(
                path,
                "Resolve the duplicate, case, or Unicode name conflict.",
            );
            continue;
        }
        let clean = sanitized(name);
        let mut candidate = clean.clone();
        let mut number = 2;
        while siblings.contains_key(&canonical_case_fold(&candidate)) {
            candidate = numbered(&clean, is_dir, number);
            number += 1;
        }
        let target = join(parent, &candidate);
        if candidate.len() > MAX_COMPONENT_BYTES {
            plan.skip(
                path,
                "The numbered name would be too long. Shorten the original name.",
            );
            continue;
        }
        if protected(&target) || excluded_under(&target, is_dir, filters) {
            plan.skip(
                path,
                "The new name would be protected or excluded. Choose a name that stays in sync.",
            );
            continue;
        }

        // Child renames have already been applied to the projected tree.
        // Check their final paths as well as untouched descendants.
        let prefix = format!("{path}/");
        let descendants: Vec<_> = if is_dir {
            tree.range(prefix.clone()..)
                .take_while(|(child, _)| child.starts_with(&prefix))
                .map(|(child, kind)| (child.clone(), *kind))
                .collect()
        } else {
            Vec::new()
        };
        if descendants.iter().any(|(child, (dir, ordinary))| {
            protected(child)
                || (*dir && !ordinary)
                || !keeps_coverage(
                    child,
                    &format!("{target}{}", &child[path.len()..]),
                    *dir,
                    filters,
                )
        }) {
            plan.skip(path, "Renaming the folder would affect an excluded or protected item. Review the matching exclusions before renaming it.");
            continue;
        }
        for (child, kind) in descendants {
            tree.insert(format!("{target}{}", &child[path.len()..]), kind);
            tree.remove(&child);
        }
        tree.remove(path);
        tree.insert(target.clone(), (is_dir, ordinary));
        siblings.insert(canonical_case_fold(&candidate), 1);
        plan.pairs.push(NameRename {
            from: path.to_owned(),
            to: target,
        });
    }
    plan
}

struct ScannedEntry {
    id: Identity,
    parent: Identity,
    is_dir: bool,
    ordinary: bool,
}

#[derive(Default)]
struct Scan {
    entries: BTreeMap<String, ScannedEntry>,
    failures: Vec<String>,
}

impl Scan {
    fn defer(&mut self, path: &str, reason: &str) {
        self.failures.push(format!(
            "Could not check `{}` for renames: {reason}",
            display_path(path),
        ));
    }
}

#[derive(Serialize, Deserialize)]
struct Step {
    pair: NameRename,
    id: Identity,
    parent: Identity,
    is_dir: bool,
}

#[derive(Serialize, Deserialize)]
struct Pending {
    id: String,
    root: Identity,
    steps: Vec<Step>,
    failures: Vec<String>,
}

fn start(
    root: &File,
    filters: &[&BTreeSet<String>],
    cancelled: &dyn Fn() -> bool,
) -> Result<Pending, ManagerError> {
    let root_id = identify(root)?;
    let mut listing = Scan::default();
    scan(root, "", root_id.device, &mut listing, filters, cancelled)?;
    let plan = plan(
        listing
            .entries
            .iter()
            .map(|(path, item)| (path.as_str(), item.is_dir, item.ordinary)),
        filters,
    );
    let steps = plan
        .pairs
        .into_iter()
        .map(|pair| {
            let source = &listing.entries[&pair.from];
            Step {
                pair,
                id: source.id,
                parent: source.parent,
                is_dir: source.is_dir,
            }
        })
        .collect();
    listing.failures.extend(plan.failures);
    Ok(Pending {
        id: format!(
            "{:013}-{}",
            chrono::Utc::now().timestamp_millis(),
            uuid::Uuid::new_v4()
        ),
        root: root_id,
        steps,
        failures: listing.failures,
    })
}

fn scan(
    dir: &File,
    relative: &str,
    device: u64,
    listing: &mut Scan,
    filters: &[&BTreeSet<String>],
    cancelled: &dyn Fn() -> bool,
) -> Result<bool, ManagerError> {
    let parent = identify(dir)?;
    let mut complete = true;
    for name in read_names(dir)? {
        if cancelled() {
            return Ok(false);
        }
        let Some(name) = name.to_str() else {
            listing.defer(
                &join(relative, &name.to_string_lossy()),
                "The name is not valid UTF-8. Rename it manually.",
            );
            complete = false;
            continue;
        };
        let path = join(relative, name);
        let item = match path_entry(dir, OsStr::new(name)) {
            Ok(Some(item)) => item,
            Ok(None) => continue,
            Err(error) => {
                listing.defer(&path, &error.cause());
                complete = false;
                continue;
            }
        };
        let id = item.identity();
        let mut ordinary = (item.is_dir || item.is_file) && id.device == device;
        if ordinary && item.is_dir && !protected(&path) {
            let inspected = open_child_dir(dir, OsStr::new(name)).and_then(|child| {
                if identify(&child)? != id {
                    return Err(reject(
                        "The folder changed while its names were being checked.",
                    ));
                }
                scan(&child, &path, device, listing, filters, cancelled)
            });
            ordinary = match inspected {
                Ok(complete) => complete,
                Err(error) => {
                    if !excluded_under(&path, true, filters) {
                        listing.defer(&path, &error.cause());
                    }
                    false
                }
            };
            if !ordinary {
                let prefix = format!("{path}/");
                let incomplete_paths: Vec<_> = listing
                    .entries
                    .range(prefix.clone()..)
                    .take_while(|(child, _)| child.starts_with(&prefix))
                    .map(|(child, _)| child.clone())
                    .collect();
                for child in incomplete_paths {
                    listing.entries.remove(&child);
                }
            }
        }
        listing.entries.insert(
            path,
            ScannedEntry {
                id,
                parent,
                is_dir: item.is_dir,
                ordinary,
            },
        );
    }
    Ok(complete)
}

fn identify(file: &File) -> Result<Identity, ManagerError> {
    Identity::for_file(file)
        .map_err(|error| reject(format!("Could not identify a folder: {error}.")))
}

fn read_names(dir: &File) -> Result<Vec<OsString>, ManagerError> {
    let fd = open_child_dir(dir, OsStr::new("."))?.into_raw_fd();
    // SAFETY: fd is a live directory descriptor, transferred to fdopendir on success.
    let stream = unsafe { libc::fdopendir(fd) };
    if stream.is_null() {
        let error = io::Error::last_os_error();
        // SAFETY: fdopendir failed and did not take ownership.
        drop(unsafe { File::from_raw_fd(fd) });
        return Err(reject(format!("Could not read a folder: {error}.")));
    }
    let mut names = Vec::new();
    loop {
        // SAFETY: All calls are on this thread. Clear and read errno on end-of-stream,
        // and copy the returned name before the next call can overwrite it.
        unsafe {
            #[cfg(target_os = "macos")]
            let errno = libc::__error();
            #[cfg(not(target_os = "macos"))]
            let errno = libc::__errno_location();
            *errno = 0;
            let entry = libc::readdir(stream);
            if entry.is_null() {
                let error = *errno;
                libc::closedir(stream);
                if error != 0 {
                    return Err(reject(format!(
                        "Could not read a folder: {}.",
                        io::Error::from_raw_os_error(error)
                    )));
                }
                break;
            }
            let name = CStr::from_ptr((*entry).d_name.as_ptr()).to_bytes();
            if !matches!(name, b"." | b"..") {
                names.push(OsStr::from_bytes(name).to_os_string());
            }
        }
    }
    Ok(names)
}

fn reject(cause: impl Into<String>) -> ManagerError {
    ManagerError::PreflightRejected {
        cause: cause.into(),
        next_step: "Check the mapping folder and its permissions, then try again.".to_owned(),
    }
}

fn batches_dir(state_dir: &Path, mapping_id: &MappingId) -> Result<PathBuf, ManagerError> {
    validate_safe_path_id("mapping ID", mapping_id.as_str())?;
    let dir = state_dir
        .join("mappings")
        .join(mapping_id.as_str())
        .join("name-renames");
    reject_symlinks_under_root(JOURNAL, state_dir, &dir)
}

fn read_record<T: DeserializeOwned>(
    state_dir: &Path,
    path: &Path,
) -> Result<Option<T>, ManagerError> {
    let path = reject_symlinks_under_root(JOURNAL, state_dir, path)?;
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(reject(format!(
                "Could not open the rename journal: {error}."
            )));
        }
    };
    if !file
        .metadata()
        .map_err(|error| reject(format!("Could not inspect the rename journal: {error}.")))?
        .is_file()
    {
        return Err(reject("The rename journal must be an ordinary file."));
    }
    serde_json::from_reader(file)
        .map(Some)
        .map_err(|error| reject(format!("Could not read the rename journal: {error}.")))
}

fn sync_dir(dir: &File) -> Result<(), ManagerError> {
    dir.sync_all().map_err(|error| {
        reject(format!(
            "Could not flush the renamed path to disk: {error}."
        ))
    })
}

fn save_record(state_dir: &Path, path: &Path, record: &impl Serialize) -> Result<(), ManagerError> {
    let bytes = serde_json::to_vec(record)
        .map_err(|error| reject(format!("Could not prepare the rename journal: {error}.")))?;
    write_private_file_atomic_under(JOURNAL, state_dir, path, &bytes)?;
    // The journal and its newly created ancestors must survive a crash before
    // the first data move, and the history record must precede retiring pending.
    let parent = path.parent().expect("journal has a mapping directory");
    for dir in parent.ancestors().take(4) {
        sync_dir(&open_absolute_dir(dir)?)?;
    }
    Ok(())
}

pub(crate) fn history(
    state_dir: &Path,
    mapping_id: &MappingId,
) -> Result<Vec<NameRenameBatch>, ManagerError> {
    let dir = batches_dir(state_dir, mapping_id)?;
    let paths = match fs::read_dir(dir) {
        Ok(paths) => paths,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(reject(format!("Could not list rename history: {error}."))),
    };
    let mut batches = Vec::new();
    for path in paths {
        let path = path
            .map_err(|error| reject(format!("Could not list rename history: {error}.")))?
            .path();
        let Some(key) = path.file_stem().and_then(OsStr::to_str) else {
            continue;
        };
        if key == "pending" || path.extension() != Some(OsStr::new("json")) {
            continue;
        }
        validate_safe_path_id("rename batch ID", key)?;
        if let Some(batch) = read_record::<NameRenameBatch>(state_dir, &path)? {
            if batch.id != key {
                return Err(reject("The rename history contains a mismatched batch ID."));
            }
            batches.push(batch);
        }
    }
    batches.sort_unstable_by(|left, right| right.id.cmp(&left.id));
    Ok(batches)
}

pub(crate) fn has_pending(state_dir: &Path, mapping_id: &MappingId) -> Result<bool, ManagerError> {
    let path = batches_dir(state_dir, mapping_id)?.join("pending.json");
    Ok(read_record::<Pending>(state_dir, &path)?.is_some())
}

#[cfg(test)]
fn apply(
    root: &Path,
    state_dir: &Path,
    mapping_id: &MappingId,
    exclusions: &BTreeSet<String>,
) -> Result<Option<NameRenameBatch>, ManagerError> {
    apply_with_filters(root, state_dir, mapping_id, exclusions, None, &|| false)
}

/// The caller holds the same per-mapping mutation claim used for sync.
pub(crate) fn apply_with_filters(
    root: &Path,
    state_dir: &Path,
    mapping_id: &MappingId,
    exclusions: &BTreeSet<String>,
    proposed: Option<&BTreeSet<String>>,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<NameRenameBatch>, ManagerError> {
    if cancelled() {
        return Ok(None);
    }
    let dir = batches_dir(state_dir, mapping_id)?;
    let state_root = state_dir.canonicalize().map_err(|error| ManagerError::Io {
        cause: format!("Could not resolve the FolderSync state folder: {error}."),
        next_step: "Check that FolderSync can access its state folder.".to_owned(),
    })?;
    let folder = open_absolute_dir(root)?;
    let mapping_root = root
        .canonicalize()
        .map_err(|error| reject(format!("Could not resolve the mapping folder: {error}.")))?;
    if state_root.starts_with(&mapping_root) || mapping_root.starts_with(&state_root) {
        return Err(reject(
            "FolderSync state cannot overlap the mapping folder.",
        ));
    }
    let active = dir.join("pending.json");
    let filters = filter_sets(exclusions, proposed);
    let pending = match read_record::<Pending>(state_dir, &active)? {
        Some(record) => record,
        None => {
            let record = start(&folder, &filters, cancelled)?;
            if (record.steps.is_empty() && record.failures.is_empty()) || cancelled() {
                return Ok(None);
            }
            save_record(state_dir, &active, &record)?;
            record
        }
    };
    validate_safe_path_id("rename batch ID", &pending.id)?;
    let done = dir.join(format!("{}.json", pending.id));
    if let Some(batch) = read_record::<NameRenameBatch>(state_dir, &done)? {
        if batch.id != pending.id {
            return Err(reject(
                "The rename journal and history batch IDs do not match.",
            ));
        }
        retire(&dir, &active)?;
        return Ok(Some(batch));
    }
    let Some(batch) = finish(root, &folder, &pending, &filters, cancelled)? else {
        return Ok(None);
    };
    save_record(state_dir, &done, &batch)?;
    retire(&dir, &active)?;
    Ok(Some(batch))
}

fn retire(dir: &Path, active: &Path) -> Result<(), ManagerError> {
    fs::remove_file(active).map_err(|error| {
        reject(format!(
            "Could not retire the completed rename journal: {error}."
        ))
    })?;
    sync_dir(&open_absolute_dir(dir)?)
}

fn finish(
    root_path: &Path,
    root: &File,
    pending: &Pending,
    filters: &[&BTreeSet<String>],
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<NameRenameBatch>, ManagerError> {
    if identify(root)? != pending.root {
        return Err(reject(
            "The rename journal belongs to a different mapping folder or disk.",
        ));
    }
    let mut folders = BTreeMap::new();
    for step in &pending.steps {
        let (parent, name) = leaf(&step.pair.from);
        let (target_parent, target_name) = leaf(&step.pair.to);
        if !safe_relative(&step.pair.from)
            || !safe_relative(&step.pair.to)
            || protected(&step.pair.from)
            || protected(&step.pair.to)
            || parent != target_parent
            || !name.chars().any(is_reserved_filename_character)
            || target_name.chars().any(is_reserved_filename_character)
            || target_name.len() > MAX_COMPONENT_BYTES
            || step.id.device != pending.root.device
            || step.parent.device != pending.root.device
        {
            return Err(reject("The rename journal contains an unsafe path."));
        }
        if step.is_dir {
            folders.insert(step.pair.from.as_str(), step);
        }
    }
    let mut batch = NameRenameBatch {
        id: pending.id.clone(),
        renamed: Vec::new(),
        failures: pending.failures.clone(),
    };
    for step in &pending.steps {
        if cancelled() {
            return Ok(None);
        }
        match rename(root_path, root, step, &folders, filters, cancelled) {
            Ok(Some(parent)) => {
                sync_dir(&parent)?;
                batch.renamed.push(step.pair.clone());
            }
            Ok(None) => return Ok(None),
            Err(error) => batch.failures.push(format!(
                "Could not rename `{}`: {}",
                display_path(&step.pair.from),
                error.cause()
            )),
        }
    }
    Ok(Some(batch))
}

fn open_parent(
    root: &File,
    relative: &str,
    folders: &BTreeMap<&str, &Step>,
) -> Result<(File, String), ManagerError> {
    let mut dir = open_child_dir(root, OsStr::new("."))?;
    let mut actual = String::new();
    let mut planned = String::new();
    for name in relative.split('/').filter(|name| !name.is_empty()) {
        planned = join(&planned, name);
        let mut current = name;
        if let Some(step) = folders.get(planned.as_str())
            && !is_source(&dir, name, step)?
        {
            // A prior process may already have renamed this ancestor before
            // completing the journal. Follow its verified object, not its alias.
            current = leaf(&step.pair.to).1;
            if !is_source(&dir, current, step)? {
                return Err(reject("An ancestor folder changed during the rename."));
            }
        }
        dir = open_child_dir(&dir, OsStr::new(current))?;
        if let Some(step) = folders.get(planned.as_str())
            && identify(&dir)? != step.id
        {
            return Err(reject("An ancestor folder changed during the rename."));
        }
        actual = join(&actual, current);
    }
    Ok((dir, actual))
}

fn is_source(dir: &File, name: &str, step: &Step) -> Result<bool, ManagerError> {
    Ok(path_entry(dir, OsStr::new(name))?.is_some_and(|entry| {
        (if step.is_dir {
            entry.is_dir
        } else {
            entry.is_file
        }) && entry.identity() == step.id
    }))
}

fn rename(
    root_path: &Path,
    root: &File,
    step: &Step,
    folders: &BTreeMap<&str, &Step>,
    filters: &[&BTreeSet<String>],
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<File>, ManagerError> {
    let (parent, source) = leaf(&step.pair.from);
    let target = leaf(&step.pair.to).1;
    let (dir, actual) = open_parent(root, parent, folders)?;
    if identify(&dir)? != step.parent {
        return Err(reject(
            "The containing folder changed after names were checked.",
        ));
    }
    let at_source = is_source(&dir, source, step)?;
    if is_source(&dir, target, step)? && !at_source {
        return Ok(Some(dir));
    }
    if !at_source {
        return Err(reject("The item changed after names were checked."));
    }
    if !filters_supported(filters) {
        return Err(reject(
            "A custom exclusion uses advanced syntax. Check the exclusion before renaming the item manually.",
        ));
    }
    let before = join(&actual, source);
    let after = join(&actual, target);
    if excluded_under(&before, step.is_dir, filters) || excluded_under(&after, step.is_dir, filters)
    {
        return Err(reject("The item would cross an exclusion boundary."));
    }
    if step.is_dir && !folder_preserves_coverage(&dir, step, &before, &after, filters, cancelled)? {
        return Err(reject(
            "Renaming the folder would affect an excluded or protected item.",
        ));
    }

    let key = canonical_case_fold(target);
    if read_names(&dir)?.iter().any(|name| {
        name.to_str()
            .is_some_and(|name| canonical_case_fold(name) == key)
    }) {
        return Err(reject("An item already uses the new name."));
    }
    if cancelled() {
        return Ok(None);
    }
    // Re-open the mapping from its bound path after the slower coverage checks.
    // Refuse a moved parent and use its verified descriptor for the rename.
    let current_root = open_absolute_dir(root_path)?;
    if identify(&current_root)? != identify(root)? {
        return Err(reject("The mapping folder changed during the rename."));
    }
    let (dir, current_parent) = open_parent(&current_root, parent, folders)?;
    if identify(&dir)? != step.parent || current_parent != actual {
        return Err(reject("The containing folder changed during the rename."));
    }
    // The exclusive rename closes the exact-destination check-to-use window.
    if !is_source(&dir, source, step)? {
        return Err(reject("The item changed after names were checked."));
    }
    rename_exclusive(&dir, source, &dir, target)?;
    if !is_source(&dir, target, step)? {
        return Err(reject(
            "The item changed during the rename. Inspect the folder before retrying.",
        ));
    }
    Ok(Some(dir))
}

fn folder_preserves_coverage(
    parent: &File,
    step: &Step,
    before: &str,
    after: &str,
    filters: &[&BTreeSet<String>],
    cancelled: &dyn Fn() -> bool,
) -> Result<bool, ManagerError> {
    let folder = open_child_dir(parent, OsStr::new(leaf(before).1))?;
    if identify(&folder)? != step.id {
        return Ok(false);
    }
    let mut listing = Scan::default();
    let complete = scan(
        &folder,
        before,
        step.id.device,
        &mut listing,
        filters,
        cancelled,
    )?;
    Ok(complete
        && listing.failures.is_empty()
        && listing.entries.into_iter().all(|(path, item)| {
            !protected(&path)
                && (!item.is_dir || item.ordinary)
                && keeps_coverage(
                    &path,
                    &format!("{after}{}", &path[before.len()..]),
                    item.is_dir,
                    filters,
                )
        }))
}
