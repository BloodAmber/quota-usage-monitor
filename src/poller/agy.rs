use super::*;
use std::process::Stdio;

const PROFILE_TOKEN: &str = "antigravity-acp/antigravity-oauth-token";

fn profile_in(root: &Path) -> Option<PathBuf> {
    let mut profiles = std::fs::read_dir(root)
        .ok()?
        .flatten()
        .filter(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            name.len() == 64 && name.bytes().all(|c| c.is_ascii_hexdigit())
        })
        .map(|e| e.path().join(PROFILE_TOKEN))
        .filter(|p| p.is_file());
    let first = profiles.next()?;
    profiles.next().is_none().then_some(first)
}

fn discover_profile() -> Option<PathBuf> {
    profile_in(&dirs::home_dir()?.join(".t3/userdata/providers/antigravity"))
}

// Keep one account source for the process lifetime, including after logout.
fn profile() -> Option<PathBuf> {
    static SELECTED: OnceLock<Option<PathBuf>> = OnceLock::new();
    SELECTED.get_or_init(discover_profile).clone()
}

fn standalone_file() -> Option<PathBuf> {
    Some(dirs::home_dir()?.join(".gemini/antigravity-cli/antigravity-oauth-token"))
}

pub(crate) fn activity_dir() -> Option<PathBuf> {
    Some(profile().or_else(standalone_file)?.parent()?.to_owned())
}

fn executable() -> Option<PathBuf> {
    let home = dirs::home_dir()?;
    [
        home.join(".local/bin"),
        home.join(".gemini/antigravity/bin"),
    ]
    .into_iter()
    .chain(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ))
    .filter(|p| p.is_absolute())
    .map(|p| p.join("agy.exe"))
    .find(|p| p.is_file())
}

pub(super) fn available() -> bool {
    discover_profile().is_some()
        || read_antigravity_credentials().is_some()
        || standalone_file().is_some_and(|p| p.is_file())
}

pub(super) fn watch() -> CredentialWatchSnapshot {
    if let Some(path) = profile() {
        return vec![file_credential_watch_signature(&path)];
    }
    let mut snapshot = vec![antigravity_credential_watch_signature()];
    if let Some(path) = standalone_file() {
        snapshot.push(file_credential_watch_signature(&path));
    }
    if let Some(path) = executable() {
        snapshot.push(file_credential_watch_signature(&path));
    }
    snapshot
}

pub(super) fn poll() -> Option<Result<UsageData, PollError>> {
    if let Some(path) = profile() {
        diagnose::log("Antigravity: using T3 Code profile");
        return Some(poll_profile(&path));
    }
    if let Some(path) = standalone_file().filter(|p| p.is_file()) {
        if let Some(data) = executable().and_then(|exe| cli_usage(&exe, true)) {
            return Some(Ok(data));
        }
        return Some(poll_profile(&path));
    }
    let exe = executable()?;
    diagnose::log("Antigravity: querying agy usage");
    cli_usage(&exe, false).map(Ok)
}

fn poll_profile(path: &Path) -> Result<UsageData, PollError> {
    let bytes = std::fs::read(path).map_err(|_| PollError::NoCredentials)?;
    let auth: AntigravityAuthFile =
        serde_json::from_slice(&bytes).map_err(|_| PollError::RequestFailed)?;
    if auth.token.access_token.is_empty() {
        return Err(PollError::NoCredentials);
    }
    fetch_antigravity_usage(&auth.token.access_token)
}

fn cli_usage(exe: &Path, file_storage: bool) -> Option<UsageData> {
    let timeout = Duration::from_secs(30);
    let start = std::time::Instant::now();
    let mut command = Command::new(exe);
    if file_storage {
        command.env("AGY_ACP_FORCE_FILE_STORAGE", "1");
    }
    let mut child = command
        .args(["usage", "--json"])
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if stdout.take(262145).read_to_end(&mut bytes).is_ok() && bytes.len() <= 262144 {
            let _ = tx.send(bytes);
        }
    });
    if !wait_for_cli_command(&mut child, timeout) {
        return None;
    }
    parse(
        &rx.recv_timeout(timeout.saturating_sub(start.elapsed()))
            .ok()?,
    )
}

fn parse(bytes: &[u8]) -> Option<UsageData> {
    #[derive(Deserialize)]
    struct Response {
        status: String,
        command: Payload,
    }
    #[derive(Deserialize)]
    struct Payload {
        data: AntigravityQuotaSummaryResponse,
    }
    let response: Response = serde_json::from_slice(bytes).ok()?;
    if response.status != "SUCCESS" {
        return None;
    }
    antigravity_usage_from_summary(response.command.data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_windows() {
        let json = r#"{"status":"SUCCESS","command":{"data":{"groups":[
            {"name":"other","buckets":[{"window":"5h","remaining_fraction":0.0}]},
            {"name":"Gemini","buckets":[{"window":"5h","remaining_fraction":0.75,
            "reset_time":"2026-12-18T10:00:00Z"},{"window":"weekly","remaining_fraction":0.5}]}]}}}"#;
        let data = parse(json.as_bytes()).unwrap();
        assert_eq!(data.session.percentage, 25.0);
        assert!(data.session.resets_at.is_some());
        assert_eq!(data.weekly.percentage, 50.0);
        assert!(parse(json.replace("SUCCESS", "ERROR").as_bytes()).is_none());
        assert!(parse(b"{}").is_none());
        assert!(parse(json.replace("Gemini", "Claude and GPT models").as_bytes()).is_none());
        assert!(parse(br#"{"status":"SUCCESS","command":{"data":{"groups":[]}}}"#).is_none());
    }

    #[test]
    fn ambiguous_profiles_are_not_selected() {
        let dir = std::env::temp_dir().join(format!("quota-agy-test-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        for c in ["a", "b"] {
            let file = dir.join(c.repeat(64)).join(PROFILE_TOKEN);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, b"{}").unwrap();
            assert_eq!(profile_in(&dir), (c == "a").then_some(file));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[ignore = "requires a signed-in T3 profile with active Gemini 5h and weekly windows"]
    fn live_t3() {
        assert!(profile().is_some());
        let data = poll_antigravity().unwrap();
        assert!(data.session.resets_at.is_some());
        assert!((0.0..=100.0).contains(&data.session.percentage));
        assert!(data.weekly.resets_at.is_some());
        assert!((0.0..=100.0).contains(&data.weekly.percentage));
        assert!(
            format_simplified_chinese_line(&data.weekly, UsageWindowKind::Weekly).contains("重置")
        );
    }
}
