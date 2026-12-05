use std::collections::BTreeSet;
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

fn crate_subsystem_pages(root: &Path) -> BTreeSet<String> {
    let mut pages = BTreeSet::new();
    for entry in fs::read_dir(root.join("crates")).unwrap() {
        let entry = entry.unwrap();
        if !entry.file_type().unwrap().is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        // The benchmark crate's page is intentionally cross-cutting rather
        // than crate-named. Every other crate uses its directory name.
        pages.insert(if name == "emo-bench" {
            "benchmark".to_owned()
        } else {
            name
        });
    }
    pages
}

#[test]
fn subsystem_index_covers_every_page_and_crate() {
    let root = workspace_root();
    let directory = root.join("docs/subsystems");
    let index_path = directory.join("README.md");
    let index = fs::read_to_string(index_path).unwrap().to_ascii_lowercase();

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

    let mut expected_pages = crate_subsystem_pages(&root);
    expected_pages.insert("perf-observability".to_owned());
    let missing: Vec<&String> = expected_pages.difference(&indexed).collect();
    assert!(
        missing.is_empty(),
        "docs/subsystems/README.md does not index required pages: {}",
        missing
            .iter()
            .map(|page| page.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    );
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
