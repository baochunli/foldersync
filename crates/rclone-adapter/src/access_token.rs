//! Private access-token extraction for the Drive change feed.

use serde::Deserialize;
use thiserror::Error;
use zeroize::Zeroizing;

use crate::{AccountConfigLock, LsJsonRequest, ProcessControl};

/// Short-lived OAuth material. It deliberately cannot be logged or serialized.
pub struct DriveAccessToken {
    bearer: Zeroizing<String>,
    expiry: String,
}

impl DriveAccessToken {
    pub fn bearer(&self) -> &str {
        &self.bearer
    }

    pub fn expiry(&self) -> &str {
        &self.expiry
    }
}

#[derive(Debug, Error)]
#[error("The saved Drive access token could not be read privately.")]
pub struct AccessTokenUnavailable;

#[derive(Deserialize)]
struct TokenFields<'a> {
    access_token: &'a str,
    expiry: &'a str,
}

fn extract(
    bytes: &[u8],
    name: &str,
    expected_root: &str,
) -> Result<DriveAccessToken, AccessTokenUnavailable> {
    let body = std::str::from_utf8(bytes).map_err(|_| AccessTokenUnavailable)?;
    let mut lines = body
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#') && !line.starts_with(';'));
    if lines
        .next()
        .and_then(|line| line.strip_prefix('[')?.strip_suffix(']'))
        != Some(name)
    {
        return Err(AccessTokenUnavailable);
    }
    let mut backend = None;
    let mut root = None;
    let mut token = None;
    for line in lines {
        if line.starts_with('[') {
            return Err(AccessTokenUnavailable);
        }
        let (key, value) = line.split_once('=').ok_or(AccessTokenUnavailable)?;
        let value = value.trim();
        let slot = match key.trim() {
            "type" => &mut backend,
            "root_folder_id" => &mut root,
            "token" => &mut token,
            "team_drive" | "service_account_file" | "service_account_credentials"
                if !value.is_empty() =>
            {
                return Err(AccessTokenUnavailable);
            }
            "shared_with_me" | "env_auth" if !value.is_empty() && value != "false" => {
                return Err(AccessTokenUnavailable);
            }
            _ => continue,
        };
        if slot.replace(value).is_some() {
            return Err(AccessTokenUnavailable);
        }
    }
    if backend != Some("drive") || root != Some(expected_root) {
        return Err(AccessTokenUnavailable);
    }
    let token: TokenFields<'_> = serde_json::from_str(token.ok_or(AccessTokenUnavailable)?)
        .map_err(|_| AccessTokenUnavailable)?;
    if token.access_token.is_empty()
        || token.access_token.len() > 4096
        || !token
            .access_token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.~+/=".contains(&b))
        || token.expiry.is_empty()
        || token.expiry.len() > 64
    {
        return Err(AccessTokenUnavailable);
    }
    Ok(DriveAccessToken {
        bearer: Zeroizing::new(token.access_token.to_owned()),
        expiry: token.expiry.to_owned(),
    })
}

/// Borrow the bearer after a pinned, authenticated Drive operation has had a
/// chance to refresh. The caller retains the same account lock through both.
#[cfg(unix)]
pub fn read_drive_access_token_after_listing(
    request: &LsJsonRequest,
    lock: &AccountConfigLock,
    expected_root: &str,
    control: &ProcessControl,
) -> Result<DriveAccessToken, AccessTokenUnavailable> {
    read_drive_access_token_with(request, lock, expected_root, control, |command| {
        crate::verify_binary_integrity(request.engine()).map_err(|_| AccessTokenUnavailable)?;
        command.spawn().map_err(|_| AccessTokenUnavailable)
    })
}

#[cfg(unix)]
fn read_drive_access_token_with(
    request: &LsJsonRequest,
    lock: &AccountConfigLock,
    expected_root: &str,
    control: &ProcessControl,
    spawn: impl FnOnce(
        &mut std::process::Command,
    ) -> Result<std::process::Child, AccessTokenUnavailable>,
) -> Result<DriveAccessToken, AccessTokenUnavailable> {
    use std::{
        fs::OpenOptions,
        io::Read,
        os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
        process::{Command, Stdio},
        time::Duration,
    };

    let config = request.config_path();
    let account_dir = config.parent().ok_or(AccessTokenUnavailable)?;
    if !request.is_drive() || lock.lock_path() != account_dir.join("config.lock") {
        return Err(AccessTokenUnavailable);
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(config)
        .map_err(|_| AccessTokenUnavailable)?;
    let meta = file.metadata().map_err(|_| AccessTokenUnavailable)?;
    // SAFETY: geteuid reads process credentials and takes no arguments.
    if !meta.is_file()
        || meta.permissions().mode() & 0o777 != 0o600
        || meta.uid() != unsafe { libc::geteuid() }
    {
        return Err(AccessTokenUnavailable);
    }
    let mut prefix = Zeroizing::new(Vec::with_capacity(4096));
    file.take(4096)
        .read_to_end(&mut prefix)
        .map_err(|_| AccessTokenUnavailable)?;
    let header = std::str::from_utf8(&prefix)
        .map_err(|_| AccessTokenUnavailable)?
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'));
    if header != Some(crate::RCLONE_ENCRYPT_HEADER) {
        return Err(AccessTokenUnavailable);
    }

    let helper = request.password_command().ok_or(AccessTokenUnavailable)?;
    let control = control.with_timeout_cap(Duration::from_secs(5));
    control.check().map_err(|_| AccessTokenUnavailable)?;
    let mut command = Command::new(request.engine().path());
    command
        .args(["config", "show", request.remote_name(), "--config"])
        .arg(config)
        .arg("--password-command")
        .arg(helper.to_rclone_space_sep_list())
        .arg("--ask-password=false")
        .env_clear()
        .envs(crate::minimal_isolated_env(Some(account_dir)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = spawn(&mut command)?;
    let bytes = capture_bounded(&mut child, &control, 32 * 1024)?;
    extract(&bytes, request.remote_name(), expected_root)
}

#[cfg(not(unix))]
pub fn read_drive_access_token_after_listing(
    _request: &LsJsonRequest,
    _lock: &AccountConfigLock,
    _expected_root: &str,
    _control: &ProcessControl,
) -> Result<DriveAccessToken, AccessTokenUnavailable> {
    Err(AccessTokenUnavailable)
}

#[cfg(unix)]
fn capture_bounded(
    child: &mut std::process::Child,
    control: &ProcessControl,
    limit: usize,
) -> Result<Zeroizing<Vec<u8>>, AccessTokenUnavailable> {
    use std::{io::Read, os::fd::AsRawFd, time::Duration};

    let result = (|| {
        let mut pipe = child.stdout.take().ok_or(AccessTokenUnavailable)?;
        let fd = pipe.as_raw_fd();
        // SAFETY: the ChildStdout owns this fd for the duration of both calls.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(AccessTokenUnavailable);
        }
        let mut output = Zeroizing::new(Vec::with_capacity(limit));
        let mut scratch = Zeroizing::new([0_u8; 4096]);
        let mut eof = false;
        loop {
            control.check().map_err(|_| AccessTokenUnavailable)?;
            if !eof {
                match pipe.read(&mut scratch[..]) {
                    Ok(0) => eof = true,
                    Ok(n) => {
                        if output.len() + n > limit {
                            return Err(AccessTokenUnavailable);
                        }
                        output.extend_from_slice(&scratch[..n]);
                        continue;
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => (),
                    Err(_) => return Err(AccessTokenUnavailable),
                }
            }
            if eof && let Some(status) = child.try_wait().map_err(|_| AccessTokenUnavailable)? {
                return if status.success() {
                    Ok(output)
                } else {
                    Err(AccessTokenUnavailable)
                };
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    })();
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    const FAKE: &str = concat!(
        "[exact]\n",
        "type = drive\n",
        "root_folder_id = parent\n",
        "client_secret = client-canary\n",
        "token = {\"access_token\":\"bearer-canary\",\"refresh_token\":\"refresh-canary\",\"expiry\":\"2026-12-01T10:00:00Z\"}\n",
    );

    #[test]
    fn extracts_only_bearer_and_expiry_from_the_exact_remote() {
        let token = extract(FAKE.as_bytes(), "exact", "parent").unwrap();
        assert_eq!(token.bearer(), "bearer-canary");
        assert_eq!(token.expiry(), "2026-12-01T10:00:00Z");
    }

    #[test]
    fn rejects_ambiguous_or_inapplicable_config_with_safe_errors() {
        for input in [
            FAKE.replace("root_folder_id = parent", "root_folder_id = different"),
            FAKE.replace("type = drive", "type = local"),
            FAKE.replace("type = drive", "type = drive\ntype = drive"),
            FAKE.replace("[exact]", "[other]"),
            FAKE.replace("bearer-canary", "bearer canary"),
            FAKE.replace("expiry", "unknown-field"),
            format!("{FAKE}\n[other]\ntype = drive\n"),
            format!("{FAKE}\n[other=canary]\n"),
            format!("{FAKE}\nteam_drive = workspace\n"),
        ] {
            let error = extract(input.as_bytes(), "exact", "parent").err().unwrap();
            let message = format!("{error:?}: {error}");
            assert!(!message.contains("canary"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn private_reader_validates_the_account_file_before_launching_fake_rclone() {
        use std::{
            fs,
            os::unix::fs::{PermissionsExt, symlink},
            time::Duration,
        };

        let tmp = tempfile::tempdir().unwrap();
        let dir = fs::canonicalize(tmp.path()).unwrap();
        let config = dir.join("rclone.conf");
        let fake = dir.join("fake-rclone");
        let make_config = |bytes: &[u8], permissions| {
            fs::write(&config, bytes).unwrap();
            fs::set_permissions(&config, fs::Permissions::from_mode(permissions)).unwrap();
        };
        let encrypted = b"# config fixture
RCLONE_ENCRYPT_V0:
opaque
";
        make_config(encrypted, 0o600);
        fs::write(
            &fake,
            format!(
                r#"#!/bin/sh
[ "$1:$2:$3" = config:show:exact ] || exit 2
/bin/cat <<'END'
{FAKE}END
printf 'stderr-canary' >&2
"#
            ),
        )
        .unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o700)).unwrap();
        let engine = crate::EngineIdentity::for_unit_test("1.76.0", "unused", &fake, "fixture");
        let request = LsJsonRequest::new(
            engine,
            config.clone(),
            "exact",
            true,
            Some(crate::PasswordCommand::new("/usr/bin/false", vec![]).unwrap()),
        )
        .unwrap();
        let lock = AccountConfigLock::acquire(&dir.join("config.lock")).unwrap();
        let control = ProcessControl::default();
        let read = |control: &ProcessControl| {
            read_drive_access_token_with(&request, &lock, "parent", control, |command| {
                assert_eq!(command.get_program(), fake.as_os_str());
                let args = command.get_args().collect::<Vec<_>>();
                assert_eq!(args[4], config.as_os_str());
                assert!(
                    args.iter()
                        .all(|arg| !arg.to_string_lossy().contains("canary"))
                );
                command.spawn().map_err(|_| AccessTokenUnavailable)
            })
        };
        let token = read(&control).unwrap();
        assert_eq!(token.bearer(), "bearer-canary");
        assert_eq!(fs::read(&config).unwrap(), encrypted);

        let refused = |control: &ProcessControl| {
            assert!(
                read_drive_access_token_with(&request, &lock, "parent", control, |_| {
                    panic!("invalid private read must fail before spawn")
                })
                .is_err()
            );
        };
        refused(&ProcessControl::with_timeout(Duration::ZERO));
        let cancelled = ProcessControl::default();
        cancelled.cancel();
        refused(&cancelled);
        make_config(encrypted, 0o644);
        refused(&control);
        make_config(FAKE.as_bytes(), 0o600);
        refused(&control);
        fs::remove_file(&config).unwrap();
        let target = dir.join("target");
        fs::write(&target, encrypted).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
        symlink(&target, &config).unwrap();
        refused(&control);
        assert_eq!(fs::read(target).unwrap(), encrypted);
    }

    #[cfg(unix)]
    #[test]
    fn private_pipe_limits_output_and_reaps_on_timeout() {
        let capture = |script, timeout| {
            let mut child = std::process::Command::new("/bin/sh")
                .args(["-c", script])
                .env_clear()
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let result = capture_bounded(&mut child, &ProcessControl::with_timeout(timeout), 32);
            if result.is_err() {
                assert!(child.try_wait().unwrap().is_some());
            }
            result
        };
        let timeout = std::time::Duration::from_millis(200);
        let bytes = capture(
            "printf 'ordinary stdout'; printf 'stderr-canary' >&2",
            timeout,
        )
        .unwrap();
        assert_eq!(bytes.as_slice(), b"ordinary stdout");
        assert!(capture("printf '%064d' 0", timeout).is_err());
        assert!(capture("exec /bin/sleep 5", timeout).is_err());
    }
}
