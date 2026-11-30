//! Read-only archive planning for Review and the worker.

use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
    fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use sync_core::{
    CloudCollection,
    archive::{
        ArchiveCandidate, ArchiveFile, archive_candidate, archive_input_fingerprint,
        archive_suggestion,
    },
    validate_names,
    validation::canonical_case_fold,
};

use crate::{
    RemoteEndpoint, accounts::LockedDrive, archive_transaction::check_archive_paths,
    error::ManagerError, init::archive_excluded, manager::drive_error,
    name_transaction::NameRename,
};

/// The wizard's intent for a top-level folder. A confirmed selection also
/// carries the fingerprint of the files that were checked for archiving.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveChoice {
    pub origin: ArchiveChoiceOrigin,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArchiveChoiceOrigin {
    Suggested,
    UserChosen,
    Declined,
}

impl ArchiveChoice {
    pub fn new(origin: ArchiveChoiceOrigin) -> Self {
        Self {
            origin,
            fingerprint: None,
        }
    }
}

pub type ArchiveChoices = BTreeMap<String, ArchiveChoice>;

/// One suggested folder and the exact inventory fingerprint its dismissal refers to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveSuggestion {
    pub required_bytes: u64,
    pub candidate: ArchiveCandidate,
    pub fingerprint: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveFolderListing {
    pub eligible: Vec<ArchiveCandidate>,
    pub suggestions: Vec<ArchiveSuggestion>,
}

pub(crate) fn list_archive_suggestions(
    root: &Path,
    exclusions: &BTreeSet<String>,
    archived: &BTreeSet<String>,
    now: i64,
    cancelled: impl Fn() -> bool,
) -> Result<Vec<ArchiveSuggestion>, ManagerError> {
    use std::time::{Duration, Instant};

    // Count traversal work, including excluded entries and directories.
    const MAX_VISITS: usize = 250_000;
    const SCAN_TIMEOUT: Duration = Duration::from_secs(10);
    let start = Instant::now();
    let visits = Cell::new(0);
    let stop = || cancelled() || visits.get() >= MAX_VISITS || start.elapsed() >= SCAN_TIMEOUT;
    let visit = || {
        visits.set(visits.get() + 1);
        stop()
    };
    let interrupted = || {
        let message = if cancelled() {
            "The archive suggestion check was canceled."
        } else {
            "There were too many items to check for archive suggestions."
        };
        archive_rejected(message)
    };
    if exclusions
        .iter()
        .any(|pattern| pattern.contains(['[', ']', '{', '}', '\\']) || pattern.contains("***"))
    {
        return Err(archive_rejected(
            "FolderSync couldn’t check archive suggestions with these exclusion patterns.",
        ));
    }
    let inspect_error = |err| archive_rejected(format!("Could not check this folder: {err}."));
    let mut names = BTreeSet::new();
    let mut folders = Vec::new();
    for entry in fs::read_dir(root).map_err(inspect_error)? {
        if visit() {
            return Err(interrupted());
        }
        let entry = entry.map_err(inspect_error)?;
        if let Ok(name) = entry.file_name().into_string() {
            if entry.file_type().map_err(inspect_error)?.is_dir()
                && !archived.contains(&name)
                && !archive_excluded(&format!("{name}/"), exclusions)
                && !name.ends_with(crate::archive_transaction::ARCHIVE_PARTIAL_SUFFIX)
            {
                folders.push(name.clone());
            }
            names.insert(canonical_case_fold(&name));
        }
    }

    folders.sort_unstable();
    let mut result = Vec::new();
    for folder in folders {
        if visit() {
            return Err(interrupted());
        }
        let zip = format!("{folder}.zip");
        if archive_excluded(&zip, exclusions)
            || !validate_names(&[&zip]).is_empty()
            || names.contains(&canonical_case_fold(&zip))
        {
            continue;
        }
        let inputs = match archive_inputs(root, &folder, exclusions, &visit) {
            Ok(inputs) => inputs,
            Err(_) if stop() => return Err(interrupted()),
            // A folder with unsupported entries or unreadable contents is ineligible.
            Err(_) => continue,
        };
        let bytes = inputs
            .files
            .iter()
            .map(|file| file.size)
            .fold(0, u64::saturating_add);
        let latest = inputs.files.iter().map(|file| file.modified_secs).max();
        if let Some(candidate) = latest
            .map(|latest| archive_candidate(folder, inputs.files.len() as u64, bytes, latest, now))
        {
            result.push(ArchiveSuggestion {
                candidate,
                required_bytes: crate::archive_space_required(
                    crate::archive_writer::estimated_zip_size(&inputs.files),
                ),
                fingerprint: archive_input_fingerprint(&inputs.files, bytes),
            });
        }
    }
    if stop() {
        return Err(interrupted());
    }
    Ok(result)
}

pub(crate) fn collection_name(collection: &CloudCollection) -> &str {
    collection
        .display_path
        .rsplit('/')
        .next()
        .unwrap_or_default()
}

pub(crate) fn archive_rejected(cause: impl Into<String>) -> ManagerError {
    ManagerError::PreflightRejected {
        cause: cause.into(),
        next_step:
            "Resolve the issue or remove this archive selection, then review first sync again."
                .into(),
    }
}

pub(crate) fn remote_names(
    remote: &RemoteEndpoint,
    drive: Option<&LockedDrive<'_>>,
    collection: &CloudCollection,
) -> Result<Vec<String>, ManagerError> {
    match remote {
        RemoteEndpoint::LocalDir(root) => local_names(root)
            .map_err(|err| archive_rejected(format!("Could not inspect the destination: {err}."))),
        RemoteEndpoint::DriveRemote { .. } => {
            let drive =
                drive.ok_or_else(|| archive_rejected("The Drive account is unavailable."))?;
            drive
                .request
                .list_sibling_names(&collection.display_path, &drive.runner)
                .map_err(|error| drive_error(error.into()))
        }
        RemoteEndpoint::OtherRemote { .. } => Err(archive_rejected(
            "This destination does not support first sync.",
        )),
    }
}

fn local_names(root: &Path) -> io::Result<Vec<String>> {
    fs::read_dir(root)?
        .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
        .collect()
}

fn check_zip_name(zip: &str, names: &[String], folder: &str) -> Result<(), ManagerError> {
    for name in names {
        // Ignore standalone compatibility findings about existing names. Check
        // portable collisions even when the current volume distinguishes them.
        if validate_names(&[name.as_str(), zip])
            .iter()
            .any(|finding| finding.paths.len() > 1)
        {
            return Err(archive_rejected(format!(
                "`{zip}` conflicts with `{name}` in {folder}."
            )));
        }
    }
    Ok(())
}

pub(crate) fn check_archive_selection(
    root: &Path,
    holding_folder: &Path,
    folder: &str,
    exclusions: &BTreeSet<String>,
    remote_names: &[String],
    cached_local_names: Option<&[String]>,
) -> Result<PathBuf, ManagerError> {
    // The ordinary preview models FolderSync's simple path globs. Advanced
    // rclone syntax is rejected here so an approximate match never decides
    // which files to include in an archive.
    if let Some(pattern) = exclusions
        .iter()
        .find(|pattern| pattern.contains(['[', ']', '{', '}', '\\']) || pattern.contains("***"))
    {
        return Err(archive_rejected(format!(
            "Archive creation cannot verify the exclusion pattern `{pattern}`."
        )));
    }
    let holding_path = check_archive_paths(root, holding_folder, folder)?;
    let zip = format!("{folder}.zip");
    if archive_excluded(&zip, exclusions) {
        return Err(archive_rejected(format!(
            "`{zip}` matches a mapping exclusion and would not sync."
        )));
    }
    if !validate_names(&[&zip]).is_empty() {
        return Err(archive_rejected(format!(
            "The archive name `{zip}` is not supported."
        )));
    }
    if let Some(names) = cached_local_names {
        check_zip_name(&zip, names, "the Mac folder")?;
    } else {
        let names = local_names(root)
            .map_err(|err| archive_rejected(format!("Could not inspect the Mac folder: {err}.")))?;
        check_zip_name(&zip, &names, "the Mac folder")?;
    }
    check_zip_name(&zip, remote_names, "the destination folder")?;
    Ok(holding_path)
}

#[derive(PartialEq, Eq)]
pub(crate) struct ArchiveInputs {
    pub(crate) files: Vec<ArchiveFile>,
    pub(crate) original_bytes: u64,
    pub(crate) original_files: u64,
}

pub(crate) fn archive_inputs(
    root: &Path,
    folder: &str,
    exclusions: &BTreeSet<String>,
    cancelled: &dyn Fn() -> bool,
) -> Result<ArchiveInputs, ManagerError> {
    archive_inputs_with_repairs(
        root,
        folder,
        exclusions,
        &ArchiveNameRepairs::default(),
        cancelled,
    )
}

/// Projects the exact same-parent repairs without changing the Mac's files.
#[derive(Default)]
pub(crate) struct ArchiveNameRepairs<'a>(BTreeMap<&'a str, &'a str>);

impl<'a> ArchiveNameRepairs<'a> {
    pub(crate) fn all(repairs: &'a [NameRename]) -> Self {
        Self(
            repairs
                .iter()
                .map(|repair| {
                    (
                        repair.from.as_str(),
                        repair.to.rsplit('/').next().expect("rename leaf"),
                    )
                })
                .collect(),
        )
    }

    pub(crate) fn for_folder(folder: &str, repairs: &'a [NameRename]) -> Self {
        let prefix = format!("{folder}/");
        Self(
            repairs
                .iter()
                .filter(|repair| repair.from.starts_with(&prefix))
                .map(|repair| {
                    (
                        repair.from.as_str(),
                        repair.to.rsplit('/').next().expect("rename leaf"),
                    )
                })
                .collect(),
        )
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn path(&self, original: String) -> String {
        if self.is_empty() {
            return original;
        }
        let mut repaired = String::with_capacity(original.len());
        let mut end = 0;
        for component in original.split('/') {
            end += component.len();
            if !repaired.is_empty() {
                repaired.push('/');
            }
            repaired.push_str(self.0.get(&original[..end]).copied().unwrap_or(component));
            end += 1;
        }
        repaired
    }
}

pub(crate) fn archive_inputs_with_repairs(
    root: &Path,
    folder: &str,
    exclusions: &BTreeSet<String>,
    repairs: &ArchiveNameRepairs<'_>,
    cancelled: &dyn Fn() -> bool,
) -> Result<ArchiveInputs, ManagerError> {
    fn walk(
        root: &Path,
        device: u64,
        relative: &str,
        exclusions: &BTreeSet<String>,
        repairs: &ArchiveNameRepairs<'_>,
        cancelled: &dyn Fn() -> bool,
        result: &mut ArchiveInputs,
    ) -> io::Result<()> {
        if cancelled() {
            return Err(io::Error::from(io::ErrorKind::Interrupted));
        }
        let path = root.join(relative);
        if !fs::symlink_metadata(&path)?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("`{relative}` is no longer an ordinary folder"),
            ));
        }
        for entry in fs::read_dir(path)? {
            if cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let entry = entry?;
            let name = entry.file_name().into_string().map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "A filename is not valid UTF-8")
            })?;
            let relative = format!("{relative}/{name}");
            let metadata = fs::symlink_metadata(entry.path())?;
            if metadata.dev() != device {
                return Err(io::Error::new(
                    io::ErrorKind::CrossesDevices,
                    format!("`{relative}` crosses onto another volume"),
                ));
            }
            if metadata.is_dir() {
                walk(
                    root, device, &relative, exclusions, repairs, cancelled, result,
                )?;
            } else if metadata.is_file() {
                result.original_files = result.original_files.saturating_add(1);
                result.original_bytes = result.original_bytes.saturating_add(metadata.len());
                let repaired = repairs.path(relative);
                if !archive_excluded(&repaired, exclusions) {
                    result
                        .files
                        .push(ArchiveFile::from_metadata(repaired, &metadata)?);
                }
            } else if !metadata.file_type().is_symlink() || !archive_excluded(&relative, exclusions)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("`{relative}` is a symbolic link or special file"),
                ));
            }
        }
        Ok(())
    }
    let mut inputs = ArchiveInputs {
        files: Vec::new(),
        original_bytes: 0,
        original_files: 0,
    };
    let device = fs::symlink_metadata(root)
        .map_err(|err| archive_rejected(format!("Could not inspect the mapping root: {err}.")))?
        .dev();
    walk(
        root,
        device,
        folder,
        exclusions,
        repairs,
        cancelled,
        &mut inputs,
    )
    .map_err(|err| {
        archive_rejected(format!(
            "Could not inspect the original folder `{folder}`: {err}."
        ))
    })?;
    inputs
        .files
        .sort_unstable_by(|left, right| left.path.cmp(&right.path));
    Ok(inputs)
}

pub(crate) fn check_archive_inputs(
    folder: &str,
    inputs: &ArchiveInputs,
    choice: &ArchiveChoice,
    now: i64,
) -> Result<String, ManagerError> {
    let Some(latest) = inputs.files.iter().map(|file| file.modified_secs).max() else {
        return Err(archive_rejected(format!(
            "`{folder}` has no files to archive after exclusions."
        )));
    };
    if choice.origin == ArchiveChoiceOrigin::Suggested
        && archive_suggestion(
            folder.to_owned(),
            inputs.files.len() as u64,
            inputs.original_bytes,
            latest,
            now,
        )
        .is_none()
    {
        return Err(archive_rejected(format!(
            "`{folder}` no longer meets the archive suggestion requirements."
        )));
    }
    let fingerprint = archive_input_fingerprint(&inputs.files, inputs.original_bytes);
    if choice
        .fingerprint
        .as_ref()
        .is_some_and(|reviewed| reviewed != &fingerprint)
    {
        return Err(archive_rejected(format!(
            "`{folder}` changed since it was reviewed for archiving."
        )));
    }
    Ok(fingerprint)
}

#[cfg(test)]
mod tests {
    use super::check_zip_name;

    #[test]
    fn zip_names_reject_portable_case_and_normalization_collisions() {
        for name in ["Café.zip", "CAFÉ.ZIP", "Cafe\u{301}.zip"] {
            let err = check_zip_name("Café.zip", &[name.to_owned()], "the Mac folder").unwrap_err();
            assert!(err.cause().contains(name));
        }
        assert!(
            check_zip_name("Café.zip", &["unrelated?.zip".to_owned()], "the Mac folder").is_ok()
        );
    }
}
