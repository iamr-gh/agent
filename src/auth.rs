//! Agent-owned Codex OAuth profile. The model transport only sees access credentials.
mod browser;
mod oauth;

use crate::engine::{atomic_write, check_interrupt};
use llm_api::{Client, Result};
use serde_json::Value;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const LIMIT: u64 = 1024 * 1024;
const PROFILE: &str = "codex-auth.json";

pub fn codex_client() -> Result<Client> {
    let credentials = codex_credentials()?;
    Client::codex(credentials.token, credentials.account)
}

pub(crate) struct CodexCredentials {
    pub token: String,
    pub account: String,
}

impl CodexCredentials {
    fn new(token: String, account: String) -> Result<Self> {
        if token.is_empty()
            || !token.bytes().all(|b| b.is_ascii_graphic())
            || account.is_empty()
            || account.len() > 1024
            || !account.bytes().all(|b| b.is_ascii_graphic())
        {
            return Err("Codex requires a valid access token and printable account ID".into());
        }
        Ok(Self { token, account })
    }
}

fn home() -> Result<PathBuf> {
    match std::env::var_os("AGENT_HOME") {
        Some(home) => Ok(PathBuf::from(home)),
        None => {
            Ok(PathBuf::from(std::env::var_os("HOME").ok_or("HOME is required")?).join(".agent"))
        }
    }
}

pub(crate) fn login(device_auth: bool) -> Result<()> {
    let home = home()?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&home)?;
    let dir = open_home(&home)?;
    let path = home.join(PROFILE);
    check_destination(&path)?;
    let profile = if device_auth {
        oauth::device_login()?
    } else {
        browser::login()?
    };
    // Don't block a different process from refreshing while we wait for browser approval.
    let _lock = lock(dir)?;
    check_destination(&path)?;
    save(&path, &profile)?;
    println!("Signed in to Codex. Start or restart ag to use this login.");
    Ok(())
}

pub(crate) fn codex_credentials() -> Result<CodexCredentials> {
    use std::env::{VarError, var};
    match (var("CODEX_ACCESS_TOKEN"), var("CODEX_ACCOUNT_ID")) {
        (Ok(token), Ok(account)) => return CodexCredentials::new(token, account),
        (Err(VarError::NotPresent), Err(VarError::NotPresent)) => {}
        _ => return Err("set both CODEX_ACCESS_TOKEN and CODEX_ACCOUNT_ID, or neither".into()),
    }
    load(&home()?, oauth::refresh).map_err(|error| {
        if error.is::<llm_api::Cancelled>() {
            error
        } else if missing(error.as_ref()) {
            "No Codex login. Run `ag login` to sign in with ChatGPT.".into()
        } else {
            format!("Codex login unavailable: {error}. Run `ag login` to sign in again.").into()
        }
    })
}

fn load(home: &Path, refresh: impl FnOnce(&str) -> Result<Value>) -> Result<CodexCredentials> {
    let path = home.join(PROFILE);
    let profile = read_profile(&path)?;
    if fresh(&profile)? {
        return credentials(&profile);
    }
    // Refresh tokens rotate. Re-read while holding a cross-process lock so only
    // one agent can spend the current token, and serialize against explicit login.
    let _lock = lock(open_home(home)?)?;
    let profile = read_profile(&path)?;
    let current = credentials(&profile)?;
    if fresh(&profile)? {
        return Ok(current);
    }
    let token = profile["refresh_token"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("saved access token expired and has no refresh token")?;
    check_interrupt()?;
    let updated = refresh(token)?;
    let new = credentials(&updated)?;
    if new.account != current.account {
        return Err("refreshed Codex credentials belong to another account".into());
    }
    // Persist a rotated token even if Ctrl-C arrived during its exchange.
    save(&path, &updated)?;
    check_interrupt()?;
    Ok(new)
}

fn open_home(home: &Path) -> Result<File> {
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(home)?;
    let meta = dir.metadata()?;
    // SAFETY: getuid only reads the current real user ID.
    if meta.uid() != unsafe { libc::getuid() } || meta.mode() & 0o022 != 0 {
        return Err("AGENT_HOME must be user-owned and not writable by group or others".into());
    }
    Ok(dir)
}

fn lock(dir: File) -> Result<File> {
    loop {
        check_interrupt()?;
        // SAFETY: dir owns the open directory descriptor.
        if unsafe { libc::flock(dir.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(dir);
        }
        let error = io::Error::last_os_error();
        match error.kind() {
            io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(100)),
            io::ErrorKind::Interrupted => {}
            _ => return Err(error.into()),
        }
    }
}

fn missing(error: &(dyn std::error::Error + 'static)) -> bool {
    error
        .downcast_ref::<io::Error>()
        .is_some_and(|e| e.kind() == io::ErrorKind::NotFound)
}

// atomic_write preserves an existing file's mode, so reject unsafe destinations.
fn check_destination(path: &Path) -> Result<()> {
    match open_private(path) {
        Ok(_) => Ok(()),
        Err(error) if missing(error.as_ref()) => Ok(()),
        Err(error) => Err(error),
    }
}

fn open_private(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    // SAFETY: getuid only reads the current process's real user ID.
    if !meta.is_file() || meta.uid() != unsafe { libc::getuid() } || meta.mode() & 0o077 != 0 {
        return Err("Codex auth must be a private, user-owned regular file".into());
    }
    Ok(file)
}

fn read_profile(path: &Path) -> Result<Value> {
    let mut bytes = Vec::new();
    open_private(path)?
        .take(LIMIT + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > LIMIT {
        return Err("Codex auth file exceeds 1 MiB".into());
    }
    let data: Value = serde_json::from_slice(&bytes).map_err(|_| "invalid Codex auth JSON")?;
    if data["version"] != 1 {
        return Err("unsupported Codex auth schema".into());
    }
    Ok(data)
}

fn now_ms() -> Result<u64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_millis()
        .try_into()?)
}

#[cfg(test)]
fn from_file(path: &Path) -> Result<CodexCredentials> {
    let profile = read_profile(path)?;
    if !fresh(&profile)? {
        return Err("stale auth profile".into());
    }
    credentials(&profile)
}

fn fresh(data: &Value) -> Result<bool> {
    Ok(data["expires_at_ms"]
        .as_u64()
        .ok_or("missing Codex token expiry")?
        >= now_ms()? + 60_000)
}

fn credentials(data: &Value) -> Result<CodexCredentials> {
    CodexCredentials::new(
        data["access_token"]
            .as_str()
            .ok_or("missing Codex access token")?
            .into(),
        data["account_id"]
            .as_str()
            .ok_or("missing Codex account ID")?
            .into(),
    )
}

fn save(path: &Path, profile: &Value) -> Result<()> {
    credentials(profile)?;
    if !fresh(profile)? {
        return Err("OAuth returned an expired or near-expiry access token".into());
    }
    let content = profile.to_string();
    if content.len() as u64 > LIMIT {
        return Err("Codex auth file exceeds 1 MiB".into());
    }
    atomic_write(path, &content)
}

#[cfg(test)]
#[path = "../tests/unit/auth.rs"]
mod tests;
