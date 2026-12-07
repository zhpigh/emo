use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn markdown_files(directory: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(markdown_files(&path));
        } else if path.extension().is_some_and(|extension| extension == "md") {
            files.push(path);
        }
    }
    files.sort();
    files
}

#[test]
fn subsystem_index_covers_every_page_and_crate() {
    let root = workspace_root();
    let directory = root.join("docs/subsystems");
    let index_path = directory.join("README.md");
    let index = fs::read_to_string(index_path).unwrap().to_ascii_lowercase();
    let expected_pages: BTreeSet<String> = [
        "emo-core",
        "emo-api",
        "emo-plugin-host",
        "emo-plugin-feishu",
        "emo-plugin-wecom",
        "emo-plugin-codex",
        "emo-webhook",
        "emo-daemon",
        "emo-channel-feishu",
        "emo-channel-dingtalk",
        "emo-channel-discord",
        "emo-channel-qq",
        "emo-channel-wechat-desktop",
        "emo-channel-wecom",
        "emo-channel-email",
        "emo-channel-x",
        "emo-channel-slack",
        "emo-channel-teams",
        "emo-channel-telegram",
        "emo-channel-viber",
        "emo-channel-xiaohongshu",
        "emo-channel-googlechat",
        "emo-channel-line",
        "emo-channel-whatsapp",
        "emo-channel-matrix",
        "emo-channel-mastodon",
        "emo-channel-messenger",
        "emo-channel-weibo",
        "emo-channel-bilibili",
        "emo-email-onboarding",
        "emo-cli",
        "emo-harness",
        "emo-mcp",
        "emo-store",
        "emo-onboarding",
        "emo-audit",
        "emo-testkit",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();

    let mut indexed = BTreeSet::new();
    for file in markdown_files(&directory) {
        let name = file
            .file_stem()
            .unwrap()
            .to_string_lossy()
            .to_ascii_lowercase();
        if name == "readme" {
            continue;
        }
        assert!(
            index.contains(&name),
            "docs/subsystems/README.md does not index {}",
            file.display()
        );
        indexed.insert(name);
    }
    assert_eq!(indexed, expected_pages);
}

#[test]
fn all_markdown_links_to_local_files_resolve() {
    let root = workspace_root();
    let docs = root.join("docs");
    for file in markdown_files(&docs) {
        let text = fs::read_to_string(&file).unwrap();
        let mut remainder = text.as_str();
        while let Some(start) = remainder.find("](") {
            remainder = &remainder[start + 2..];
            let Some(end) = remainder.find(')') else {
                break;
            };
            let target = remainder[..end].trim();
            remainder = &remainder[end + 1..];
            if target.is_empty()
                || target.starts_with("https://")
                || target.starts_with("http://")
                || target.starts_with('#')
            {
                continue;
            }
            let target = target.split('#').next().unwrap();
            assert!(
                file.parent().unwrap().join(target).exists(),
                "{} has a broken local link: {target}",
                file.display()
            );
        }
    }
}

#[test]
fn readme_uses_the_precise_client_promise() {
    let root = workspace_root();
    let readme = fs::read_to_string(root.join("README.md")).unwrap();
    assert!(readme.contains("emo 客户端不持久化消息"));
    assert!(!readme.contains("平台不存储消息"));
}

#[test]
fn isolation_docs_index_covers_audit_pages() {
    let root = workspace_root();
    let index = fs::read_to_string(root.join("docs/isolation/README.md")).unwrap();
    for page in [
        "findings.md",
        "isolation-backlog.md",
        "isolation-guard.json",
        "isolation.baseline.json",
        "../adr/0011-isolation-audit-and-guard.md",
    ] {
        assert!(
            index.contains(page),
            "docs/isolation/README.md does not index {page}"
        );
        assert!(
            root.join("docs/isolation").join(page).exists(),
            "docs/isolation/{page} is missing"
        );
    }
    let findings = fs::read_to_string(root.join("docs/isolation/findings.md")).unwrap();
    for grade in [
        "code",
        "config",
        "filesystem",
        "observation",
        "owner-attestation",
        "not-verified",
        "not-executed",
    ] {
        assert!(
            findings.contains(grade),
            "findings.md does not define {grade}"
        );
    }
    assert!(findings.contains("未验证"));
}

#[test]
fn performance_docs_index_covers_benchmark_pages() {
    let root = workspace_root();
    let index = fs::read_to_string(root.join("docs/performance/README.md")).unwrap();
    for page in [
        "benchmark.md",
        "perf-observability.md",
        "benchmark.baseline.json",
        "perf-guard.json",
        "perf-backlog.md",
    ] {
        assert!(
            index.contains(page),
            "docs/performance/README.md does not index {page}"
        );
        assert!(
            root.join("docs/performance").join(page).exists(),
            "docs/performance/{page} is missing"
        );
    }
}

#[test]
fn unified_access_documents_and_assets_are_indexed() {
    let root = workspace_root();
    let index = fs::read_to_string(root.join("docs/subsystems/README.md")).unwrap();
    assert!(
        index.contains("../unified-access.md"),
        "docs/subsystems/README.md must index the authoritative unified-access page"
    );
    for asset in [
        "docs/assets/emo-unified-access.json",
        "docs/assets/emo-unified-access.schema.json",
    ] {
        assert!(
            root.join(asset).is_file(),
            "unified-access asset is missing: {asset}"
        );
    }
}

#[test]
fn unified_access_consistency_check_passes() {
    let root = workspace_root();
    let script = root.join("scripts/check-unified-access.rb");
    assert!(script.is_file(), "missing {}", script.display());
    let output = Command::new("ruby")
        .arg(&script)
        .current_dir(&root)
        .output()
        .expect("ruby is required by the unified-access docs check");
    assert!(
        output.status.success(),
        "unified-access consistency check failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
