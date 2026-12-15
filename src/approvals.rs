use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;
use std::fs::{self, DirBuilder};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::Path;

const FILE_NAME: &str = "approvals.json";

/// Only complete two-choice tool prompts without truncation or policy caveats are reusable.
pub fn eligible(request: &Value) -> bool {
    if request.get("method").and_then(Value::as_str) != Some("select") {
        return false;
    }
    let Some(title) = request.get("title").and_then(Value::as_str) else {
        return false;
    };
    let Some(tool) = title.strip_prefix("Allow tool: ") else {
        return false;
    };
    let first_line = tool.split('\n').next();
    if !first_line.is_some_and(|line| line.bytes().any(|byte| !byte.is_ascii_whitespace()))
        || title.contains("ch elided")
        || title.contains("\nProvider safety checks:")
        || title.contains("\nReason:")
    {
        return false;
    }
    matches!(
        request.get("options").and_then(Value::as_array).map(Vec::as_slice),
        Some([approve, deny]) if approve.as_str() == Some("Approve") && deny.as_str() == Some("Deny")
    )
}

/// Read the version-1 approval list each time so manual revocations take effect immediately.
pub fn list(session_dir: &Path) -> Result<Vec<String>> {
    let path = session_dir.join(FILE_NAME);
    match fs::metadata(&path) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => bail!("Approval list is not a file: {}", path.display()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("inspect approval list {}", path.display())),
    }

    let content = fs::read(&path).with_context(|| format!("read approval list {}", path.display()))?;
    let data: Value = serde_json::from_slice(&content)
        .with_context(|| format!("Invalid approval list: {}", path.display()))?;
    if data.get("version") != Some(&Value::from(1)) {
        bail!("Invalid approval list: {}", path.display());
    }
    let commands = data
        .get("commands")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("Invalid approval list: {}", path.display()))?;
    commands
        .iter()
        .map(|title| {
            title
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| anyhow!("Invalid approval entry: {}", path.display()))
        })
        .collect()
}

pub fn matches(session_dir: &Path, request: &Value) -> Result<bool> {
    if !eligible(request) {
        return Ok(false);
    }
    let title = request
        .get("title")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("Eligible approval is missing its title"))?;
    Ok(list(session_dir)?.iter().any(|saved| saved == title))
}

/// Atomically replace the file after writing a complete grant to a private temporary file.
/// Existing grants are idempotent; ineligible requests return an error and never persist.
pub fn remember(session_dir: &Path, request: &Value) -> Result<bool> {
    if !eligible(request) {
        bail!("Only complete tool approvals can be remembered");
    }
    let title = request
        .get("title")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("Eligible approval is missing its title"))?;
    let mut commands = list(session_dir)?;
    if commands.iter().any(|saved| saved == title) {
        return Ok(true);
    }
    commands.push(title.to_owned());

    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(session_dir)
        .with_context(|| format!("create approval directory {}", session_dir.display()))?;
    fs::set_permissions(session_dir, fs::Permissions::from_mode(0o700))
        .with_context(|| format!("secure approval directory {}", session_dir.display()))?;

    let mut temporary = tempfile::NamedTempFile::new_in(session_dir)
        .with_context(|| format!("create temporary approval file in {}", session_dir.display()))?;
    temporary
        .as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))
        .context("secure temporary approval file")?;
    let content = serde_json::to_vec(&serde_json::json!({ "version": 1, "commands": commands }))
        .context("encode approval list")?;
    temporary.write_all(&content).context("write approval list")?;
    temporary.write_all(b"\n").context("finish approval list")?;
    temporary.as_file().sync_all().context("sync approval list")?;
    temporary
        .persist(session_dir.join(FILE_NAME))
        .with_context(|| format!("replace approval list in {}", session_dir.display()))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::{eligible, list, matches, remember};
    use serde_json::{Value, json};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn request(title: &str) -> Value {
        json!({ "method": "select", "title": title, "options": ["Approve", "Deny"] })
    }

    #[test]
    fn accepts_only_complete_uncaveated_tool_prompts() {
        assert!(eligible(&request("Allow tool: browser")));
        assert!(eligible(&request("Allow tool: bash\n$ echo hello")));
        for title in [
            "Allow tool: \n$ echo",
            "Allow tool:   \n$ echo",
            "Allow tool: bash\nReason: policy",
            "Allow tool: bash\nProvider safety checks: check",
            "Allow tool: bash (200 ch elided)",
            "Allow Tool: bash",
        ] {
            assert!(!eligible(&request(title)), "{title}");
        }
        assert!(!eligible(&json!({"method": "confirm", "title": "Allow tool: bash", "options": ["Approve", "Deny"]})));
        assert!(!eligible(&json!({"method": "select", "title": "Allow tool: bash", "options": ["Approve"]})));
        assert!(!eligible(&json!({"method": "select", "title": "Allow tool: bash", "options": ["Deny", "Approve"]})));
        assert!(!eligible(&json!({"method": "select", "options": ["Approve", "Deny"]})));
    }

    #[test]
    fn grants_match_full_titles_and_revocations_are_immediate() {
        let temp = tempfile::tempdir().expect("create test directory");
        let session = temp.path().join("session");
        let bash = request("Allow tool: bash\n$ echo hello");
        let different = request("Allow tool: bash\n$ echo goodbye");
        assert_eq!(list(&session).expect("absent approval list"), Vec::<String>::new());
        assert!(!matches(&session, &bash).expect("absent grant"));
        assert!(remember(&session, &bash).expect("save grant"));
        assert!(remember(&session, &bash).expect("duplicate grant"));
        assert_eq!(list(&session).expect("read grant"), vec!["Allow tool: bash\n$ echo hello"]);
        assert!(matches(&session, &bash).expect("exact grant"));
        assert!(!matches(&session, &different).expect("different arguments"));
        assert_eq!(fs::metadata(&session).expect("directory metadata").permissions().mode() & 0o777, 0o700);
        let file = session.join("approvals.json");
        assert_eq!(fs::metadata(&file).expect("file metadata").permissions().mode() & 0o777, 0o600);
        fs::write(&file, b"{\"version\":1,\"commands\":[]}").expect("remove grant");
        assert!(!matches(&session, &bash).expect("revoked grant"));
        assert!(remember(&session, &different).expect("save different grant"));
        assert_eq!(list(&session).expect("read new grant"), vec!["Allow tool: bash\n$ echo goodbye"]);
    }

    #[test]
    fn malformed_lists_are_errors_and_never_overwritten() {
        let temp = tempfile::tempdir().expect("create test directory");
        let file = temp.path().join("approvals.json");
        let grant = request("Allow tool: bash");
        for malformed in [
            "not json",
            "null",
            "{\"version\":2,\"commands\":[]}",
            "{\"version\":1,\"commands\":{\"0\":\"bash\"}}",
            "{\"version\":1,\"commands\":[12]}",
        ] {
            fs::write(&file, malformed).expect("write malformed list");
            assert!(list(temp.path()).is_err(), "{malformed}");
            assert!(matches(temp.path(), &grant).is_err(), "{malformed}");
            assert!(remember(temp.path(), &grant).is_err(), "{malformed}");
            assert_eq!(fs::read_to_string(&file).expect("preserved file"), malformed);
        }
        fs::remove_file(&file).expect("remove malformed list");
        fs::create_dir(&file).expect("make non-file list");
        assert!(list(temp.path()).is_err());
        assert!(remember(temp.path(), &grant).is_err());
        assert!(remember(temp.path(), &request("Allow tool: bash\nReason: policy")).is_err());
    }
}
