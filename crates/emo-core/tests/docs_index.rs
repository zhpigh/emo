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

/// ADR number encoded in a file name, e.g. `0017-unified.md` -> `17`.
///
/// The number is compared by value, not as a string, so `17-x.md` and
/// `0017-y.md` are the same number and collide. Leading zeros are not
/// significant.
fn adr_number_of(name: &str) -> Option<u64> {
    let (prefix, _) = name.split_once('-')?;
    if prefix.is_empty() || !prefix.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    prefix.parse::<u64>().ok()
}

/// Markdown files under `docs/adr/`, as paths relative to that directory.
///
/// The walk is recursive, so an ADR in a subdirectory is seen too. Paths use
/// `/` as the separator so a relative path is stable across platforms.
fn adr_relative_paths(directory: &Path) -> Vec<String> {
    fn walk(base: &Path, current: &Path, paths: &mut Vec<String>) {
        let entries = fs::read_dir(current).unwrap_or_else(|error| {
            panic!(
                "failed to read ADR directory {}: {error}",
                current.display()
            )
        });
        for entry in entries {
            let entry = entry.unwrap_or_else(|error| {
                panic!(
                    "failed to read an entry of ADR directory {}: {error}",
                    current.display()
                )
            });
            let path = entry.path();
            if path.is_dir() {
                walk(base, &path, paths);
                continue;
            }
            if !path.extension().is_some_and(|extension| extension == "md") {
                continue;
            }
            let relative = path.strip_prefix(base).unwrap_or_else(|error| {
                panic!(
                    "ADR file {} is not under {}: {error}",
                    path.display(),
                    base.display()
                )
            });
            paths.push(
                relative
                    .components()
                    .map(|component| component.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/"),
            );
        }
    }

    let mut paths = Vec::new();
    walk(directory, directory, &mut paths);
    paths.sort();
    paths
}

/// Groups ADR files by ADR number.
///
/// `relative_paths` are paths relative to `docs/adr/`, separated by `/`. The
/// number comes from the file name. A file whose name carries no numeric
/// prefix is not an ADR and is reported as a violation rather than skipped
/// silently, so an ADR can never escape the uniqueness contract by being
/// renamed out of the numeric form.
fn adr_files_by_number(
    relative_paths: impl IntoIterator<Item = String>,
) -> (BTreeMap<u64, Vec<String>>, Vec<String>) {
    let mut files_by_number: BTreeMap<u64, Vec<String>> = BTreeMap::new();
    let mut unnumbered = Vec::new();
    for relative in relative_paths {
        let Some(name) = relative.rsplit('/').next() else {
            continue;
        };
        let Some(number) = adr_number_of(name) else {
            unnumbered.push(relative);
            continue;
        };
        files_by_number.entry(number).or_default().push(relative);
    }
    (files_by_number, unnumbered)
}

/// The ADR number collisions in `files_by_number`.
///
/// A number shared by more than one file is a collision. There is no
/// exemption list: every ADR number must be unique.
fn adr_number_collisions(files_by_number: &BTreeMap<u64, Vec<String>>) -> Vec<String> {
    files_by_number
        .iter()
        .filter(|(_, files)| files.len() > 1)
        .map(|(number, files)| {
            format!(
                "ADR number {number:04} is shared by {} files: {}",
                files.len(),
                files.join(", ")
            )
        })
        .collect()
}

#[test]
fn adr_numbers_are_unique() {
    let root = workspace_root();
    let directory = root.join("docs/adr");

    // The contract is uniqueness only: the numbers need not be contiguous and
    // no particular number needs to exist. There is no allow-list of
    // duplicated numbers, so every ADR number must be unique.
    let (files_by_number, unnumbered) = adr_files_by_number(adr_relative_paths(&directory));

    let mut violations = Vec::new();
    for relative in &unnumbered {
        violations.push(format!(
            "{relative} is not named after an ADR number; rename it to <number>-<slug>.md"
        ));
    }
    violations.extend(adr_number_collisions(&files_by_number));

    assert!(
        violations.is_empty(),
        "duplicate ADR numbers in docs/adr:\n  {}\n\
         Fix the collision by renumbering one of the files, then update every \
         reference to its old path.",
        violations.join("\n  ")
    );
}

#[test]
fn adr_number_collisions_negative_control() {
    // These controls exercise the same decision logic as
    // `adr_numbers_are_unique` on a synthetic file set. The real tree is
    // clean, so without these controls a guard that stops detecting
    // collisions would still pass.
    //
    // Two files sharing a number are a collision.
    let (grouped, unnumbered) = adr_files_by_number([
        "0020-alpha.md".to_owned(),
        "0020-beta.md".to_owned(),
    ]);
    assert!(unnumbered.is_empty(), "unnumbered: {unnumbered:?}");
    let collisions = adr_number_collisions(&grouped);
    assert_eq!(
        collisions.len(),
        1,
        "two files sharing a number must be reported: {collisions:?}"
    );
    assert!(
        collisions[0].contains("0020-alpha.md") && collisions[0].contains("0020-beta.md"),
        "the collision must name both files: {collisions:?}"
    );

    // Different numbers are not a collision.
    let (grouped, _) = adr_files_by_number(["0020-alpha.md".to_owned(), "0021-beta.md".to_owned()]);
    assert!(
        adr_number_collisions(&grouped).is_empty(),
        "different numbers must not be reported: {grouped:?}"
    );

    // A single file is never a collision.
    let (grouped, _) = adr_files_by_number(["0020-alpha.md".to_owned()]);
    assert!(
        adr_number_collisions(&grouped).is_empty(),
        "a single file must not be reported: {grouped:?}"
    );

    // The number is compared by value, so an unpadded spelling collides with
    // the padded one.
    let (grouped, _) = adr_files_by_number(["0017-unified.md".to_owned(), "17-unified.md".to_owned()]);
    assert_eq!(
        grouped.get(&17).map(Vec::len),
        Some(2),
        "0017 and 17 are the same number: {grouped:?}"
    );
    assert_eq!(
        adr_number_collisions(&grouped).len(),
        1,
        "0017 and 17 must be reported as a collision: {grouped:?}"
    );

    // A file that carries no numeric prefix is a violation, not a silently
    // skipped file: an ADR cannot escape the contract by being renamed out of
    // the numeric form.
    let (grouped, unnumbered) = adr_files_by_number(["readme.md".to_owned()]);
    assert!(
        grouped.is_empty(),
        "an unnumbered file is not an ADR group: {grouped:?}"
    );
    assert_eq!(
        unnumbered,
        vec!["readme.md".to_owned()],
        "an unnumbered file must be reported: {unnumbered:?}"
    );
}

#[test]
fn adr_directory_walk_sees_subdirectories_and_unpadded_numbers() {
    // The walk and the grouping are exercised on a synthetic directory, so a
    // walk that stops at the top level, or a grouping that compares the
    // prefix as a string, fails here instead of silently passing on the real
    // tree.
    let directory = tempfile::tempdir().unwrap();

    // An ADR in a subdirectory of docs/adr must be seen by the walk.
    fs::create_dir(directory.path().join("nested")).unwrap();
    fs::write(
        directory.path().join("nested/0018-nested.md"),
        "# nested\n",
    )
    .unwrap();
    // A top-level ADR with an unpadded number must share the group of the
    // padded spelling of the same number.
    fs::write(directory.path().join("0018-top.md"), "# top\n").unwrap();
    // A file that is not an ADR (no numeric prefix) is reported, not grouped.
    fs::write(directory.path().join("readme.md"), "# readme\n").unwrap();

    let paths = adr_relative_paths(directory.path());
    assert_eq!(
        paths,
        vec![
            "0018-top.md".to_owned(),
            "nested/0018-nested.md".to_owned(),
            "readme.md".to_owned(),
        ],
        "the walk must recurse into subdirectories: {paths:?}"
    );

    let (grouped, unnumbered) = adr_files_by_number(paths);
    assert_eq!(grouped.len(), 1, "grouped: {grouped:?}");
    assert_eq!(
        grouped.get(&18).map(Vec::len),
        Some(2),
        "0018 and the nested 0018 must be one group: {grouped:?}"
    );
    assert_eq!(
        unnumbered,
        vec!["readme.md".to_owned()],
        "the unnumbered file must be reported: {unnumbered:?}"
    );

    let collisions = adr_number_collisions(&grouped);
    assert_eq!(
        collisions.len(),
        1,
        "the nested collision must be reported: {collisions:?}"
    );
    assert!(
        collisions[0].contains("nested/0018-nested.md"),
        "the collision must name the nested file: {collisions:?}"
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
