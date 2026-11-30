use rclone_adapter::LsJsonEntry;
use sync_manager::{AdoptionChoice, AdoptionComparison, AdoptionGroup};

fn file(path: &str, size: u64, hash: Option<char>) -> LsJsonEntry {
    serde_json::from_value(serde_json::json!({
        "Path": path,
        "Name": path.rsplit('/').next().unwrap(),
        "Size": size,
        "ModTime": "2020-01-01T00:00:00.000Z",
        "Hashes": hash.map(|character| {
            std::collections::BTreeMap::from([("md5", character.to_string().repeat(32))])
        }).unwrap_or_default(),
    }))
    .unwrap()
}

#[test]
fn checksum_review_counts_each_group_and_keeps_unproven_files_separate() {
    let review = AdoptionComparison::new(
        [
            file("matched", 2, Some('a')),
            file("different", 2, Some('b')),
            file("missing-hash", 2, None),
            file("mac", 5, Some('c')),
            file("RCLONE_TEST", 20, Some('e')),
        ],
        [
            file("matched", 2, Some('a')),
            file("different", 2, Some('d')),
            file("missing-hash", 2, None),
            file("drive", 7, Some('f')),
            file("RCLONE_TEST", 20, Some('e')),
        ],
    )
    .unwrap();
    assert_eq!(review.totals(AdoptionGroup::Identical).files, 1);
    assert_eq!(review.totals(AdoptionGroup::Different).files, 2);
    assert_eq!(review.totals(AdoptionGroup::MacOnly).mac_bytes, 5);
    assert_eq!(review.totals(AdoptionGroup::DriveOnly).drive_bytes, 7);
    assert_eq!(
        review.default_choice("different"),
        Some(AdoptionChoice::KeepBoth)
    );
    assert_eq!(review.default_choice("mac"), Some(AdoptionChoice::Copy));
    assert_eq!(review.default_choice("drive"), Some(AdoptionChoice::Copy));
    assert_eq!(review.mac_download_bytes(&Default::default()).unwrap(), 11);
}

#[test]
fn comparison_fingerprint_detects_a_same_size_and_timestamp_edit() {
    let mac = file("item", 2, Some('a'));
    let first = AdoptionComparison::new([mac.clone()], [file("item", 2, Some('a'))]).unwrap();
    let later = AdoptionComparison::new([mac], [file("item", 2, Some('b'))]).unwrap();
    assert_ne!(first.fingerprint(), later.fingerprint());
}
