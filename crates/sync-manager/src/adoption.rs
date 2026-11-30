//! Checksum comparison and explicit first-sync resolution choices.

use std::collections::{BTreeMap, BTreeSet};

use rclone_adapter::LsJsonEntry;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sync_core::validation::canonical_case_fold;

use crate::ManagerError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AdoptionGroup {
    Identical,
    Different,
    MacOnly,
    DriveOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AdoptionChoice {
    KeepBoth,
    UseDrive,
    UseMac,
    Copy,
    Recovery,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AdoptionTotals {
    pub files: usize,
    pub mac_bytes: u64,
    pub drive_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdoptionDifference {
    pub path: String,
    pub group: AdoptionGroup,
    pub mac_bytes: Option<u64>,
    pub drive_bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdoptionComparison {
    totals: BTreeMap<AdoptionGroup, AdoptionTotals>,
    differences: Vec<AdoptionDifference>,
    fingerprint: String,
    mac: BTreeMap<String, LsJsonEntry>,
    drive: BTreeMap<String, LsJsonEntry>,
}

impl AdoptionComparison {
    pub fn new(
        mac: impl IntoIterator<Item = LsJsonEntry>,
        drive: impl IntoIterator<Item = LsJsonEntry>,
    ) -> Result<Self, ManagerError> {
        let mac = inventory(mac)?;
        let drive = inventory(drive)?;
        let mut hash = Sha256::new();
        serde_json::to_writer(&mut hash, &(&mac, &drive)).map_err(|error| {
            adoption_rejected(format!("Could not record the folder comparison: {error}."))
        })?;
        let mut totals_by_group = BTreeMap::<AdoptionGroup, AdoptionTotals>::new();
        let mut differences = Vec::new();
        let paths: BTreeSet<_> = mac.keys().chain(drive.keys()).collect();
        for path in paths {
            if path == "RCLONE_TEST" {
                continue;
            }
            let left = mac.get(path);
            let right = drive.get(path);
            let group = match (left, right) {
                (Some(left), Some(right)) if same_content(left, right) => AdoptionGroup::Identical,
                (Some(_), Some(_)) => AdoptionGroup::Different,
                (Some(_), None) => AdoptionGroup::MacOnly,
                (None, Some(_)) => AdoptionGroup::DriveOnly,
                (None, None) => unreachable!("paths came from the inventories"),
            };
            let size =
                |entry: &LsJsonEntry| u64::try_from(entry.size).expect("file sizes were validated");
            let mac_bytes = left.map(size);
            let drive_bytes = right.map(size);
            let totals = totals_by_group.entry(group).or_default();
            totals.files += 1;
            totals.mac_bytes = totals
                .mac_bytes
                .saturating_add(mac_bytes.unwrap_or_default());
            totals.drive_bytes = totals
                .drive_bytes
                .saturating_add(drive_bytes.unwrap_or_default());
            if group != AdoptionGroup::Identical {
                differences.push(AdoptionDifference {
                    path: path.clone(),
                    group,
                    mac_bytes,
                    drive_bytes,
                });
            }
        }
        Ok(Self {
            totals: totals_by_group,
            differences,
            fingerprint: format!("{:x}", hash.finalize()),
            mac,
            drive,
        })
    }

    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    pub fn totals(&self, group: AdoptionGroup) -> AdoptionTotals {
        self.totals.get(&group).copied().unwrap_or_default()
    }

    pub fn differences(&self) -> &[AdoptionDifference] {
        &self.differences
    }

    pub(crate) fn bind_to(&mut self, context: impl Serialize) -> Result<(), ManagerError> {
        let mut hash = Sha256::new();
        serde_json::to_writer(&mut hash, &(&self.fingerprint, context)).map_err(|error| {
            adoption_rejected(format!("Could not identify the compared folders: {error}."))
        })?;
        self.fingerprint = format!("{:x}", hash.finalize());
        Ok(())
    }

    pub fn default_choice(&self, path: &str) -> Option<AdoptionChoice> {
        let index = self
            .differences
            .binary_search_by(|row| row.path.as_str().cmp(path))
            .ok()?;
        Some(self.differences[index].default_choice())
    }

    pub fn mac_download_bytes(
        &self,
        choices: &BTreeMap<String, AdoptionChoice>,
    ) -> Result<u64, ManagerError> {
        if choices
            .keys()
            .any(|path| self.default_choice(path).is_none())
        {
            return Err(adoption_rejected("The comparison has changed."));
        }
        self.differences.iter().try_fold(0_u64, |total, row| {
            let choice = choices
                .get(&row.path)
                .copied()
                .unwrap_or_else(|| row.default_choice());
            match (row.group, choice) {
                (AdoptionGroup::Different, AdoptionChoice::KeepBoth | AdoptionChoice::UseDrive)
                | (AdoptionGroup::DriveOnly, AdoptionChoice::Copy) => {
                    Ok(total.saturating_add(row.drive_bytes.unwrap_or_default()))
                }
                (AdoptionGroup::Different, AdoptionChoice::UseMac)
                | (AdoptionGroup::MacOnly, AdoptionChoice::Copy)
                | (AdoptionGroup::MacOnly | AdoptionGroup::DriveOnly, AdoptionChoice::Recovery) => {
                    Ok(total)
                }
                _ => Err(adoption_rejected(format!(
                    "This choice does not apply to {}.",
                    row.path
                ))),
            }
        })
    }
}

impl AdoptionDifference {
    pub fn default_choice(&self) -> AdoptionChoice {
        if self.group == AdoptionGroup::Different {
            AdoptionChoice::KeepBoth
        } else {
            AdoptionChoice::Copy
        }
    }
}

pub(crate) fn inventory(
    files: impl IntoIterator<Item = LsJsonEntry>,
) -> Result<BTreeMap<String, LsJsonEntry>, ManagerError> {
    let mut inventory = BTreeMap::new();
    for entry in files {
        let path = entry.path.clone();
        if entry.is_dir
            || entry.size < 0
            || path.chars().any(char::is_control)
            || path.split('/').any(|part| matches!(part, "" | "." | ".."))
        {
            return Err(adoption_rejected(
                "One file could not be identified safely.",
            ));
        }
        if inventory.insert(path.clone(), entry).is_some() {
            return Err(adoption_rejected(format!(
                "More than one file has the name {path}."
            )));
        }
    }
    Ok(inventory)
}

fn same_content(left: &LsJsonEntry, right: &LsJsonEntry) -> bool {
    left.size == right.size
        && md5(left)
            .zip(md5(right))
            .is_some_and(|(left, right)| left.eq_ignore_ascii_case(right))
}

fn md5(entry: &LsJsonEntry) -> Option<&str> {
    let (_, hash) = entry
        .hashes
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("md5"))?;
    (hash.len() == 32 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())).then_some(hash)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Side {
    Mac,
    Drive,
    MacRecovery,
    DriveRecovery,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Contents {
    pub size: i64,
    pub md5: String,
}

impl Contents {
    pub fn of(file: &LsJsonEntry) -> Result<Self, ManagerError> {
        Ok(Self {
            size: file.size,
            md5: md5(file)
                .ok_or_else(|| {
                    adoption_rejected(format!("A checksum is unavailable for {}.", file.path))
                })?
                .to_ascii_lowercase(),
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Change {
    pub from: Side,
    pub to: Side,
    pub source: String,
    pub target: String,
    pub expected: Contents,
    pub source_id: Option<String>,
    pub literal_move: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Resolution {
    pub changes: Vec<Change>,
    pub expected: BTreeMap<String, Contents>,
}

impl AdoptionComparison {
    pub(crate) fn resolve(
        &self,
        choices: &BTreeMap<String, AdoptionChoice>,
        reserved: &BTreeSet<String>,
    ) -> Result<Resolution, ManagerError> {
        self.mac_download_bytes(choices)?;
        let mut occupied = self
            .mac
            .keys()
            .chain(self.drive.keys())
            .chain(reserved)
            .map(|path| canonical_case_fold(path))
            .collect::<BTreeSet<_>>();
        let mut changes = Vec::new();
        let mut expected = BTreeMap::new();
        for (path, file) in &self.mac {
            if path != sync_core::ACCESS_MARKER_FILENAME {
                expected.insert(path.clone(), Contents::of(file)?);
            }
        }
        for row in &self.differences {
            let path = row.path.as_str();
            let choice = choices
                .get(path)
                .copied()
                .unwrap_or_else(|| row.default_choice());
            let mut record =
                |from, to, source: &str, target: &str, file: &LsJsonEntry, literal_move| {
                    changes.push(Change {
                        from,
                        to,
                        source: source.into(),
                        target: target.into(),
                        expected: Contents::of(file)?,
                        source_id: file.id.clone(),
                        literal_move,
                    });
                    Ok::<_, ManagerError>(())
                };
            match (row.group, choice) {
                (AdoptionGroup::Different, AdoptionChoice::KeepBoth) => {
                    let alternate = (2..=occupied.len().saturating_add(2))
                        .map(|index| format!("{path}.conflict{index}"))
                        .find(|name| !occupied.contains(&canonical_case_fold(name)))
                        .expect("there is at least one unused number");
                    let drive = &self.drive[path];
                    record(Side::Drive, Side::Drive, path, &alternate, drive, true)?;
                    record(Side::Drive, Side::Mac, &alternate, &alternate, drive, false)?;
                    record(Side::Mac, Side::Drive, path, path, &self.mac[path], false)?;
                    expected.insert(alternate.clone(), Contents::of(drive)?);
                    occupied.insert(canonical_case_fold(&alternate));
                }
                (AdoptionGroup::Different, AdoptionChoice::UseDrive) => {
                    record(
                        Side::Mac,
                        Side::MacRecovery,
                        path,
                        path,
                        &self.mac[path],
                        true,
                    )?;
                    let drive = &self.drive[path];
                    record(Side::Drive, Side::Mac, path, path, drive, false)?;
                    expected.insert(path.into(), Contents::of(drive)?);
                }
                (AdoptionGroup::Different, AdoptionChoice::UseMac) => {
                    record(
                        Side::Drive,
                        Side::DriveRecovery,
                        path,
                        path,
                        &self.drive[path],
                        true,
                    )?;
                    record(Side::Mac, Side::Drive, path, path, &self.mac[path], false)?;
                }
                (AdoptionGroup::MacOnly, AdoptionChoice::Copy) => {
                    record(Side::Mac, Side::Drive, path, path, &self.mac[path], false)?;
                }
                (AdoptionGroup::DriveOnly, AdoptionChoice::Copy) => {
                    let drive = &self.drive[path];
                    record(Side::Drive, Side::Mac, path, path, drive, false)?;
                    expected.insert(path.into(), Contents::of(drive)?);
                }
                (AdoptionGroup::MacOnly, AdoptionChoice::Recovery) => {
                    record(
                        Side::Mac,
                        Side::MacRecovery,
                        path,
                        path,
                        &self.mac[path],
                        true,
                    )?;
                    expected.remove(path);
                }
                (AdoptionGroup::DriveOnly, AdoptionChoice::Recovery) => {
                    record(
                        Side::Drive,
                        Side::DriveRecovery,
                        path,
                        path,
                        &self.drive[path],
                        true,
                    )?;
                }
                _ => unreachable!("choices were validated"),
            }
        }
        if let Some(finding) =
            sync_core::validation::validate_names(&expected.keys().collect::<Vec<_>>())
                .into_iter()
                .next()
        {
            return Err(adoption_rejected(finding.cause));
        }
        if let Some(file) = expected.keys().find(|file| {
            file.match_indices('/')
                .any(|(index, _)| expected.contains_key(&file[..index]))
        }) {
            return Err(adoption_rejected(format!(
                "A file blocks the folder needed for {file}."
            )));
        }
        Ok(Resolution { changes, expected })
    }
}

pub(crate) fn adoption_rejected(cause: impl Into<String>) -> ManagerError {
    ManagerError::PreflightRejected {
        cause: cause.into(),
        next_step: "Compare both folders again before starting sync.".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adoption_resolution_rejects_every_choice_with_unverified_contents() {
        let absent: LsJsonEntry = serde_json::from_value(serde_json::json!({
            "Path": "unverified.txt", "Name": "unverified.txt", "Size": 4,
        }))
        .unwrap();
        let mut mac = absent.clone();
        mac.hashes.insert("md5".into(), "a".repeat(32));
        let review = AdoptionComparison::new([mac], [absent]).unwrap();
        for choice in [
            AdoptionChoice::KeepBoth,
            AdoptionChoice::UseMac,
            AdoptionChoice::UseDrive,
        ] {
            let choices = BTreeMap::from([("unverified.txt".into(), choice)]);
            let error = review.resolve(&choices, &BTreeSet::new()).unwrap_err();
            assert!(error.cause().contains("unverified.txt"), "{error:?}");
        }
    }
}
