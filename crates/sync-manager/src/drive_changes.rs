//! Bounded, read-only Google Drive change observations.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

use rclone_adapter::{ProcessControl, ProcessError};
use serde::{Deserialize, de::DeserializeOwned};
use sync_core::MappingId;
use ureq::http::{HeaderValue, header};
use zeroize::Zeroizing;

const GOOGLE_DRIVE: &str = "https://www.googleapis.com";
const FOLDER_MIME: &str = "application/vnd.google-apps.folder";
const MAX_PAGE_BYTES: u64 = 512 * 1024;
const MAX_PAGES: usize = 12;
const MAX_CURSOR_BYTES: usize = 4096;
const HTTP_TIMEOUT: Duration = Duration::from_secs(4);
const POLL_BUDGET: Duration = Duration::from_secs(12);
const CHANGE_FIELDS: &str = concat!(
    "nextPageToken,newStartPageToken,",
    "changes(changeType,driveId,fileId,removed,file(id,name,mimeType,parents,trashed,driveId,",
    "shortcutDetails(targetId,targetMimeType)))"
);

// Wire diagnostics can contain credentials or page cursors. Keep raw protocol
// logging compiled out even if RUST_LOG enables it.
const _: () = assert!((log::STATIC_MAX_LEVEL as usize) <= (log::LevelFilter::Info as usize));

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FeedError {
    Unavailable,
    InvalidCursor(u16),
    Http(u16),
    Transport,
    Response,
    TokenRead,
    TokenRefresh,
    Unauthorized,
    Forbidden,
    NotFound,
    RateLimited,
    Unsupported,
    Budget,
    Cancelled,
}

impl FeedError {
    pub(crate) fn diagnostic(&self) -> (&'static str, Option<u16>, &'static str) {
        match *self {
            Self::Unauthorized => (
                "unauthorized",
                Some(401),
                "Google Drive authorization for change checks failed.",
            ),
            Self::Forbidden => (
                "forbidden",
                Some(403),
                "Google Drive denied access to change checks.",
            ),
            Self::NotFound => (
                "not_found",
                Some(404),
                "The watched Google Drive folder could not be found.",
            ),
            Self::RateLimited => (
                "rate_limited",
                Some(429),
                "Google Drive is limiting change checks.",
            ),
            Self::Budget => (
                "budget",
                None,
                "The Google Drive change check exceeded its limit.",
            ),
            Self::Cancelled => (
                "cancelled",
                None,
                "The Google Drive change check was interrupted.",
            ),
            Self::InvalidCursor(status) => (
                "invalid_cursor",
                Some(status),
                "Google Drive rejected the saved change checkpoint.",
            ),
            Self::Unsupported => (
                "unsupported",
                None,
                "Google Drive changes can't be watched for shared drives.",
            ),
            Self::Unavailable => (
                "unavailable",
                None,
                "The Google Drive change check could not be completed.",
            ),
            Self::Http(status) => (
                "http",
                Some(status),
                "Google Drive returned an error during the change check.",
            ),
            Self::Transport => (
                "transport",
                None,
                "FolderSync could not reach the Google Drive change feed.",
            ),
            Self::Response => (
                "response",
                Some(200),
                "The Google Drive change response could not be read.",
            ),
            Self::TokenRead => (
                "token_read",
                None,
                "FolderSync could not read the Google Drive access token.",
            ),
            Self::TokenRefresh => (
                "token_refresh",
                None,
                "FolderSync could not refresh the Google Drive access token.",
            ),
        }
    }
}

fn control_error(error: ProcessError) -> FeedError {
    match error {
        ProcessError::TimedOut => FeedError::Budget,
        ProcessError::Canceled => FeedError::Cancelled,
        _ => FeedError::Unavailable,
    }
}

pub(crate) struct DriveFeed {
    agent: ureq::Agent,
    origin: String,
}

impl DriveFeed {
    pub(crate) fn new() -> Self {
        Self::with_origin(GOOGLE_DRIVE.to_owned(), true)
    }

    fn with_origin(origin: String, https_only: bool) -> Self {
        let agent = ureq::Agent::config_builder()
            .https_only(https_only)
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_global(Some(HTTP_TIMEOUT))
            .build()
            .into();
        Self { agent, origin }
    }

    #[cfg(test)]
    pub(crate) fn for_test(origin: String) -> Self {
        Self::with_origin(origin, false)
    }

    fn get<T: DeserializeOwned>(
        &self,
        token: &str,
        path: &str,
        params: &[(&str, &str)],
        is_changes_list: bool,
        control: &ProcessControl,
    ) -> Result<T, FeedError> {
        let remaining = control.remaining().map_err(control_error)?;
        let timeout = remaining.unwrap_or(HTTP_TIMEOUT).min(HTTP_TIMEOUT);
        let header_text = Zeroizing::new(format!("Bearer {token}"));
        let mut bearer = HeaderValue::from_str(&header_text).map_err(|_| FeedError::Unavailable)?;
        drop(header_text);
        bearer.set_sensitive(true);
        let mut response = self
            .agent
            .get(format!("{}{path}", self.origin))
            .query_pairs(params.iter().copied())
            .header(header::AUTHORIZATION, bearer)
            .config()
            .timeout_global(Some(timeout))
            .build()
            .call()
            .map_err(|_| FeedError::Transport)?;
        control.check().map_err(control_error)?;
        match response.status().as_u16() {
            200 => (),
            401 => return Err(FeedError::Unauthorized),
            403 => return Err(FeedError::Forbidden),
            404 => return Err(FeedError::NotFound),
            429 => return Err(FeedError::RateLimited),
            410 if is_changes_list => return Err(FeedError::InvalidCursor(410)),
            400 if is_changes_list => {
                // A generic bad request can be caused by parameters unrelated to the cursor.
                let invalid_cursor = response
                    .body_mut()
                    .with_config()
                    .limit(MAX_PAGE_BYTES)
                    .read_to_vec()
                    .ok()
                    .and_then(|body| serde_json::from_slice::<serde_json::Value>(&body).ok())
                    .is_some_and(|body| {
                        body["error"]["errors"].as_array().is_some_and(|errors| {
                            errors.iter().any(|error| {
                                error["reason"] == "invalidPageToken"
                                    || error["location"] == "pageToken"
                            })
                        })
                    });
                return Err(if invalid_cursor {
                    FeedError::InvalidCursor(400)
                } else {
                    FeedError::Http(400)
                });
            }
            status => return Err(FeedError::Http(status)),
        }
        let body = response
            .body_mut()
            .with_config()
            .limit(MAX_PAGE_BYTES)
            .read_to_vec()
            .map_err(|_| FeedError::Response)?;
        control.check().map_err(control_error)?;
        serde_json::from_slice(&body).map_err(|_| FeedError::Response)
    }

    pub(crate) fn verify_user_root(
        &self,
        token: &str,
        root_id: &str,
        control: &ProcessControl,
    ) -> Result<(), FeedError> {
        if root_id.is_empty()
            || !root_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(FeedError::Unsupported);
        }
        let root: DriveFile = self.get(
            token,
            &format!("/drive/v3/files/{root_id}"),
            &[
                ("supportsAllDrives", "true"),
                ("fields", "id,mimeType,driveId,trashed"),
            ],
            false,
            control,
        )?;
        if root.drive_id.is_some() {
            return Err(FeedError::Unsupported);
        }
        if root.id != root_id || root.mime_type != FOLDER_MIME || root.trashed != Some(false) {
            return Err(FeedError::Unavailable);
        }
        Ok(())
    }

    pub(crate) fn start(&self, token: &str, control: &ProcessControl) -> Result<String, FeedError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Start {
            start_page_token: String,
        }
        let start: Start = self.get(
            token,
            "/drive/v3/changes/startPageToken",
            &[("supportsAllDrives", "true"), ("fields", "startPageToken")],
            false,
            control,
        )?;
        checked_cursor(start.start_page_token)
    }

    pub(crate) fn changes(
        &self,
        token: &str,
        start: &str,
        control: &ProcessControl,
    ) -> Result<ChangeBatch, FeedError> {
        let mut cursor = checked_cursor(start.to_owned())?;
        let mut seen = BTreeSet::from([cursor.clone()]);
        let mut changes = Vec::new();
        let began = Instant::now();
        let control = control.with_timeout_cap(POLL_BUDGET);
        for _ in 0..MAX_PAGES {
            if began.elapsed() >= POLL_BUDGET {
                return Err(FeedError::Budget);
            }
            let page: Page = self.get(
                token,
                "/drive/v3/changes",
                &[
                    ("pageToken", &cursor),
                    ("spaces", "drive"),
                    ("includeRemoved", "true"),
                    ("includeCorpusRemovals", "true"),
                    ("restrictToMyDrive", "false"),
                    ("supportsAllDrives", "true"),
                    ("includeItemsFromAllDrives", "true"),
                    ("pageSize", "100"),
                    ("fields", CHANGE_FIELDS),
                ],
                true,
                &control,
            )?;
            if page.changes.len() > 100 {
                return Err(FeedError::Unavailable);
            }
            changes.extend(page.changes);
            match (page.next_page_token, page.new_start_page_token) {
                (None, Some(terminal)) => {
                    let cursor = checked_cursor(terminal)?;
                    if cursor == start && !changes.is_empty() {
                        return Err(FeedError::Response);
                    }
                    return Ok(ChangeBatch { cursor, changes });
                }
                (Some(next), None) => {
                    cursor = checked_cursor(next)?;
                    if !seen.insert(cursor.clone()) {
                        return Err(FeedError::Unavailable);
                    }
                }
                _ => return Err(FeedError::Unavailable),
            }
        }
        Err(FeedError::Budget)
    }
}

fn checked_cursor(token: String) -> Result<String, FeedError> {
    if token.is_empty() || token.len() > MAX_CURSOR_BYTES || token.chars().any(char::is_control) {
        return Err(FeedError::Unavailable);
    }
    Ok(token)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page {
    next_page_token: Option<String>,
    new_start_page_token: Option<String>,
    #[serde(default)]
    changes: Vec<Change>,
}

pub(crate) struct ChangeBatch {
    pub cursor: String,
    pub changes: Vec<Change>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Change {
    change_type: Option<String>,
    drive_id: Option<String>,
    file_id: Option<String>,
    #[serde(default)]
    removed: bool,
    file: Option<DriveFile>,
}

impl Change {
    pub(crate) fn touches_folder(&self, folders: &BTreeMap<String, BTreeSet<MappingId>>) -> bool {
        self.file_id
            .as_ref()
            .is_some_and(|id| folders.contains_key(id))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DriveFile {
    id: String,
    mime_type: String,
    trashed: Option<bool>,
    drive_id: Option<String>,
    #[serde(default)]
    parents: Vec<String>,
}

pub(crate) enum DirtyMappings {
    All,
    Known(BTreeSet<MappingId>),
}

/// IDs learned from verified folders. Unknown old membership can be a move
/// out of a mapping. Only narrow a change when both ends are positively known.
pub(crate) fn affected_mappings(
    changes: &[Change],
    folders: &BTreeMap<String, BTreeSet<MappingId>>,
    roots: &BTreeMap<String, BTreeSet<MappingId>>,
) -> DirtyMappings {
    let mut affected = BTreeSet::new();
    for change in changes {
        if change.drive_id.is_some() || change.change_type.as_deref() == Some("drive") {
            return DirtyMappings::All;
        }
        let Some(old) = change.file_id.as_ref().and_then(|id| folders.get(id)) else {
            return DirtyMappings::All;
        };
        affected.extend(old.iter().cloned());
        if change.removed {
            // Removing a known ancestor affects every mapping under it.
            continue;
        }
        let Some(file) = &change.file else {
            return DirtyMappings::All;
        };
        if file.drive_id.is_some()
            || file.mime_type != FOLDER_MIME
            || change.file_id.as_deref() != Some(file.id.as_str())
            || file.parents.len() != 1
        {
            return DirtyMappings::All;
        }
        let parent = &file.parents[0];
        if !folders.contains_key(parent) {
            return DirtyMappings::All;
        }
        if let Some(new) = roots.get(parent) {
            affected.extend(new.iter().cloned());
        }
    }
    DirtyMappings::Known(affected)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    pub(crate) fn server(
        responses: &[(u16, &str)],
    ) -> (DriveFeed, std::thread::JoinHandle<Vec<String>>) {
        let responses: Vec<_> = responses
            .iter()
            .map(|(status, body)| (*status, body.to_string()))
            .collect();
        fake_server(responses, || false)
    }

    pub(crate) fn fake_server(
        responses: impl IntoIterator<Item = (u16, String), IntoIter: Send + 'static>,
        stopped: impl Fn() -> bool + Send + 'static,
    ) -> (DriveFeed, std::thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let responses = responses.into_iter();
        let worker = std::thread::spawn(move || {
            responses
                .map_while(|(status, body)| {
                    let deadline = Instant::now() + Duration::from_secs(8);
                    let mut stream = loop {
                        match listener.accept() {
                            Ok((stream, _)) => break stream,
                            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock && stopped() => return None,
                            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                                std::thread::sleep(Duration::from_millis(2));
                            }
                            Err(err) => panic!("Missing fake Drive request: {err}"),
                        }
                    };
                    stream.set_nonblocking(false).unwrap();
                    stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                    let mut reader = BufReader::new(&mut stream);
                    let mut request = String::new();
                    loop {
                        let mut line = String::new();
                        reader.read_line(&mut line).unwrap();
                        if line == "\r\n" || line.is_empty() {
                            break;
                        }
                        request.push_str(&line);
                    }
                    write!(stream, "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
                    Some(request)
                })
                .collect()
        });
        (DriveFeed::for_test(url), worker)
    }

    #[test]
    fn drains_empty_intermediate_pages_and_requests_shared_my_drive_changes() {
        let (feed, worker) = server(&[
            (200, r#"{"changes":[],"nextPageToken":"next"}"#),
            (
                200,
                r#"{"changes":[{"fileId":"moved","removed":true}],"newStartPageToken":"terminal"}"#,
            ),
        ]);
        let batch = feed
            .changes("synthetic-bearer", "start", &ProcessControl::default())
            .unwrap();
        assert_eq!(batch.cursor, "terminal");
        assert_eq!(batch.changes[0].file_id.as_deref(), Some("moved"));
        assert!(batch.changes[0].removed);
        let requests = worker.join().unwrap();
        assert!(requests[0].contains("pageToken=start"));
        assert!(requests[1].contains("pageToken=next"));
        for option in [
            "restrictToMyDrive=false",
            "includeRemoved=true",
            "spaces=drive",
            "supportsAllDrives=true",
        ] {
            assert!(requests[0].contains(option), "{option}");
        }
    }

    #[test]
    fn partial_feed_error_and_invalid_cursor_are_distinct() {
        let (feed, worker) =
            server(&[(200, r#"{"nextPageToken":"next"}"#), (503, "secret-canary")]);
        assert!(matches!(
            feed.changes("fake", "old", &ProcessControl::default()),
            Err(FeedError::Http(503))
        ));
        worker.join().unwrap();
        let (feed, worker) = server(&[(410, "secret-canary")]);
        assert!(matches!(
            feed.changes("fake", "old", &ProcessControl::default()),
            Err(FeedError::InvalidCursor(410))
        ));
        worker.join().unwrap();
    }

    #[test]
    fn bad_requests_only_reset_when_the_response_identifies_the_cursor() {
        let (feed, worker) = server(&[
            (
                400,
                r#"{"error":{"errors":[{"reason":"invalid","location":"fields"}]}}"#,
            ),
            (
                400,
                r#"{"error":{"errors":[{"reason":"invalid","location":"pageToken"}]}}"#,
            ),
            (
                200,
                r#"{"newStartPageToken":"old","changes":[{"fileId":"edit"}]}"#,
            ),
        ]);
        let request = || feed.changes("fake", "old", &ProcessControl::default());
        assert!(matches!(request(), Err(FeedError::Http(400))));
        assert!(matches!(request(), Err(FeedError::InvalidCursor(400))));
        assert!(matches!(request(), Err(FeedError::Response)));
        worker.join().unwrap();
    }

    #[test]
    fn repeated_cursor_or_missing_terminal_checkpoint_fails_closed() {
        for body in [r#"{"nextPageToken":"old"}"#, r#"{"changes":[]}"#] {
            let (feed, worker) = server(&[(200, body)]);
            assert!(matches!(
                feed.changes("fake", "old", &ProcessControl::default()),
                Err(FeedError::Unavailable)
            ));
            worker.join().unwrap();
        }
    }

    #[test]
    fn moves_mark_both_roots_and_unknown_old_membership_marks_the_account() {
        let first = MappingId::new("first");
        let second = MappingId::new("second");
        let folders = BTreeMap::from([
            ("folder".into(), BTreeSet::from([first.clone()])),
            ("destination".into(), BTreeSet::from([second.clone()])),
        ]);
        let moved: Change = serde_json::from_str(
            r#"{"changeType":"file","fileId":"folder","file":{"id":"folder","mimeType":"application/vnd.google-apps.folder","parents":["destination"]}}"#,
        ).unwrap();
        assert!(
            matches!(affected_mappings(&[moved], &folders, &folders), DirtyMappings::Known(ids)
            if ids == BTreeSet::from([first.clone(), second]))
        );
        let removed: Change =
            serde_json::from_str(r#"{"fileId":"folder","removed":true}"#).unwrap();
        assert!(
            matches!(affected_mappings(&[removed], &folders, &folders), DirtyMappings::Known(ids)
            if ids == BTreeSet::from([first]))
        );
        for body in [
            r#"{"fileId":"unknown","removed":true}"#,
            r#"{"fileId":"folder","file":{"id":"folder","mimeType":"application/vnd.google-apps.shortcut","parents":["destination"]}}"#,
            r#"{"fileId":"folder","file":{"id":"folder","mimeType":"application/vnd.google-apps.folder","parents":["outside"],"trashed":true}}"#,
        ] {
            let change = serde_json::from_str(body).unwrap();
            assert!(matches!(
                affected_mappings(&[change], &folders, &folders),
                DirtyMappings::All
            ));
        }
    }

    #[test]
    fn cancelled_or_expired_checks_send_no_request() {
        let (feed, worker) = server(&[]);
        let cancelled = ProcessControl::default();
        cancelled.cancel();
        for (control, expected) in [
            (cancelled, FeedError::Cancelled),
            (
                ProcessControl::with_timeout(Duration::ZERO),
                FeedError::Budget,
            ),
        ] {
            assert!(matches!(
                feed.changes("fake", "old", &control),
                Err(error) if error == expected
            ));
        }
        assert!(worker.join().unwrap().is_empty());
    }

    #[test]
    fn workspace_root_is_ineligible() {
        let (feed, worker) = server(&[(
            200,
            r#"{"id":"dir","mimeType":"application/vnd.google-apps.folder","driveId":"workspace","trashed":false}"#,
        )]);
        assert!(matches!(
            feed.verify_user_root("fake", "dir", &ProcessControl::default()),
            Err(FeedError::Unsupported)
        ));
        worker.join().unwrap();
    }
}
