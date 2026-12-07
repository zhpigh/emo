//! Codex reference Harness plugin.
//!
//! A Harness plugin returns a declarative integration plan. The emo host, not
//! the plugin, authorizes paths and performs locked, rollback-capable writes.

use std::io;
use std::path::{Path, PathBuf};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use emo_plugin_host::{
    MAX_FRAME_BYTES, ProtocolRequest, ProtocolResponse, read_protocol_frame, zeroize_json_strings,
};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use zeroize::{Zeroize, Zeroizing};

#[tokio::main]
async fn main() -> io::Result<()> {
    let mut stdin = tokio::io::stdin();
    let Some(mut line) = read_protocol_frame(&mut stdin).await? else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid plugin request frame",
        ));
    };
    let mut request: ProtocolRequest = serde_json::from_slice(&line)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid plugin request"))?;
    line.zeroize();
    let (result, error_code) = if request.protocol_version == 1 && request.method == "harness.plan"
    {
        match plan(request.params) {
            Ok(result) => (result, None),
            Err(_) => (Value::Null, Some("invalid_params".into())),
        }
    } else {
        zeroize_json_strings(&mut request.params);
        (Value::Null, Some("unsupported_method".into()))
    };
    let mut response = ProtocolResponse {
        protocol_version: 1,
        request_id: request.request_id,
        ok: error_code.is_none(),
        result,
        error_code,
    };
    let serialized = serde_json::to_vec(&response);
    let mut encoded = match serialized {
        Ok(encoded) => Zeroizing::new(encoded),
        Err(error) => {
            zeroize_json_strings(&mut response.result);
            if let Some(error_code) = &mut response.error_code {
                error_code.zeroize();
            }
            return Err(io::Error::new(io::ErrorKind::InvalidData, error));
        }
    };
    zeroize_json_strings(&mut response.result);
    if let Some(error_code) = &mut response.error_code {
        error_code.zeroize();
    }
    if encoded.len() >= MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "plugin response too large",
        ));
    }
    encoded.push(b'\n');
    let mut stdout = tokio::io::stdout();
    stdout.write_all(&encoded).await?;
    stdout.flush().await
}

fn plan(mut params: Value) -> Result<Value, ()> {
    let result = plan_validated(&params);
    zeroize_json_strings(&mut params);
    result
}

fn plan_validated(params: &Value) -> Result<Value, ()> {
    let user_home = absolute_path(params, "user_home")?;
    let emo_home = absolute_path(params, "emo_home")?;
    let mcp_command = absolute_path(params, "mcp_command")?;
    let explicit = params
        .get("codex_home_explicit")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let codex_home = match params.get("codex_home").and_then(Value::as_str) {
        Some(value) => PathBuf::from(value),
        None => user_home.join(".codex"),
    };
    if !codex_home.is_absolute() {
        return Err(());
    }
    let path_entries: Vec<PathBuf> = params
        .get("path_entries")
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(Value::as_str)
                .map(PathBuf::from)
                .collect()
        })
        .unwrap_or_default();
    let mut evidence = Vec::new();
    if explicit {
        evidence.push(format!("CODEX_HOME={}", codex_home.display()));
    }
    if codex_home.is_dir() {
        evidence.push(format!("found {}", codex_home.display()));
    }
    if let Some(path) = find_executable(&path_entries, "codex") {
        evidence.push(format!("found {} on PATH", path.display()));
    }
    if evidence.is_empty() {
        return Ok(json!({
            "plugin_id": "codex",
            "label": "Codex",
            "detected": false,
            "evidence": [],
            "writes": [],
            "restart": "Restart Codex after the host applies this plan."
        }));
    }
    let config_path = codex_home.join("config.toml");
    let skill_path = codex_home.join("skills/emo/SKILL.md");
    let config = build_config(&config_path, &mcp_command, &emo_home)?;
    let guide = guide_text();
    let mut config_base64 = Zeroizing::new(BASE64.encode(config.as_bytes()));
    let value = json!({
        "plugin_id": "codex",
        "label": "Codex",
        "detected": true,
        "evidence": evidence,
        "writes": [
            {"path": config_path, "bytes_base64": config_base64.as_str(), "mode": 0o600},
            {"path": skill_path, "bytes_base64": BASE64.encode(guide.as_bytes()), "mode": 0o644}
        ],
        "restart": "Restart Codex so it loads the emo MCP server."
    });
    config_base64.zeroize();
    Ok(value)
}

fn absolute_path(params: &Value, key: &str) -> Result<PathBuf, ()> {
    let path = PathBuf::from(params.get(key).and_then(Value::as_str).ok_or(())?);
    if path.is_absolute() {
        Ok(path)
    } else {
        Err(())
    }
}

fn find_executable(entries: &[PathBuf], name: &str) -> Option<PathBuf> {
    entries.iter().find_map(|directory| {
        let candidate = directory.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        if is_executable(&candidate) {
            Some(candidate)
        } else {
            None
        }
    })
}

fn is_executable(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .map(|metadata| metadata.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn build_config(path: &Path, mcp_command: &Path, emo_home: &Path) -> Result<Zeroizing<String>, ()> {
    let existing = if path.exists() {
        Some(Zeroizing::new(
            std::fs::read_to_string(path).map_err(|_| ())?,
        ))
    } else {
        None
    };
    let mut document = match &existing {
        Some(text) => text.parse::<toml_edit::DocumentMut>().map_err(|_| ())?,
        None => toml_edit::DocumentMut::new(),
    };
    if !document.contains_key("mcp_servers") {
        document["mcp_servers"] = toml_edit::Item::Table(toml_edit::Table::new());
    }
    let servers = document["mcp_servers"].as_table_mut().ok_or(())?;
    let mut emo = toml_edit::Table::new();
    emo["command"] = toml_edit::value(mcp_command.to_string_lossy().as_ref());
    emo["args"] = toml_edit::value(toml_edit::Array::new());
    let mut env = toml_edit::Table::new();
    env["EMO_HOME"] = toml_edit::value(emo_home.to_string_lossy().as_ref());
    emo["env"] = toml_edit::Item::Table(env);
    servers["emo"] = toml_edit::Item::Table(emo);
    Ok(Zeroizing::new(document.to_string()))
}

// The overlay replaces the built-in Codex Skill, not the shared guide. Ship the
// same safety contract and resolve the guide through the configured MCP home;
// never interpolate an operator-supplied path as executable Markdown or YAML.
fn guide_text() -> &'static str {
    concat!(
        "---\nname: emo\ndescription: Use the local emo daemon through its standard MCP or CLI entry points.\n---\n\n",
        "# emo\n\nRead GUIDE.md in the exact absolute home configured by the trusted emo MCP server entry before use. ",
        "For the release-matched authority, template or schema, invoke the trusted sibling emo executable with ",
        "`--home <home> access-guide` (optionally `--format manifest` or `--format schema`); <home> is the same configured absolute path. ",
        "The schema validates only the unexpanded release template, not your native configuration.\n\n",
        include_str!("../../../docs/assets/emo-portable-quickstart.md")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_plan_preserves_existing_config_and_returns_only_declarative_writes() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let codex = home.join(".codex");
        std::fs::create_dir_all(&codex).unwrap();
        std::fs::write(codex.join("config.toml"), "# keep\nmodel = \"x\"\n").unwrap();
        let mcp = temp.path().join("bin/emo-mcp");
        let emo = temp.path().join("emo");
        let value = plan(json!({
            "user_home": home,
            "emo_home": emo,
            "mcp_command": mcp,
            "codex_home_explicit": false,
            "path_entries": []
        }))
        .unwrap();
        assert!(value["detected"].as_bool().unwrap());
        let writes = value["writes"].as_array().unwrap();
        assert_eq!(writes.len(), 2);
        let config = BASE64
            .decode(writes[0]["bytes_base64"].as_str().unwrap().as_bytes())
            .unwrap();
        let config = String::from_utf8(config).unwrap();
        assert!(config.contains("# keep"));
        assert!(config.contains("[mcp_servers.emo]"));
        assert!(!config.contains("body"));
        let guide = BASE64
            .decode(writes[1]["bytes_base64"].as_str().unwrap().as_bytes())
            .unwrap();
        let guide = String::from_utf8(guide).unwrap();
        assert!(guide.contains("emo 客户端不持久化消息"));
    }

    #[cfg(unix)]
    #[test]
    fn executable_detection_requires_an_executable_file() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let candidate = temp.path().join("codex");
        std::fs::write(&candidate, b"fixture").unwrap();
        std::fs::set_permissions(&candidate, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(!is_executable(&candidate));
        std::fs::set_permissions(&candidate, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(is_executable(&candidate));
        assert_eq!(
            find_executable(&[temp.path().to_path_buf()], "codex"),
            Some(candidate)
        );
    }

    #[test]
    fn absent_codex_installation_produces_no_writes() {
        let temp = tempfile::tempdir().unwrap();
        let value = plan(json!({
            "user_home": temp.path(),
            "emo_home": temp.path().join("emo"),
            "mcp_command": temp.path().join("emo-mcp"),
            "codex_home_explicit": false,
            "path_entries": []
        }))
        .unwrap();
        assert!(!value["detected"].as_bool().unwrap());
        assert_eq!(value["writes"].as_array().unwrap().len(), 0);
    }
}
