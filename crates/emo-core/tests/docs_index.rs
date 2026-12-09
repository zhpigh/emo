use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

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
        "emo-channel-wechat-ilink",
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
        "emo-whatsapp-gateway",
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

fn broken_local_link(file: &Path, text: &str) -> Option<String> {
    let mut remainder = text;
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
        if !file.parent().unwrap().join(target).exists() {
            return Some(target.to_owned());
        }
    }
    None
}

#[test]
fn broken_authority_link_negative_control() {
    let file = workspace_root().join("plugins/claude-code/skills/emo/SKILL.md");
    assert_eq!(
        broken_local_link(&file, "[authority](../../docs/unified-access.md)"),
        Some("../../docs/unified-access.md".to_owned())
    );
    assert_eq!(
        broken_local_link(&file, "[authority](../../../../docs/unified-access.md)"),
        None
    );
}

#[test]
fn all_markdown_links_to_local_files_resolve() {
    let root = workspace_root();
    let mut files = markdown_files(&root.join("docs"));
    files.extend([
        root.join("plugins/claude-code/skills/emo/SKILL.md"),
        root.join("plugins/codex/AGENTS.md"),
        root.join("plugins/generic/GUIDE.md"),
    ]);
    for file in files {
        let text = fs::read_to_string(&file).unwrap();
        assert_eq!(
            broken_local_link(&file, &text),
            None,
            "broken local link in {}",
            file.display()
        );
    }
}

#[test]
fn adr_numbers_are_unique() {
    let root = workspace_root();
    let directory = root.join("docs/adr");

    // Numbers that are still allowed to be shared by more than one ADR file.
    // These duplicates predate this guard and each has inbound links, so
    // renumbering them is a separate change. A number may stay in this list
    // after it is fixed: the entry then permits nothing, and the test does
    // not need editing when the duplicates are resolved.
    //
    // The contract is uniqueness only: the numbers need not be contiguous and
    // no particular number needs to exist.
    const KNOWN_DUPLICATED_NUMBERS: &[&str] = &["0011", "0012", "0013"];

    let mut files_by_number: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for entry in fs::read_dir(&directory).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|extension| extension != "md") {
            continue;
        }
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let Some((prefix, _)) = name.split_once('-') else {
            continue;
        };
        if prefix.is_empty() || !prefix.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        files_by_number
            .entry(prefix.to_owned())
            .or_default()
            .push(name);
    }

    let mut collisions = Vec::new();
    for (number, files) in &files_by_number {
        if files.len() < 2 || KNOWN_DUPLICATED_NUMBERS.contains(&number.as_str()) {
            continue;
        }
        collisions.push(format!(
            "ADR number {number} is shared by {} files: {}",
            files.len(),
            files.join(", ")
        ));
    }
    assert!(
        collisions.is_empty(),
        "duplicate ADR numbers in docs/adr:\n  {}\n\
         Fix the collision by renumbering one of the files, then update every \
         reference to its old path.",
        collisions.join("\n  ")
    );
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
        "docs/assets/emo-portable-quickstart.md",
    ] {
        assert!(
            root.join(asset).is_file(),
            "unified-access asset is missing: {asset}"
        );
    }
}

#[test]
fn unified_access_guides_share_the_portable_recipe() {
    let root = workspace_root();
    let recipe = fs::read_to_string(root.join("docs/assets/emo-portable-quickstart.md")).unwrap();
    assert!(recipe.contains("--text-stdin"));
    assert!(recipe.contains("--ids-only"));
    assert!(recipe.contains("get the user's explicit approval of the exact channel, destination"));
    assert!(recipe.contains("official Tencent iLink/ClawBot beta direct-text path"));
    for path in [
        "docs/unified-access.md",
        "plugins/claude-code/skills/emo/SKILL.md",
        "plugins/codex/AGENTS.md",
        "plugins/generic/GUIDE.md",
    ] {
        let text = fs::read_to_string(root.join(path)).unwrap();
        let (_, body) = recipe.split_once('\n').unwrap();
        assert!(
            text.contains(body.trim()),
            "portable recipe drift in {path}"
        );
        assert!(text.contains("emo --home <home> access-guide --format manifest"));
        assert!(text.contains("emo --home <home> access-guide --format schema"));
        assert!(!text.contains("--text <"));
    }
}
