//! Static, read-only inspection of repository source and manifests.
//!
//! This is a path checker, not a runtime probe: zero means "no code path was
//! found", never "no event happened on a real desktop". Runtime occupancy is
//! explicitly out of scope for the offline gate.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};

use crate::model::{
    AX_API_LINKED_CRATES, FOCUS_CAPTURE_PATHS, HOOK_INJECTION_PATHS, INPUT_SYNTHESIS_PATHS,
    OUT_OF_BOUND_SESSION_PATHS, PRIVACY_CAPTURE_PATHS, SHARED_PROCESS_ADAPTERS,
};

/// The audit crate contains detector signatures; it is never a GUI adapter.
const SELF_CRATE: &str = "emo-audit";
const DAEMON_CRATE: &str = "emo-daemon";
/// Future dedicated host binaries must be added here by an ADR, not by a
/// quiet manifest change.
const HOST_CRATES: [&str; 1] = ["emo-wechat-ax-host"];
const GUI_ADAPTERS: [&str; 1] = ["emo-channel-wechat-desktop"];

const FORBIDDEN: [(&str, &str); 22] = [
    // Focus capture.
    ("NSApplication.activate", FOCUS_CAPTURE_PATHS),
    ("activateIgnoringOtherApps", FOCUS_CAPTURE_PATHS),
    ("setFrontmost", FOCUS_CAPTURE_PATHS),
    ("AXRaise", FOCUS_CAPTURE_PATHS),
    ("SetForegroundWindow", FOCUS_CAPTURE_PATHS),
    ("SetActiveWindow", FOCUS_CAPTURE_PATHS),
    ("XSetInputFocus", FOCUS_CAPTURE_PATHS),
    // Keyboard and mouse synthesis.
    ("CGEventPost", INPUT_SYNTHESIS_PATHS),
    ("CGEventCreateKeyboardEvent", INPUT_SYNTHESIS_PATHS),
    ("CGEventCreateMouseEvent", INPUT_SYNTHESIS_PATHS),
    ("CGWarpMouseCursorPosition", INPUT_SYNTHESIS_PATHS),
    ("CGDisplayMoveCursorToPoint", INPUT_SYNTHESIS_PATHS),
    ("SendInput", INPUT_SYNTHESIS_PATHS),
    ("mouse_event", INPUT_SYNTHESIS_PATHS),
    ("keybd_event", INPUT_SYNTHESIS_PATHS),
    ("XTestFakeKeyEvent", INPUT_SYNTHESIS_PATHS),
    ("XTestFakeMotionEvent", INPUT_SYNTHESIS_PATHS),
    // Hooks, injection, and process attachment.
    ("CGEventTapCreate", HOOK_INJECTION_PATHS),
    ("SetWindowsHookEx", HOOK_INJECTION_PATHS),
    ("task_for_pid", HOOK_INJECTION_PATHS),
    ("WriteProcessMemory", HOOK_INJECTION_PATHS),
    // Privacy captures. Screenshots and clipboard text are never audited.
    ("CGWindowListCreateImage", PRIVACY_CAPTURE_PATHS),
];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceFindings {
    pub focus_capture_paths: u64,
    pub input_synthesis_paths: u64,
    pub hook_injection_paths: u64,
    pub privacy_capture_paths: u64,
    pub ax_api_linked_crates: u64,
    pub shared_process_adapters: u64,
    pub out_of_bound_session_paths: u64,
}

impl SourceFindings {
    pub fn metric(&self, name: &str) -> u64 {
        match name {
            FOCUS_CAPTURE_PATHS => self.focus_capture_paths,
            INPUT_SYNTHESIS_PATHS => self.input_synthesis_paths,
            HOOK_INJECTION_PATHS => self.hook_injection_paths,
            PRIVACY_CAPTURE_PATHS => self.privacy_capture_paths,
            AX_API_LINKED_CRATES => self.ax_api_linked_crates,
            SHARED_PROCESS_ADAPTERS => self.shared_process_adapters,
            OUT_OF_BOUND_SESSION_PATHS => self.out_of_bound_session_paths,
            _ => 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StripState {
    Normal,
    LineComment,
    BlockComment,
    String,
    Char,
    RawString(usize),
}

/// Remove comments so a mention of a forbidden API in documentation is not
/// mistaken for a behavior path. A small lexer is used instead of string
/// search: a marker such as `"/*"` inside a literal must not hide the code
/// that follows it. This is still not a Rust parser; fail-closed counts are
/// enough for the static gate.
pub fn strip_comments(source: &str) -> String {
    let chars: Vec<char> = source.chars().collect();
    let mut output = String::with_capacity(source.len());
    let mut state = StripState::Normal;
    let mut index = 0;
    while index < chars.len() {
        match state {
            StripState::Normal => {
                let next = chars.get(index + 1).copied();
                if chars[index] == '/' && next == Some('/') {
                    state = StripState::LineComment;
                    index += 2;
                    continue;
                }
                if chars[index] == '/' && next == Some('*') {
                    state = StripState::BlockComment;
                    index += 2;
                    continue;
                }
                if chars[index] == '"' {
                    output.push('"');
                    state = StripState::String;
                    index += 1;
                    continue;
                }
                if chars[index] == 'r' {
                    let mut hashes = 0;
                    let mut probe = index + 1;
                    while probe < chars.len() && chars[probe] == '#' {
                        hashes += 1;
                        probe += 1;
                    }
                    if probe < chars.len() && chars[probe] == '"' {
                        for character in &chars[index..=probe] {
                            output.push(*character);
                        }
                        state = StripState::RawString(hashes);
                        index = probe + 1;
                        continue;
                    }
                }
                if chars[index] == '\''
                    && let Some(following) = next
                    && (following == '\\' || chars.get(index + 2).copied() == Some('\''))
                {
                    output.push('\'');
                    state = StripState::Char;
                    index += 1;
                    continue;
                }
                output.push(chars[index]);
                index += 1;
            }
            StripState::LineComment => {
                if chars[index] == '\n' {
                    output.push('\n');
                    state = StripState::Normal;
                }
                index += 1;
            }
            StripState::BlockComment => {
                if chars[index] == '*' && chars.get(index + 1).copied() == Some('/') {
                    state = StripState::Normal;
                    index += 2;
                    continue;
                }
                if chars[index] == '\n' {
                    output.push('\n');
                }
                index += 1;
            }
            StripState::String | StripState::Char => {
                let quote = if state == StripState::String {
                    '"'
                } else {
                    '\''
                };
                output.push(chars[index]);
                if chars[index] == '\\' {
                    if let Some(escaped) = chars.get(index + 1) {
                        output.push(*escaped);
                        index += 2;
                    } else {
                        index += 1;
                    }
                    continue;
                }
                if chars[index] == quote || chars[index] == '\n' {
                    state = StripState::Normal;
                }
                index += 1;
            }
            StripState::RawString(hashes) => {
                output.push(chars[index]);
                if chars[index] == '"' {
                    let mut count = 0;
                    let mut probe = index + 1;
                    while count < hashes && probe < chars.len() && chars[probe] == '#' {
                        count += 1;
                        probe += 1;
                    }
                    if count == hashes {
                        for character in &chars[index + 1..probe] {
                            output.push(*character);
                        }
                        state = StripState::Normal;
                        index = probe;
                        continue;
                    }
                }
                index += 1;
            }
        }
    }
    output
}

fn rust_files(directory: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    let entries =
        fs::read_dir(directory).map_err(|_| anyhow::anyhow!("could not read source tree"))?;
    for entry in entries {
        let entry = entry.map_err(|_| anyhow::anyhow!("could not read source entry"))?;
        let path = entry.path();
        let kind = entry
            .file_type()
            .map_err(|_| anyhow::anyhow!("could not inspect source entry"))?;
        if kind.is_dir() {
            rust_files(&path, files)?;
        } else if kind.is_file() && path.extension().is_some_and(|value| value == "rs") {
            files.push(path);
        } else if !kind.is_file() {
            bail!("unsupported source tree entry");
        }
    }
    Ok(())
}

fn parse_manifest(path: &Path) -> Result<toml_edit::DocumentMut> {
    let bytes = fs::read(path).map_err(|_| anyhow::anyhow!("could not read manifest"))?;
    let text = String::from_utf8(bytes).map_err(|_| anyhow::anyhow!("invalid manifest"))?;
    text.parse()
        .map_err(|_| anyhow::anyhow!("invalid manifest"))
}

fn declared_package<'a>(name: &'a str, item: &'a toml_edit::Item) -> Option<&'a str> {
    item.as_table_like()
        .and_then(|table| table.get("package"))
        .and_then(|value| value.as_str())
        .or(Some(name))
}

fn dependency_table_mentions_adapter(
    table: &dyn toml_edit::TableLike,
    workspace_dependencies: Option<&dyn toml_edit::TableLike>,
    adapter: &str,
) -> bool {
    table.iter().any(|(name, item)| {
        if declared_package(name, item) == Some(adapter) {
            return true;
        }
        let Some(dependency) = item.as_table_like() else {
            return false;
        };
        dependency
            .get("workspace")
            .and_then(|value| value.as_bool())
            == Some(true)
            && workspace_dependencies
                .and_then(|workspace| workspace.get(name))
                .is_some_and(|item| declared_package(name, item) == Some(adapter))
    })
}

fn runtime_depends_on_gui_adapter(
    manifest: &Path,
    workspace: Option<&toml_edit::DocumentMut>,
) -> Result<bool> {
    let document = parse_manifest(manifest)?;
    let workspace_dependencies = workspace
        .and_then(|document| document.get("workspace"))
        .and_then(|item| item.as_table_like())
        .and_then(|table| table.get("dependencies"))
        .and_then(|item| item.as_table_like());
    let mut depends = document
        .get("dependencies")
        .and_then(|item| item.as_table_like())
        .is_some_and(|dependencies| {
            GUI_ADAPTERS.iter().any(|adapter| {
                dependency_table_mentions_adapter(dependencies, workspace_dependencies, adapter)
            })
        });
    if let Some(targets) = document.get("target").and_then(|item| item.as_table_like()) {
        for (_, target) in targets.iter() {
            let Some(target) = target.as_table_like() else {
                continue;
            };
            if let Some(dependencies) = target
                .get("dependencies")
                .and_then(|item| item.as_table_like())
            {
                depends |= GUI_ADAPTERS.iter().any(|adapter| {
                    dependency_table_mentions_adapter(dependencies, workspace_dependencies, adapter)
                });
            }
        }
    }
    Ok(depends)
}

/// Inspect a workspace's `crates/` tree. The default source root is the
/// repository that contains emo-audit; tests pass an isolated fixture.
pub fn inspect(source_root: &Path) -> Result<SourceFindings> {
    let crates_dir = source_root.join("crates");
    let entries =
        fs::read_dir(&crates_dir).map_err(|_| anyhow::anyhow!("could not read crate directory"))?;
    let workspace_manifest = source_root.join("Cargo.toml");
    let workspace = workspace_manifest
        .is_file()
        .then(|| parse_manifest(&workspace_manifest))
        .transpose()?;
    let mut findings = SourceFindings::default();
    let mut ax_crates = 0_u64;
    let mut outside_host = 0_u64;
    let mut shared = 0_u64;
    for entry in entries {
        let entry = entry.map_err(|_| anyhow::anyhow!("could not read crate entry"))?;
        let kind = entry
            .file_type()
            .map_err(|_| anyhow::anyhow!("could not inspect crate entry"))?;
        if !kind.is_dir() {
            continue;
        }
        let crate_dir = entry.path();
        let crate_name = crate_dir
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("");
        if crate_name == SELF_CRATE || crate_name.starts_with('.') {
            continue;
        }
        let src_dir = crate_dir.join("src");
        if !src_dir.is_dir() {
            continue;
        }
        let mut files = Vec::new();
        rust_files(&src_dir, &mut files)?;
        let mut ax_here = false;
        let mut daemon_uses_ax = false;
        for file in files {
            let bytes =
                fs::read(&file).map_err(|_| anyhow::anyhow!("could not read source file"))?;
            let text =
                String::from_utf8(bytes).map_err(|_| anyhow::anyhow!("invalid source file"))?;
            let checked = strip_comments(&text);
            for (token, metric) in FORBIDDEN {
                findings.increment(metric, checked.matches(token).count() as u64);
            }
            if checked.contains("AXIsProcessTrusted") || checked.contains("AXUIElement") {
                ax_here = true;
                daemon_uses_ax |= crate_name == DAEMON_CRATE;
            }
        }
        ax_crates += u64::from(ax_here);
        let gui_dep =
            runtime_depends_on_gui_adapter(&crate_dir.join("Cargo.toml"), workspace.as_ref())?;
        if gui_dep && !HOST_CRATES.contains(&crate_name) {
            outside_host += 1;
            if crate_name == DAEMON_CRATE {
                shared = 1;
            }
        }
        if daemon_uses_ax {
            shared = 1;
        }
    }
    findings.ax_api_linked_crates = ax_crates;
    findings.out_of_bound_session_paths = outside_host;
    findings.shared_process_adapters = shared;
    Ok(findings)
}

impl SourceFindings {
    fn increment(&mut self, metric: &str, amount: u64) {
        match metric {
            FOCUS_CAPTURE_PATHS => self.focus_capture_paths += amount,
            INPUT_SYNTHESIS_PATHS => self.input_synthesis_paths += amount,
            HOOK_INJECTION_PATHS => self.hook_injection_paths += amount,
            PRIVACY_CAPTURE_PATHS => self.privacy_capture_paths += amount,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comments_do_not_become_behavior_paths() {
        let source = "// CGEventPost is forbidden\n//! AXRaise is forbidden\nlet safe = 1;\n";
        assert_eq!(strip_comments(source), "\n\nlet safe = 1;\n");
    }

    #[test]
    fn string_literals_are_not_treated_as_comments() {
        let source = "let marker = \"//\"; CGEventPost();\n";
        let stripped = strip_comments(source);
        assert!(stripped.contains("CGEventPost()"));
    }

    #[test]
    fn block_markers_in_string_literals_do_not_hide_code() {
        let source = "let marker = \"/*\"; CGEventPost();\n";
        let stripped = strip_comments(source);
        assert!(stripped.contains("CGEventPost()"));
        assert!(stripped.contains("\"/*\""));
    }

    #[test]
    fn raw_string_markers_do_not_hide_code() {
        let source = "let marker = r#\"/* //\"#; CGEventPost();\n";
        let stripped = strip_comments(source);
        assert!(stripped.contains("CGEventPost()"));
    }

    fn fixture_workspace(root: &Path, workspace: &str, manifest: &str) {
        let crate_dir = root.join("crates/emo-daemon/src");
        fs::create_dir_all(&crate_dir).unwrap();
        fs::write(root.join("Cargo.toml"), workspace).unwrap();
        fs::write(root.join("crates/emo-daemon/Cargo.toml"), manifest).unwrap();
        fs::write(crate_dir.join("lib.rs"), "pub fn safe() {}\n").unwrap();
    }

    #[test]
    fn workspace_inherited_gui_dependency_is_detected() {
        let temp = tempfile::tempdir().unwrap();
        fixture_workspace(
            temp.path(),
            "[workspace]\nmembers = [\"crates/emo-daemon\"]\n\n[workspace.dependencies]\nemo-channel-wechat-desktop = { path = \"crates/emo-channel-wechat-desktop\" }\n",
            "[package]\nname = \"emo-daemon\"\n\n[dependencies]\nemo-channel-wechat-desktop.workspace = true\n",
        );
        let findings = inspect(temp.path()).unwrap();
        assert_eq!(findings.shared_process_adapters, 1);
        assert_eq!(findings.out_of_bound_session_paths, 1);
    }

    #[test]
    fn renamed_gui_dependency_is_detected() {
        let temp = tempfile::tempdir().unwrap();
        fixture_workspace(
            temp.path(),
            "[workspace]\nmembers = [\"crates/emo-daemon\"]\n",
            "[package]\nname = \"emo-daemon\"\n\n[dependencies]\nwechat = { package = \"emo-channel-wechat-desktop\", path = \"../emo-channel-wechat-desktop\" }\n",
        );
        let findings = inspect(temp.path()).unwrap();
        assert_eq!(findings.shared_process_adapters, 1);
    }

    #[test]
    fn target_specific_gui_dependency_is_detected() {
        let temp = tempfile::tempdir().unwrap();
        fixture_workspace(
            temp.path(),
            "[workspace]\nmembers = [\"crates/emo-daemon\"]\n",
            "[package]\nname = \"emo-daemon\"\n\n[target.'cfg(target_os = \"macos\")'.dependencies]\nemo-channel-wechat-desktop = { path = \"../emo-channel-wechat-desktop\" }\n",
        );
        let findings = inspect(temp.path()).unwrap();
        assert_eq!(findings.shared_process_adapters, 1);
    }

    #[test]
    fn source_scanner_ignores_itself() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let findings = inspect(&root).unwrap();
        assert_eq!(findings.focus_capture_paths, 0);
        assert_eq!(findings.input_synthesis_paths, 0);
        assert_eq!(findings.hook_injection_paths, 0);
        assert_eq!(findings.privacy_capture_paths, 0);
    }
}
