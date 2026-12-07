//! Google Drive OAuth authorization wrapper around pinned rclone's documented
//! `rclone config reconnect` flow (§8).
//!
//! Credentials (`client_secret`, config passphrase, and refreshed tokens) are
//! stored only in the encrypted `accounts/<id>/rclone.conf` and the OS secret
//! store (`--password-command`); secrets never appear in argv or logs.

use std::{
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
};

use thiserror::Error;

use crate::{
    config::{
        AccountConfigLock, ConfigError, check_config_recovery_state,
        cleanup_account_setup_temp_files, config_output_indicates_credential_helper_failure,
        encrypted_remote_has_token_with_manifest, enforce_private_config_permissions,
        is_encrypted_config_content,
    },
    log_parser::strip_ansi_codes,
    process::{
        CapturedOutput, ExitStatusInfo, OutputLimits, OutputLine, ProcessError, ProcessRunner,
        ProcessSpec, SpawnOptions, minimal_isolated_env,
    },
    qualification::{
        EngineIdentity, QualificationError, QualificationManifest,
        verify_binary_identity_with_manifest, verify_executable_metadata,
    },
    request::{PasswordCommand, RequestError, validate_remote_name_str},
};

/// Validated request to run pinned rclone's browser OAuth flow against an
/// already-created encrypted Drive remote configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveAuthRequest {
    engine: EngineIdentity,
    config_path: PathBuf,
    lock_path: PathBuf,
    remote_name: String,
    password_command: PasswordCommand,
    caller_opens_browser: bool,
}

/// Completed OAuth authorization outcome.
#[derive(Debug, Clone, PartialEq)]
pub struct DriveAuthOutcome {
    pub auth_url: Option<String>,
    pub exit_status: ExitStatusInfo,
    pub output: CapturedOutput,
}

/// Errors returned while constructing or running a Drive OAuth flow.
#[derive(Debug, Error)]
pub enum DriveAuthError {
    #[error("invalid authorization request: {0}")]
    Request(#[from] RequestError),
    #[error("config error: {0}")]
    Config(#[from] ConfigError),
    #[error("engine integrity check failed: {0}")]
    Qualification(#[from] QualificationError),
    #[error("{0}")]
    SignIn(#[from] SignInFailure),
    #[error(
        "rclone authorization exited cleanly, but no OAuth token was saved in the encrypted config for remote `{remote}`"
    )]
    TokenNotSaved { remote: String },
    #[error("process error during authorization: {0}")]
    Process(#[from] ProcessError),
}

/// User-actionable failures from pinned rclone's OAuth and credential helpers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignInFailureKind {
    AccessDenied,
    InvalidClient,
    RedirectMismatch,
    Expired,
    Incomplete,
    PortInUse,
    Network,
    CredentialHelper,
    Unknown,
}

impl SignInFailureKind {
    pub(crate) fn from_diagnostic(text: &str) -> Self {
        let text = text.to_ascii_lowercase();
        let has = |markers: &[&str]| markers.iter().any(|marker| text.contains(marker));

        if has(&[
            "password command failed",
            "password command returned empty string",
            "--password-command stderr:",
            "using --password-command returned:",
            "failed to read new password with --password-command",
            "unable to decrypt configuration",
            "wrong password",
            "errsecinteractionnotallowed",
            "could not read the account passphrase from the keychain",
        ]) {
            Self::CredentialHelper
        } else if has(&["access_denied", "admin_policy_enforced"]) {
            Self::AccessDenied
        } else if has(&["invalid_client", "unauthorized_client", "deleted_client"]) {
            Self::InvalidClient
        } else if has(&[
            "redirect_uri_mismatch",
            "wrong client type",
            "not a desktop app",
        ]) {
            Self::RedirectMismatch
        } else if has(&[
            "invalid_grant",
            "token has been expired or revoked",
            "token expired",
            "drive access expired or was revoked",
            "401 unauthorized",
            "googleapi: error 401:",
            "invalid credentials",
        ]) {
            Self::Expired
        } else if text.contains("53682")
            && has(&["address already in use", "address is already in use"])
        {
            Self::PortInUse
        } else if has(&[
            "no such host",
            "temporary failure in name resolution",
            "network is unreachable",
            "no route to host",
            "connection refused",
            "connection reset",
            "i/o timeout",
            "tls handshake timeout",
            "server misbehaving",
            "dial tcp",
            "proxyconnect tcp",
        ]) {
            Self::Network
        } else if has(&[
            "no code returned",
            "oauth authentication was cancelled",
            "browser closed",
            "timed out waiting for",
            "timeout waiting for",
            "context deadline exceeded",
        ]) {
            Self::Incomplete
        } else {
            Self::Unknown
        }
    }
}

/// A plain-language failure and separate, redacted troubleshooting output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignInFailure {
    kind: SignInFailureKind,
    details: String,
}

impl SignInFailure {
    pub fn new(kind: SignInFailureKind) -> Self {
        Self {
            kind,
            details: String::new(),
        }
    }

    pub fn from_stderr(stderr: &str) -> Self {
        let lines = sign_in_diagnostic_lines(stderr);
        let kind = SignInFailureKind::from_diagnostic(&lines.join("\n"));
        let details = lines
            .iter()
            .map(|line| redact_sign_in_values(line))
            .collect::<Vec<_>>()
            .join("\n");
        let details = if kind == SignInFailureKind::Unknown {
            details
                .lines()
                .find(|line| {
                    let line = line.to_ascii_lowercase();
                    line.starts_with("error:")
                        || line.starts_with("description:")
                        || line.starts_with("fatal error:")
                        || line.contains(" error:")
                        || line.contains(" error :")
                        || line.contains(" fatal :")
                        || line.contains(" fatal error:")
                })
                .unwrap_or_default()
                .to_owned()
        } else {
            details
        };
        Self { kind, details }
    }

    pub fn kind(&self) -> SignInFailureKind {
        self.kind
    }

    pub fn details(&self) -> Option<&str> {
        (!self.details.is_empty()).then_some(&self.details)
    }

    pub fn cause(&self) -> &'static str {
        match self.kind {
            SignInFailureKind::AccessDenied => {
                "Google didn't allow FolderSync to access your Drive."
            }
            SignInFailureKind::InvalidClient => {
                "Google rejected the client ID or secret, or the client was deleted."
            }
            SignInFailureKind::RedirectMismatch => {
                "FolderSync needs a Google OAuth client of type Desktop app."
            }
            SignInFailureKind::Expired => "Your Google Drive access expired or was revoked.",
            SignInFailureKind::Incomplete => "Sign-in didn't finish.",
            SignInFailureKind::PortInUse => "Another sign-in or app is using port 53682.",
            SignInFailureKind::Network => "FolderSync couldn't reach Google.",
            SignInFailureKind::CredentialHelper => {
                "FolderSync's credential helper could not read the account passphrase from the Keychain."
            }
            SignInFailureKind::Unknown => "Google sign-in didn't complete.",
        }
    }

    pub fn steps(&self) -> &'static [&'static str] {
        match self.kind {
            SignInFailureKind::AccessDenied => &[
                "For the app you set up, choose Advanced → Go to <app name> (unsafe) on Google's unverified-app screen. Back to safety ends sign-in.",
                "Leave the Google Drive permission checked and continue.",
                "If Google says Access blocked, open Google Cloud Console → Google Auth Platform → Audience. Add your account under Test users, or choose Publish app.",
                "Sign in with the Google account that owns the Drive folder. A work or school account may need approval from its administrator.",
            ],
            SignInFailureKind::InvalidClient => &[
                "Open Google Cloud Console → Google Auth Platform → Clients and check that the client still exists.",
                "Enter the matching client ID and secret in FolderSync. If the client was deleted, create a Desktop app client first.",
            ],
            SignInFailureKind::RedirectMismatch => &[
                "Open Google Cloud Console → Google Auth Platform → Clients and create a Desktop app client.",
                "Enter its client ID and secret in FolderSync, then try again.",
            ],
            SignInFailureKind::Expired => &[
                "Choose Reconnect and sign in to Google Drive again.",
                "In Testing mode, Google Drive sign-ins expire after 7 days. To avoid that limit, choose Publish app under Audience, then reconnect.",
            ],
            SignInFailureKind::Incomplete => {
                &["Try signing in again and leave the browser tab open until Google finishes."]
            }
            SignInFailureKind::PortInUse => {
                &["Finish or close the other sign-in or app, then try again."]
            }
            SignInFailureKind::Network => &["Check your internet connection, then try again."],
            SignInFailureKind::CredentialHelper => &[
                "Unlock your macOS login Keychain.",
                "Retry from a logged-in desktop session.",
            ],
            SignInFailureKind::Unknown if self.details.is_empty() => &["Try signing in again."],
            SignInFailureKind::Unknown => &[
                "Try signing in again.",
                "If it happens again, open Show details for troubleshooting.",
            ],
        }
    }

    pub fn numbered_steps(&self) -> String {
        self.steps()
            .iter()
            .enumerate()
            .map(|(index, step)| format!("{}. {step}", index + 1))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

impl std::fmt::Display for SignInFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}\n{}", self.cause(), self.numbered_steps())
    }
}

impl std::error::Error for SignInFailure {}

/// Strips rclone's usage footer and secrets from diagnostic output. The
/// browser callback still receives the live URL before any of this filtering.
pub fn sanitize_sign_in_details(output: &str) -> String {
    sign_in_diagnostic_lines(output)
        .iter()
        .map(|line| redact_sign_in_values(line))
        .collect::<Vec<_>>()
        .join("\n")
}

fn sign_in_diagnostic_lines(output: &str) -> Vec<String> {
    let mut help = false;
    let mut lines = Vec::new();
    for line in output.lines() {
        let line = strip_ansi_codes(line);
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if line.split_once(':').is_some_and(|(heading, _)| {
            matches!(
                heading,
                "Help" | "Usage" | "Flags" | "Global Flags" | "Additional help topics"
            )
        }) || (line.starts_with("Use \"rclone ") && line.contains("--help"))
        {
            help = true;
            continue;
        }
        if help && !line.contains("Fatal error:") {
            continue;
        }
        help = false;
        lines.push(line.to_owned());
    }
    lines
}

/// Redacts named OAuth values in one diagnostic line.
pub fn redact_sign_in_values(line: &str) -> String {
    let lower = line.to_ascii_lowercase();
    if lower.contains("auth state doesn't match") || lower.contains("state did not match") {
        return "OAuth state did not match.".into();
    }
    if lower.starts_with("description: expecting ") && lower.contains(" got ") {
        return "Description: OAuth state did not match.".into();
    }

    const KEYS: &[&str] = &[
        "state",
        "code",
        "token",
        "access_token",
        "refresh_token",
        "id_token",
        "oauth_token",
        "accesstoken",
        "refreshtoken",
        "idtoken",
        "client_secret",
        "code_verifier",
        "authorization",
    ];
    let mut result = String::new();
    let mut offset = 0;
    while let Some((index, value)) = KEYS
        .iter()
        .flat_map(|key| {
            lower[offset..]
                .match_indices(key)
                .map(move |(index, _)| (key, index))
        })
        .filter_map(|(key, index)| {
            let index = offset + index;
            if index > 0
                && (lower.as_bytes()[index - 1].is_ascii_alphanumeric()
                    || matches!(lower.as_bytes()[index - 1], b'_' | b'-'))
            {
                return None;
            }
            let tail = &lower[index + key.len()..];
            let assignment = tail.trim_start_matches(['\\', '"', '\'']).trim_start();
            let quoted_key = tail.starts_with(['\\', '"', '\'']);
            let prefix = lower[..index].trim_end();
            let header = prefix.is_empty()
                || *key == "authorization"
                || ["notice:", "error:", "debug:"]
                    .iter()
                    .any(|level| prefix.ends_with(level));
            (assignment.starts_with('=') || ((quoted_key || header) && assignment.starts_with(':')))
                .then_some((index, lower.len() - assignment.len() + 1))
        })
        .min()
    {
        result.push_str(&line[offset..value]);
        result.push_str("[REDACTED]");
        // Keep other URL parameters while removing the entire value of freeform
        // assignments and JSON fields, which may hold a quoted token or object.
        let url_query = line[..index].ends_with(['?', '&']);
        let Some(end) = url_query.then(|| line[value..].find('&')).flatten() else {
            return result;
        };
        offset = value + end;
    }
    result.push_str(&line[offset..]);
    result
}

impl DriveAuthRequest {
    /// Constructs a validated Drive authorization request.
    pub fn new(
        engine: EngineIdentity,
        config_path: PathBuf,
        lock_path: PathBuf,
        remote_name: impl Into<String>,
        password_command: PasswordCommand,
    ) -> Result<Self, DriveAuthError> {
        let remote_name = remote_name.into();
        validate_remote_name_str(&remote_name)?;
        if !config_path.is_absolute() {
            return Err(DriveAuthError::Request(RequestError::RelativePath {
                field: "config_path",
                path: config_path,
            }));
        }
        if !lock_path.is_absolute() {
            return Err(DriveAuthError::Request(RequestError::RelativePath {
                field: "lock_path",
                path: lock_path,
            }));
        }
        Ok(Self {
            engine,
            config_path,
            lock_path,
            remote_name,
            password_command,
            caller_opens_browser: false,
        })
    }

    /// Receives the loopback URL through the callback and lets the caller open it.
    pub fn caller_opens_browser(mut self, enabled: bool) -> Self {
        self.caller_opens_browser = enabled;
        self
    }

    pub fn engine(&self) -> &EngineIdentity {
        &self.engine
    }

    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    pub fn lock_path(&self) -> &Path {
        &self.lock_path
    }

    pub fn remote_name(&self) -> &str {
        &self.remote_name
    }

    pub fn password_command(&self) -> &PasswordCommand {
        &self.password_command
    }

    /// Builds the pinned `rclone config reconnect` argument vector.
    ///
    /// Never carries OAuth `client_secret` or config passphrase in argv;
    /// always passes `--ask-password=false` and `--auto-confirm` with stdin closed.
    pub fn to_args(&self) -> Vec<OsString> {
        vec![
            OsString::from("config"),
            OsString::from("reconnect"),
            OsString::from(format!("{}:", self.remote_name)),
            OsString::from("--config"),
            self.config_path.as_os_str().to_os_string(),
            OsString::from("--password-command"),
            OsString::from(self.password_command.to_rclone_space_sep_list()),
            OsString::from("--ask-password=false"),
            OsString::from("--auto-confirm"),
        ]
    }

    fn build_verified_spec(
        &self,
        manifest: &QualificationManifest,
    ) -> Result<ProcessSpec, DriveAuthError> {
        verify_binary_identity_with_manifest(&self.engine, manifest)?;
        verify_executable_metadata(&self.engine)?;
        let account_dir = self.config_path.parent().ok_or(ConfigError::InvalidInput {
            field: "config_path",
            reason: "must have a parent directory",
        })?;
        let mut env = minimal_isolated_env(Some(account_dir));
        if self.caller_opens_browser {
            env.insert(
                format!(
                    "RCLONE_CONFIG_{}_CONFIG_AUTH_NO_BROWSER",
                    self.remote_name.to_uppercase()
                )
                .into(),
                "1".into(),
            );
        }
        Ok(ProcessSpec {
            program: self.engine.path().to_path_buf(),
            args: self.to_args(),
            current_dir: None,
            env,
            expected_binary_sha256: Some(self.engine.sha256().to_string()),
        })
    }
}

/// Extracts the OAuth browser authorization URL from a single line of rclone
/// output (plain text, ANSI-colored, or `--use-json-log` JSON).
pub fn extract_auth_url(line: &str) -> Option<String> {
    let candidate_text = {
        let trimmed = line.trim();
        if trimmed.starts_with('{')
            && let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed)
            && let Some(msg) = val.get("msg").and_then(|v| v.as_str())
        {
            strip_ansi_codes(msg)
        } else {
            strip_ansi_codes(line)
        }
    };

    const MARKERS: &[&str] = &[
        "go to the following link:",
        "visit the following url:",
        "open the following link:",
    ];

    let lower = candidate_text.to_ascii_lowercase();
    for marker in MARKERS {
        if let Some(pos) = lower.find(marker) {
            let after = candidate_text[pos + marker.len()..].trim();
            if let Some(url) = extract_first_http_url(after) {
                return Some(url);
            }
        }
    }

    // Fallback: explicit loopback rclone auth callback URL on its own line.
    if candidate_text.contains("http://127.0.0.1:") && candidate_text.contains("/auth") {
        return extract_first_http_url(&candidate_text);
    }

    None
}

fn extract_first_http_url(text: &str) -> Option<String> {
    let start = text.find("https://").or_else(|| text.find("http://"))?;
    let slice = &text[start..];
    let end = slice
        .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | ')'))
        .unwrap_or(slice.len());
    let url = slice[..end].trim_end_matches(['.', ',', ';']);
    if url.len() > "http://a".len() && !url.chars().any(|c| c.is_control()) {
        Some(url.to_string())
    } else {
        None
    }
}

/// Callback invoked as soon as pinned rclone emits the OAuth browser URL.
pub type AuthUrlCallback = Box<dyn Fn(&str) + Send>;

/// Runs the pinned rclone OAuth browser authorization flow under the account's
/// config mutation lock with stdin closed, surfacing the browser URL as soon as
/// rclone emits it, and verifying that an OAuth token was actually saved in the
/// encrypted config before returning `Ok`.
pub fn run_drive_auth(
    req: &DriveAuthRequest,
    runner: &dyn ProcessRunner,
    on_auth_url: Option<AuthUrlCallback>,
) -> Result<DriveAuthOutcome, DriveAuthError> {
    let lock = AccountConfigLock::acquire(req.lock_path())?;
    run_drive_auth_locked(req, &lock, runner, on_auth_url)
}

/// Caller-locked variant of [`run_drive_auth`] so callers can hold one
/// [`AccountConfigLock`] across config creation and OAuth completion.
pub fn run_drive_auth_locked(
    req: &DriveAuthRequest,
    lock: &AccountConfigLock,
    runner: &dyn ProcessRunner,
    on_auth_url: Option<AuthUrlCallback>,
) -> Result<DriveAuthOutcome, DriveAuthError> {
    let manifest = QualificationManifest::embedded()?;
    run_drive_auth_with_manifest_locked(req, &manifest, lock, runner, on_auth_url)
}

pub(crate) fn run_drive_auth_with_manifest_locked(
    req: &DriveAuthRequest,
    manifest: &QualificationManifest,
    _lock: &AccountConfigLock,
    runner: &dyn ProcessRunner,
    on_auth_url: Option<AuthUrlCallback>,
) -> Result<DriveAuthOutcome, DriveAuthError> {
    check_config_recovery_state(req.config_path())?;
    enforce_private_config_permissions(req.config_path())?;
    let spec = req.build_verified_spec(manifest)?;

    let (tx, rx) = mpsc::sync_channel::<OutputLine>(128);
    let handle = runner.spawn(
        &spec,
        SpawnOptions {
            limits: OutputLimits::default(),
            line_observer: Some(tx),
            ..SpawnOptions::default()
        },
    )?;

    let observer_thread = thread::spawn(move || {
        let mut first_url: Option<String> = None;
        while let Ok(line) = rx.recv() {
            if first_url.is_none()
                && let Some(url) = extract_auth_url(&line.text)
            {
                if let Some(cb) = &on_auth_url {
                    cb(&url);
                }
                first_url = Some(url);
            }
        }
        first_url
    });

    let run_out = handle.wait();
    let observed_url = observer_thread.join().unwrap_or(None);

    // Clean ONLY FolderSync setup temp files; NEVER delete rclone.conf.old* backups.
    if let Some(acct_dir) = req.config_path().parent() {
        let _ = cleanup_account_setup_temp_files(acct_dir);
    }
    // If rclone failed mid-save leaving `rclone.conf` missing and `rclone.conf.old*`
    // present, report RecoveryNeeded immediately without touching any files.
    check_config_recovery_state(req.config_path())?;
    if req.config_path().exists() {
        enforce_private_config_permissions(req.config_path())?;
    }

    let run_out = run_out.map_err(|error| match error {
        ProcessError::TimedOut => SignInFailure::new(SignInFailureKind::Incomplete).into(),
        other => DriveAuthError::Process(other),
    })?;
    if config_output_indicates_credential_helper_failure(&run_out.output) {
        let mut failure = SignInFailure::from_stderr(&run_out.output.stderr_text());
        failure.kind = SignInFailureKind::CredentialHelper;
        return Err(failure.into());
    }
    if !run_out.exit_status.is_success() {
        return Err(SignInFailure::from_stderr(&run_out.output.stderr_text()).into());
    }

    // Confirm config remained encrypted after rclone persisted the OAuth token.
    let on_disk = fs::read_to_string(req.config_path()).map_err(|source| ConfigError::Io {
        path: req.config_path().to_path_buf(),
        source,
    })?;
    if !is_encrypted_config_content(&on_disk) {
        return Err(DriveAuthError::Config(ConfigError::NotEncrypted {
            path: req.config_path().to_path_buf(),
        }));
    }

    // Confirm rclone actually persisted an OAuth token via `config redacted`
    // (presence only; never runs `config dump` and never logs tokens).
    let has_token = encrypted_remote_has_token_with_manifest(
        req.engine(),
        manifest,
        runner,
        req.config_path(),
        req.remote_name(),
        req.password_command(),
    )?;
    if !has_token {
        return Err(DriveAuthError::TokenNotSaved {
            remote: req.remote_name().to_string(),
        });
    }

    let auth_url = observed_url.or_else(|| {
        run_out
            .output
            .lines
            .iter()
            .find_map(|l| extract_auth_url(&l.text))
    });

    Ok(DriveAuthOutcome {
        auth_url,
        exit_status: run_out.exit_status,
        output: run_out.output,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        process::{FakeProcessRunner, FakeRunScript, RealProcessRunner, StreamKind},
        qualification::{host_platform_key, qualify_binary_with_runner, sha256_file},
    };
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{Arc, Mutex};

    fn unique_tmp(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "foldersync-auth-unit-{label}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn classifies_denied_sign_in_and_strips_usage_and_oauth_values() {
        let stderr = include_str!("../tests/fixtures/sign-in-access-denied.txt");
        let failure = SignInFailure::from_stderr(stderr);
        assert_eq!(failure.kind(), SignInFailureKind::AccessDenied);
        let details = failure.details().unwrap();
        assert!(details.contains("state=[REDACTED]&code=[REDACTED]"));
        assert!(details.contains("Description: No code returned by remote server: access_denied"));
        assert!(details.contains("Fatal error:"));
        for omitted in [
            "Usage:",
            "Flags:",
            "Help:",
            "--help",
            "fixture-state",
            "fixture-code",
        ] {
            assert!(!details.contains(omitted), "{details}");
        }
        assert!(!failure.to_string().contains("access_denied"));
    }

    #[test]
    fn classifies_rejected_or_deleted_clients() {
        for code in ["invalid_client", "unauthorized_client", "deleted_client"] {
            let stderr = format!(
                "Error: config failed to refresh token: failed to get token: oauth2: \"{code}\""
            );
            assert_eq!(
                SignInFailure::from_stderr(&stderr).kind(),
                SignInFailureKind::InvalidClient
            );
        }
    }

    #[test]
    fn classifies_redirect_mismatch_or_wrong_client_type() {
        for stderr in [
            "Description: No code returned by remote server: redirect_uri_mismatch",
            "Error: failed to get token: OAuth client has the wrong client type",
        ] {
            assert_eq!(
                SignInFailure::from_stderr(stderr).kind(),
                SignInFailureKind::RedirectMismatch
            );
        }
    }

    #[test]
    fn classifies_expired_or_revoked_drive_access() {
        for stderr in [
            "Error: config failed to refresh token: failed to get token: oauth2: invalid_grant",
            "Failed to create file system for sample:: couldn't fetch token: Token has been expired or revoked.",
            "401 Unauthorized: invalid credentials",
        ] {
            let failure = SignInFailure::from_stderr(stderr);
            assert_eq!(failure.kind(), SignInFailureKind::Expired);
            assert!(failure.numbered_steps().contains("7 days"));
        }
    }

    #[test]
    fn classifies_unfinished_sign_in() {
        for stderr in [
            "NOTICE: Waiting for code...\nError: config failed to refresh token: oauth authentication was cancelled",
            "Description: No code returned by remote server",
            "Error: timed out waiting for the browser",
        ] {
            assert_eq!(
                SignInFailure::from_stderr(stderr).kind(),
                SignInFailureKind::Incomplete
            );
        }
    }

    #[test]
    fn classifies_occupied_loopback_port() {
        let stderr = "Error: config failed to refresh token: failed to start auth webserver: listen tcp 127.0.0.1:53682: bind: address already in use";
        assert_eq!(
            SignInFailure::from_stderr(stderr).kind(),
            SignInFailureKind::PortInUse
        );
    }

    #[test]
    fn classifies_network_failure() {
        let stderr = r#"Error: config failed to refresh token: failed to get token: Post "https://oauth2.googleapis.com/token": dial tcp: lookup oauth2.googleapis.com: no such host"#;
        assert_eq!(
            SignInFailure::from_stderr(stderr).kind(),
            SignInFailureKind::Network
        );
    }

    #[test]
    fn classifies_credential_helper_failure() {
        let stderr = "ERROR : Failed to load config file: password command failed: exit status 3";
        let failure = SignInFailure::from_stderr(stderr);
        assert_eq!(failure.kind(), SignInFailureKind::CredentialHelper);
        assert!(failure.numbered_steps().contains("Keychain"));
    }

    #[test]
    fn unknown_sign_in_uses_only_the_first_decisive_line() {
        let stderr = "NOTICE: Waiting for code...\nDescription: Unexpected response\nError: secondary error\nUsage:\n  rclone config reconnect sample: [flags]\nFlags:\n  -h, --help";
        let failure = SignInFailure::from_stderr(stderr);
        assert_eq!(failure.kind(), SignInFailureKind::Unknown);
        assert_eq!(failure.cause(), "Google sign-in didn't complete.");
        assert_eq!(failure.details(), Some("Description: Unexpected response"));
        assert_eq!(SignInFailure::from_stderr("Usage:\nflags").details(), None);
    }

    #[test]
    fn redacts_codes_and_tokens_in_urls_fields_and_state_mismatch_messages() {
        let details = sanitize_sign_in_details(concat!(
            "http://127.0.0.1:53682/auth?state=fixture-one&code=fixture-two&access_token=fixture-three\n",
            "Code: \"fixture-four\"\n",
            "NOTICE: Token: fixture-five\n",
            "Error: response {\"refresh_token\":\"fixture-six\",\"access_token\":\"fixture-seven\"}\n",
            "Authorization: Bearer fixture-eight\n",
            "Description: Expecting \"fixture-nine\" got \"fixture-ten\"\n",
        ));
        assert_eq!(details.matches("[REDACTED]").count(), 7);
        assert!(!details.contains("fixture-"), "{details}");
        assert!(details.contains("OAuth state did not match."));
    }

    #[test]
    fn extracts_auth_url_from_recorded_rclone_plain_ansi_and_json_fixtures() {
        let plain = "NOTICE: If your browser doesn't open automatically go to the following link: http://127.0.0.1:53682/auth?state=Q4f8xK9mN2pL0vB7cR1tYw";
        assert_eq!(
            extract_auth_url(plain).as_deref(),
            Some("http://127.0.0.1:53682/auth?state=Q4f8xK9mN2pL0vB7cR1tYw")
        );

        let ansi = "\u{1b}[33mNOTICE: If your browser doesn't open automatically go to the following link: \u{1b}[36mhttp://127.0.0.1:53682/auth?state=ansiState99\u{1b}[0m";
        assert_eq!(
            extract_auth_url(ansi).as_deref(),
            Some("http://127.0.0.1:53682/auth?state=ansiState99")
        );

        let json = r#"{"level":"notice","msg":"If your browser doesn't open automatically go to the following link: http://127.0.0.1:53682/auth?state=jsonState42","source":"oauthutil/oauthutil.go:577"}"#;
        assert_eq!(
            extract_auth_url(json).as_deref(),
            Some("http://127.0.0.1:53682/auth?state=jsonState42")
        );

        let remote_google = "Please go to the following link: https://accounts.google.com/o/oauth2/auth?client_id=123.apps.googleusercontent.com&scope=https%3A%2F%2Fwww.googleapis.com%2Fauth%2Fdrive";
        assert_eq!(
            extract_auth_url(remote_google).as_deref(),
            Some(
                "https://accounts.google.com/o/oauth2/auth?client_id=123.apps.googleusercontent.com&scope=https%3A%2F%2Fwww.googleapis.com%2Fauth%2Fdrive"
            )
        );

        assert_eq!(extract_auth_url("NOTICE: Waiting for code..."), None);
    }

    #[cfg(unix)]
    #[test]
    fn run_drive_auth_surfaces_url_verifies_saved_token_and_rejects_missing_token() {
        let tmp = unique_tmp("reconnect-fixture");
        let fake_bin = tmp.join("rclone");
        fs::write(&fake_bin, b"fake rclone binary").unwrap();
        fs::set_permissions(&fake_bin, fs::Permissions::from_mode(0o755)).unwrap();

        let digest = sha256_file(&fake_bin).unwrap();
        let platform = host_platform_key().unwrap();
        let manifest = QualificationManifest::from_toml_str(&format!(
            "[rclone]\nversion = \"1.76.0\"\n[rclone.{platform}]\nurl = \"https://example.invalid/rclone.zip\"\narchive_sha256 = \"{digest}\"\nbinary_sha256 = \"{digest}\"\n"
        ))
        .unwrap();

        let qual_runner = FakeProcessRunner::new();
        qual_runner.push_run(FakeRunScript {
            lines: vec![OutputLine {
                stream: StreamKind::Stdout,
                text: "rclone v1.76.0".to_string(),
                truncated: false,
            }],
            ..Default::default()
        });
        let engine = qualify_binary_with_runner(&fake_bin, &manifest, &qual_runner).unwrap();

        let acct_dir = tmp.join("accounts/drive1");
        fs::create_dir_all(&acct_dir).unwrap();
        let cfg = acct_dir.join("rclone.conf");
        let lock_path = acct_dir.join("config.lock");
        fs::write(
            &cfg,
            "# Encrypted rclone configuration File\n\nRCLONE_ENCRYPT_V0:\nFakeCiphertext==\n",
        )
        .unwrap();
        fs::set_permissions(&cfg, fs::Permissions::from_mode(0o600)).unwrap();

        let pw = PasswordCommand::new(
            tmp.join("bin/sync-cli"),
            vec![
                "credential-helper".to_string(),
                "--account".to_string(),
                "inst-1/drive1".to_string(),
            ],
        )
        .unwrap();
        let req =
            DriveAuthRequest::new(engine, cfg.clone(), lock_path.clone(), "household", pw).unwrap();
        let lock = AccountConfigLock::acquire(&lock_path).unwrap();

        // Case 1: reconnect exits 0, encryption check passes, config redacted has token -> Ok.
        let runner_ok = FakeProcessRunner::new();
        runner_ok.push_run(FakeRunScript {
            lines: vec![
                OutputLine {
                    stream: StreamKind::Stderr,
                    text: "NOTICE: If your browser doesn't open automatically go to the following link: http://127.0.0.1:53682/auth?state=fixture123".to_string(),
                    truncated: false,
                },
                OutputLine {
                    stream: StreamKind::Stderr,
                    text: "NOTICE: Got code".to_string(),
                    truncated: false,
                },
            ],
            ..Default::default()
        });
        // config encryption check
        runner_ok.push_run(FakeRunScript::default());
        // config redacted with saved token
        runner_ok.push_run(FakeRunScript {
            lines: vec![OutputLine {
                stream: StreamKind::Stdout,
                text: "[household]\ntype = drive\nroot_folder_id = XXX\ntoken = XXX\n### Double check the config for sensitive info before posting publicly\n".to_string(),
                truncated: false,
            }],
            ..Default::default()
        });

        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_cb = Arc::clone(&seen);
        let outcome = run_drive_auth_with_manifest_locked(
            &req,
            &manifest,
            &lock,
            &runner_ok,
            Some(Box::new(move |url| {
                seen_cb.lock().unwrap().push(url.to_string());
            })),
        )
        .unwrap();

        assert_eq!(
            outcome.auth_url.as_deref(),
            Some("http://127.0.0.1:53682/auth?state=fixture123")
        );
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            ["http://127.0.0.1:53682/auth?state=fixture123"]
        );

        let specs = runner_ok.spawned_specs();
        assert_eq!(specs.len(), 3);
        let argv0: Vec<String> = specs[0]
            .args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(argv0[0], "config");
        assert_eq!(argv0[1], "reconnect");
        assert_eq!(argv0[2], "household:");
        assert!(argv0.contains(&"--ask-password=false".to_string()));
        assert!(argv0.contains(&"--auto-confirm".to_string()));
        let argv2: Vec<String> = specs[2]
            .args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(argv2[0], "config");
        assert_eq!(argv2[1], "redacted");

        // Case 2: reconnect exits 0 WITHOUT saving a token -> TokenNotSaved!
        let runner_no_token = FakeProcessRunner::new();
        runner_no_token.push_run(FakeRunScript::default());
        runner_no_token.push_run(FakeRunScript::default()); // encryption check
        runner_no_token.push_run(FakeRunScript {
            lines: vec![OutputLine {
                stream: StreamKind::Stdout,
                text: "[household]\ntype = drive\nroot_folder_id = XXX\n".to_string(),
                truncated: false,
            }],
            ..Default::default()
        });
        let err =
            run_drive_auth_with_manifest_locked(&req, &manifest, &lock, &runner_no_token, None)
                .unwrap_err();
        assert!(matches!(err, DriveAuthError::TokenNotSaved { .. }));

        let runner_helper_failure = FakeProcessRunner::new();
        runner_helper_failure.push_run(FakeRunScript {
            lines: vec![OutputLine {
                stream: StreamKind::Stderr,
                text: "Failed to load config file: password command failed: exit status 3"
                    .to_string(),
                truncated: false,
            }],
            ..Default::default()
        });
        let err = run_drive_auth_with_manifest_locked(
            &req,
            &manifest,
            &lock,
            &runner_helper_failure,
            None,
        )
        .unwrap_err();
        assert!(matches!(
            err,
            DriveAuthError::SignIn(failure) if failure.kind() == SignInFailureKind::CredentialHelper
        ));
        assert_eq!(runner_helper_failure.spawned_specs().len(), 1);

        fs::write(&fake_bin, b"replacement after qualification").unwrap();
        let err =
            run_drive_auth_with_manifest_locked(&req, &manifest, &lock, &RealProcessRunner, None)
                .unwrap_err();
        assert!(
            matches!(
                err,
                DriveAuthError::Process(ProcessError::BinaryIntegrityMismatch { .. })
            ),
            "{err}"
        );

        let _ = fs::remove_dir_all(&tmp);
    }
}
