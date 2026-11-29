use std::cell::Cell;
use std::{fs, os::unix::fs::symlink, path::PathBuf};

use tempfile::TempDir;

use super::*;

fn fixture() -> (TempDir, PathBuf, PathBuf, MappingId) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap().join("data");
    let state = temp.path().canonicalize().unwrap().join("state");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&state).unwrap();
    (temp, root, state, MappingId::new("documents"))
}

#[test]
fn plans_replacements_and_numbered_case_and_unicode_collisions() {
    let paths = [
        "Café-.txt",
        "Cafe\u{301}?.txt",
        "CAFÉ*.txt",
        "All:\\<>\"|?*\t\u{85}.txt",
        "Leading - trailing .txt",
        "Conflicting:case",
        "conflicting:case",
    ];
    let plan = preview(paths.map(|name| (name, false, true)), &BTreeSet::new());
    let destinations: BTreeMap<_, _> = plan.iter().map(|pair| (&*pair.from, &*pair.to)).collect();
    assert_eq!(destinations.len(), 3);
    assert_eq!(
        destinations["All:\\<>\"|?*\t\u{85}.txt"],
        "All----------.txt"
    );
    assert_eq!(destinations["CAFÉ*.txt"], "CAFÉ- (2).txt");
    assert_eq!(destinations["Cafe\u{301}?.txt"], "Cafe\u{301}- (3).txt");
}

#[test]
fn moves_nested_items_and_preserves_exclusions_symlinks_and_history() {
    let (_temp, root, state, mapping) = fixture();
    fs::create_dir(root.join("Notes:2026")).unwrap();
    fs::write(root.join("Notes:2026/Week:1.txt"), "notes").unwrap();
    fs::write(root.join("Notes:2026/skip:me.txt"), "excluded").unwrap();
    symlink("Notes:2026", root.join("link:it")).unwrap();

    let exclusions = BTreeSet::from(["skip:me.txt".into()]);
    let batch = apply(&root, &state, &mapping, &exclusions)
        .unwrap()
        .unwrap();
    assert_eq!(batch.renamed.len(), 2);
    assert_eq!(batch.renamed[0].from, "Notes:2026/Week:1.txt");
    assert_eq!(
        fs::read_to_string(root.join("Notes-2026/Week-1.txt")).unwrap(),
        "notes"
    );
    assert!(root.join("Notes-2026/skip:me.txt").exists());
    assert!(root.join("link:it").is_symlink());
    assert_eq!(history(&state, &mapping).unwrap(), [batch]);
    assert!(
        apply(&root, &state, &mapping, &exclusions)
            .unwrap()
            .is_none()
    );
}

#[test]
fn refuses_state_overlap_through_an_ancestor_alias_in_either_direction() {
    let (temp, root, state, mapping) = fixture();
    let canonical_temp = temp.path().canonicalize().unwrap();
    let alias = if temp.path() == canonical_temp {
        let alias = canonical_temp.join("alias");
        symlink(&canonical_temp, &alias).unwrap();
        alias
    } else {
        // macOS can expose the private temporary directory through /var.
        temp.path().to_owned()
    };
    let nested_state = root.join("nested-state");
    let nested_root = state.join("nested-data");
    fs::create_dir(&nested_state).unwrap();
    fs::create_dir(&nested_root).unwrap();
    for (mapping_root, state_alias) in [
        (&root, alias.join("data/nested-state")),
        (&nested_root, alias.join("state")),
    ] {
        assert!(!state_alias.starts_with(mapping_root));
        assert!(!mapping_root.starts_with(&state_alias));
        let old = mapping_root.join("Work:notes");
        fs::write(&old, "source").unwrap();

        let error = apply(mapping_root, &state_alias, &mapping, &BTreeSet::new()).unwrap_err();
        assert!(error.cause().contains("cannot overlap"));
        assert!(old.is_file());
        assert!(!state_alias.join("mappings").exists());
    }
}

#[test]
fn parent_rename_cannot_change_exclusion_coverage() {
    let entries = [
        ("Leave:out", true, true),
        ("Leave:out/secret", false, true),
        ("Becomes:excluded", true, true),
        ("Becomes:excluded/child", false, true),
        ("Unrelated:folder", true, true),
        ("Explicit:excluded", true, true),
    ];
    let exclusions = BTreeSet::from([
        "/Leave:out/secret".into(),
        "/Becomes-excluded/child".into(),
        "/Explicit:excluded/**".into(),
    ]);
    let plan = preview(entries, &exclusions);
    assert_eq!(plan.len(), 1);
    assert_eq!(plan[0].from, "Unrelated:folder");
}

#[test]
fn preserves_destination_that_appears_after_the_vacancy_check() {
    let (_temp, root, _state, _mapping) = fixture();
    fs::write(root.join("Work:notes"), "source").unwrap();
    let dir = open_absolute_dir(&root).unwrap();
    let exclusions = BTreeSet::new();
    let pending = start(&dir, &[&exclusions], &|| false).unwrap();
    let checks = Cell::new(0);
    let race = || {
        if checks.replace(checks.get() + 1) == 1 {
            fs::write(root.join("Work-notes"), "destination").unwrap();
        }
        false
    };
    let batch = finish(&root, &dir, &pending, &[&exclusions], &race)
        .unwrap()
        .unwrap();
    assert!(batch.renamed.is_empty());
    assert_eq!(batch.failures.len(), 1);
    assert!(batch.failures[0].contains("without replacing existing data"));
    assert!(!batch.failures[0].contains("archive"));
    assert_eq!(
        fs::read_to_string(root.join("Work:notes")).unwrap(),
        "source"
    );
    assert_eq!(
        fs::read_to_string(root.join("Work-notes")).unwrap(),
        "destination"
    );
}

#[test]
fn skips_a_replaced_source_until_a_fresh_pass() {
    let (_temp, root, state, mapping) = fixture();
    fs::write(root.join("Work:notes"), "original").unwrap();
    let exclusions = BTreeSet::new();
    let root_fd = open_absolute_dir(&root).unwrap();
    let journal = batches_dir(&state, &mapping).unwrap().join("pending.json");
    let pending = start(&root_fd, &[&exclusions], &|| false).unwrap();
    save_record(&state, &journal, &pending).unwrap();
    fs::rename(root.join("Work:notes"), root.join("Original")).unwrap();
    fs::write(root.join("Work:notes"), "replacement").unwrap();

    let replay = apply(&root, &state, &mapping, &exclusions)
        .unwrap()
        .unwrap();
    assert_eq!(replay.failures.len(), 1);
    assert!(replay.failures[0].contains("changed"));
    assert!(!root.join("Work-notes").exists());
    assert_eq!(
        fs::read_to_string(root.join("Work:notes")).unwrap(),
        "replacement"
    );
    let next = apply(&root, &state, &mapping, &exclusions)
        .unwrap()
        .unwrap();
    assert_eq!(next.renamed.len(), 1);
    assert_eq!(
        fs::read_to_string(root.join("Original")).unwrap(),
        "original"
    );
    assert_eq!(
        fs::read_to_string(root.join("Work-notes")).unwrap(),
        "replacement"
    );
}

#[test]
fn restart_reconciles_a_renamed_parent_and_child_once() {
    let (_temp, root, state, mapping) = fixture();
    fs::create_dir(root.join("Folder:1")).unwrap();
    fs::write(root.join("Folder:1/Child:1"), "child").unwrap();
    let root_fd = open_absolute_dir(&root).unwrap();
    let exclusions = BTreeSet::new();
    let journal = batches_dir(&state, &mapping).unwrap().join("pending.json");
    let pending = start(&root_fd, &[&exclusions], &|| false).unwrap();
    save_record(&state, &journal, &pending).unwrap();
    assert!(has_pending(&state, &mapping).unwrap());
    let parent = open_child_dir(&root_fd, OsStr::new("Folder:1")).unwrap();
    rename_exclusive(&parent, "Child:1", &parent, "Child-1").unwrap();
    rename_exclusive(&root_fd, "Folder:1", &root_fd, "Folder-1").unwrap();

    let batch = apply(&root, &state, &mapping, &exclusions)
        .unwrap()
        .unwrap();
    assert_eq!(batch.id, pending.id);
    assert_eq!(batch.renamed.len(), 2);
    assert!(batch.failures.is_empty());
    assert_eq!(
        fs::read_to_string(root.join("Folder-1/Child-1")).unwrap(),
        "child"
    );
    assert!(!journal.exists());
    assert!(!has_pending(&state, &mapping).unwrap());
    // Simulate the crash boundary after history commit but before retiring pending.
    save_record(&state, &journal, &pending).unwrap();
    assert_eq!(
        apply(&root, &state, &mapping, &exclusions).unwrap(),
        Some(batch.clone())
    );
    assert_eq!(history(&state, &mapping).unwrap(), [batch]);
    assert!(
        apply(&root, &state, &mapping, &exclusions)
            .unwrap()
            .is_none()
    );
}

#[test]
fn rechecks_new_descendants_and_compares_filter_generations_separately() {
    let (_temp, root, state, mapping) = fixture();
    fs::create_dir(root.join("Folder:1")).unwrap();
    let exclusions = BTreeSet::from(["/Folder:1/secret".into()]);
    let proposed = BTreeSet::from(["/Folder-1/secret".into()]);
    let root_fd = open_absolute_dir(&root).unwrap();
    let journal = batches_dir(&state, &mapping).unwrap().join("pending.json");
    let pending = start(&root_fd, &[&exclusions], &|| false).unwrap();
    save_record(&state, &journal, &pending).unwrap();
    fs::write(root.join("Folder:1/secret"), "excluded").unwrap();

    let batch = apply_with_filters(
        &root,
        &state,
        &mapping,
        &exclusions,
        Some(&proposed),
        &|| false,
    )
    .unwrap()
    .unwrap();
    assert_eq!(batch.failures.len(), 1);
    assert!(batch.failures[0].contains("excluded"));
    assert!(batch.renamed.is_empty());
    assert_eq!(
        fs::read_to_string(root.join("Folder:1/secret")).unwrap(),
        "excluded"
    );
    assert!(!root.join("Folder-1").exists());
}

#[test]
fn preview_compares_the_saved_and_proposed_exclusion_sets_independently() {
    let entries = [("Folder:1", true, true), ("Folder:1/hidden", false, true)];
    let saved = BTreeSet::from(["/Folder:1/hidden".into()]);
    let proposed = BTreeSet::from(["/Folder-1/hidden".into()]);
    assert!(preview_with_filters(entries, &saved, Some(&proposed)).is_empty());
}

#[test]
fn incomplete_scan_leaves_only_the_affected_subtree_deferred() {
    use std::os::unix::fs::PermissionsExt;

    // Root can read any directory regardless of its mode.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let (_temp, root, state, mapping) = fixture();
    let inaccessible = root.join("Outer:folder/Internal:folder");
    fs::create_dir_all(&inaccessible).unwrap();
    fs::write(inaccessible.join("Child:notes"), "inside").unwrap();
    fs::write(root.join("Other:notes"), "outside").unwrap();
    fs::set_permissions(&inaccessible, fs::Permissions::from_mode(0o000)).unwrap();
    let applied = apply(&root, &state, &mapping, &BTreeSet::new());
    fs::set_permissions(&inaccessible, fs::Permissions::from_mode(0o700)).unwrap();
    let batch = applied.unwrap().unwrap();
    assert_eq!(batch.renamed.len(), 1);
    assert_eq!(batch.renamed[0].to, "Other-notes");
    assert_eq!(batch.failures.len(), 2);
    assert!(
        root.join("Outer:folder/Internal:folder/Child:notes")
            .is_file()
    );
}

#[test]
fn preserves_a_pending_batch_on_cancellation_and_escapes_control_characters() {
    let (_temp, root, state, mapping) = fixture();
    fs::write(root.join("A:notes"), "first").unwrap();
    fs::write(root.join("B\nnotes"), "second").unwrap();
    let exclusions = BTreeSet::new();
    let root_fd = open_absolute_dir(&root).unwrap();
    let journal = batches_dir(&state, &mapping).unwrap().join("pending.json");
    let pending = start(&root_fd, &[&exclusions], &|| false).unwrap();
    save_record(&state, &journal, &pending).unwrap();
    let interrupted = finish(&root, &root_fd, &pending, &[&exclusions], &|| {
        root.join("A-notes").exists()
    });
    assert!(interrupted.unwrap().is_none());
    assert!(root.join("B\nnotes").exists());

    let batch = apply(&root, &state, &mapping, &exclusions)
        .unwrap()
        .unwrap();
    assert_eq!(batch.renamed.len(), 2);
    assert!(batch.summary().contains("B\\nnotes → B-notes"));
    assert!(!batch.summary().contains('\n'));
}

#[test]
fn replayed_archive_name_repairs_match_the_reviewed_fingerprint() {
    use crate::archive_setup::{ArchiveNameRepairs, archive_inputs, archive_inputs_with_repairs};
    use sync_core::archive::archive_input_fingerprint;

    let (_temp, root, state, mapping) = fixture();
    let folder = "Finished";
    fs::create_dir_all(root.join("Finished/Reports:2025")).unwrap();
    fs::write(root.join("Finished/Reports:2025/Note:2025.txt"), b"notes").unwrap();
    let exclusions = BTreeSet::new();
    let root_fd = open_absolute_dir(&root).unwrap();
    let pending = start(&root_fd, &[&exclusions], &|| false).unwrap();
    let renames: Vec<_> = pending.steps.iter().map(|step| step.pair.clone()).collect();
    let projected = ArchiveNameRepairs::for_folder(folder, &renames);
    let reviewed =
        archive_inputs_with_repairs(&root, folder, &exclusions, &projected, &|| false).unwrap();
    let journal = batches_dir(&state, &mapping).unwrap().join("pending.json");
    save_record(&state, &journal, &pending).unwrap();
    let fixed_child = root.join("Finished/Reports:2025/Note-2025.txt");
    assert!(
        finish(&root, &root_fd, &pending, &[&exclusions], &|| fixed_child
            .exists())
        .unwrap()
        .is_none()
    );
    assert!(fixed_child.exists());
    assert!(!root.join("Finished.zip").exists());

    let replay = apply(&root, &state, &mapping, &exclusions)
        .unwrap()
        .unwrap();
    assert_eq!(replay.renamed.len(), 2);
    let repaired = archive_inputs(&root, folder, &exclusions, &|| false).unwrap();
    assert_eq!(
        repaired.files[0].path,
        "Finished/Reports-2025/Note-2025.txt"
    );
    assert_eq!(
        archive_input_fingerprint(&repaired.files, repaired.original_bytes),
        archive_input_fingerprint(&reviewed.files, reviewed.original_bytes)
    );
}

#[test]
fn a_file_only_filter_does_not_exclude_a_same_named_directory() {
    let exclusions = BTreeSet::from(["Nested:scope".into(), "/Private:area/**".into()]);
    assert!(is_excluded("Nested:scope", false, &exclusions));
    assert!(!is_excluded("Nested:scope", true, &exclusions));
    assert!(!is_excluded("Nested:scope/child", false, &exclusions));
    assert!(is_excluded("Private:area", true, &exclusions));
    assert!(is_excluded("Private:area/child", false, &exclusions));
}

#[test]
fn reports_an_uncertain_custom_filter_without_moving_items() {
    let (_temp, root, state, mapping) = fixture();
    fs::write(root.join("Work:notes"), "first").unwrap();
    let exclusions = BTreeSet::from(["Work[:]?*".into()]);
    let result = apply(&root, &state, &mapping, &exclusions)
        .unwrap()
        .unwrap();
    assert!(result.renamed.is_empty());
    assert!(result.failures[0].contains("advanced syntax"));
    assert!(root.join("Work:notes").exists());
}
