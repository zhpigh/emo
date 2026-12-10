use std::any::Any;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::panic::catch_unwind;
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
        "emo-channel-wechat-kf",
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
            if path.extension().is_none_or(|extension| extension != "md") {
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
        let name = match relative.rsplit_once('/') {
            Some((_, name)) => name,
            None => relative.as_str(),
        };
        let Some(number) = adr_number_of(name) else {
            unnumbered.push(relative);
            continue;
        };
        files_by_number.entry(number).or_default().push(relative);
    }
    (files_by_number, unnumbered)
}

/// Every ADR-number violation under `directory`.
///
/// `label` prefixes the paths in the messages so a reader can open the file
/// the message names. The rules are:
///
/// - a number shared by more than one file is a collision. There is no
///   allow-list of duplicated numbers, so every ADR number must be unique;
/// - a markdown file whose name carries no ADR number is a violation, not a
///   silently skipped file.
///
/// This is the single judgment used by the guard test and by its negative
/// control, so a change that relaxes either rule is caught by the control.
fn adr_violations(directory: &Path, label: &str) -> Vec<String> {
    let (files_by_number, unnumbered) = adr_files_by_number(adr_relative_paths(directory));

    let mut violations = Vec::new();
    for relative in &unnumbered {
        violations.push(format!(
            "{label}/{relative} is not named after an ADR number; rename it to <number>-<slug>.md"
        ));
    }
    for (number, files) in &files_by_number {
        if files.len() < 2 {
            continue;
        }
        let named = files
            .iter()
            .map(|relative| format!("{label}/{relative}"))
            .collect::<Vec<_>>()
            .join(", ");
        violations.push(format!(
            "ADR number {number:04} is shared by {} files: {named}",
            files.len()
        ));
    }
    violations
}

/// The ADR uniqueness guard: the judgment and its assertion in one entry point.
///
/// `adr_numbers_are_unique` drives this on the real tree and the negative
/// controls drive it on synthetic trees. Sharing one entry point is what
/// keeps the guard and its controls from drifting apart, and it is what lets
/// a control cover the guard's own assertion and not only the `adr_violations`
/// judgment: a guard that never reports a violation is then a shape the
/// controls can see.
fn assert_adr_numbers_are_unique(directory: &Path, label: &str) {
    let violations = adr_violations(directory, label);

    assert!(
        violations.is_empty(),
        "ADR number contract violations under {label}:\n  {}\n\
         Fix the collision by renumbering one of the files, then update every \
         reference to its old path.",
        violations.join("\n  ")
    );
}

/// Every markdown file under `directory`, as paths relative to that directory.
///
/// The walk is recursive, so a file in a subdirectory is included and its path
/// carries the directory prefix. This is the fixture source, so it must not
/// share code with the judgment it polices.
fn markdown_relative_paths(directory: &Path) -> Vec<String> {
    fn walk(base: &Path, current: &Path, paths: &mut Vec<String>) {
        for entry in fs::read_dir(current).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(base, &path, paths);
                continue;
            }
            if path.extension().is_none_or(|extension| extension != "md") {
                continue;
            }
            let relative = path
                .strip_prefix(base)
                .unwrap()
                .components()
                .map(|component| component.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            paths.push(relative);
        }
    }

    let mut paths = Vec::new();
    walk(directory, directory, &mut paths);
    paths.sort();
    paths
}

/// The real ADR file names under `docs/adr/`, as paths relative to that
/// directory.
///
/// The uniqueness fixtures use made-up names such as `NNNN-alpha.md`, so an
/// exemption keyed by a production ADR file name — the shape a real
/// exemption would take — never meets such a fixture and every control stays
/// green. These names come from the real tree, so the fixtures can carry a
/// name that production actually uses.
///
/// The directory is enumerated directly, never through `adr_relative_paths`.
/// Reading the names through the judgment's own walker would make this list
/// self-referential: an exemption placed in the walker would drop the
/// exempted name from the list itself, so the fixture that could catch it
/// would never be built and the control would stay green while the real guard
/// went blind.
///
/// The walk is recursive, so an ADR in a subdirectory is in the list too, and
/// the names carry their directory prefix, so a fixture mirrors the layout
/// production uses and an exemption keyed by either the full relative path or
/// the bare file name meets it.
///
/// The ADR number encoded in a file name, read from the name text alone.
///
/// This is deliberately not `adr_number_of`. A fixture must not lean on the
/// judgment's own parse of a name: a relaxation of that parse can move a
/// production file off its own number — an exemption keyed by the file name
/// that returns a number of its own instead — or drop its number entirely. A
/// fixture built from the relaxed parse would then look for a number the file
/// no longer carries, or would skip the file altogether, so the control meant
/// to catch that exemption would never build the fixture that catches it.
///
/// So the number a production ADR name carries is read here, from the name
/// text, and the controls assert that the judgment still agrees with it.
fn production_adr_number(name: &str) -> Option<u64> {
    let (prefix, _) = name.split_once('-')?;
    if prefix.is_empty() || !prefix.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    prefix.parse::<u64>().ok()
}

/// The real ADR file names under `docs/adr/`, as paths relative to that
/// directory.
///
/// The uniqueness fixtures use made-up names such as `NNNN-alpha.md`, so an
/// exemption keyed by a production ADR file name — the shape a real
/// exemption would take — never meets such a fixture and every control stays
/// green. These names come from the real tree, so the fixtures can carry a
/// name that production actually uses.
///
/// The directory is enumerated directly, never through `adr_relative_paths`.
/// Reading the names through the judgment's own walker would make this list
/// self-referential: an exemption placed in the walker would drop the
/// exempted name from the list itself, so the fixture that could catch it
/// would never be built and the control would stay green while the real guard
/// went blind.
///
/// The walk is recursive, so an ADR in a subdirectory is in the list too, and
/// the names carry their directory prefix, so a fixture mirrors the layout
/// production uses and an exemption keyed by either the full relative path
/// or the bare file name meets it.
///
/// The number a name carries is read from the name text, never through
/// `adr_number_of`, so a relaxation of the judgment's own parse cannot move a
/// production file off its number and out of this list.
fn production_adr_names() -> Vec<String> {
    let directory = workspace_root().join("docs/adr");
    let mut names = markdown_relative_paths(&directory)
        .into_iter()
        .filter(|relative| production_adr_number(production_adr_file_name(relative)).is_some())
        .collect::<Vec<_>>();
    names.sort();
    names
}

/// The bare file name of a production ADR path, without its directory prefix.
fn production_adr_file_name(relative: &str) -> &str {
    relative.rsplit('/').next().unwrap_or(relative)
}

/// Writes a file at `relative` under `directory`, creating the parent
/// directories a nested production ADR needs.
fn write_adr_fixture(directory: &Path, relative: &str, contents: &str) {
    let path = directory.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
}

/// The message of a caught panic.
fn panic_message(payload: Box<dyn Any + Send>) -> String {
    if let Some(message) = payload.downcast_ref::<String>() {
        return message.clone();
    }
    if let Some(message) = payload.downcast_ref::<&str>() {
        return (*message).to_owned();
    }
    panic!("the guard must panic with a message payload");
}

/// The source of this test file, so a control can read it.
const THIS_FILE: &str = include_str!("docs_index.rs");

/// The end of the string literal that starts at `start`.
fn string_literal_end(source: &str, start: usize) -> usize {
    let bytes = source.as_bytes();
    let mut index = start + 1;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index += 2,
            b'"' => return index + 1,
            _ => index += 1,
        }
    }
    source.len()
}

/// The end of the character literal that starts at `start`.
///
/// The index is a byte offset, so a multi-byte character is stepped by its
/// encoded width rather than by one byte. A lifetime such as `<'a>` is not a
/// character literal, so it is reported as absent and the apostrophe is
/// copied as ordinary source text.
fn char_literal_end(source: &str, start: usize) -> Option<usize> {
    let bytes = source.as_bytes();
    let mut index = start + 1;
    if index >= bytes.len() {
        return None;
    }
    if bytes[index] == b'\\' {
        index += 2;
    } else {
        let character = source[start + 1..].chars().next()?;
        index += character.len_utf8();
    }
    if bytes.get(index) == Some(&b'\'') {
        Some(index + 1)
    } else {
        None
    }
}

/// The source with its comments removed.
///
/// A control that reads the source must not see a comment as code. A comment
/// that mentions the shared entry point would otherwise stand in for the
/// call, and a comment that mentions the judgment would otherwise fail the
/// check that the guard test does not call it. String and character literals
/// are copied verbatim, so a `//` inside a literal is not a comment.
fn strip_comments(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let mut index = 0;
    let mut block_depth = 0usize;
    while index < source.len() {
        let rest = &source[index..];
        if block_depth > 0 {
            if rest.starts_with("/*") {
                block_depth += 1;
                index += 2;
                continue;
            }
            if rest.starts_with("*/") {
                block_depth -= 1;
                index += 2;
                continue;
            }
            let character = rest.chars().next().unwrap();
            if character == '\n' {
                out.push('\n');
            }
            index += character.len_utf8();
            continue;
        }
        if rest.starts_with("//") {
            match rest.find('\n') {
                Some(offset) => index += offset,
                None => index = source.len(),
            }
            continue;
        }
        if rest.starts_with("/*") {
            block_depth = 1;
            index += 2;
            continue;
        }
        if rest.starts_with('"') {
            let end = string_literal_end(source, index);
            out.push_str(&source[index..end]);
            index = end;
            continue;
        }
        if rest.starts_with('\'')
            && let Some(end) = char_literal_end(source, index)
        {
            out.push_str(&source[index..end]);
            index = end;
            continue;
        }
        let character = rest.chars().next().unwrap();
        out.push(character);
        index += character.len_utf8();
    }
    out
}

/// The tokens of a comment-free source fragment.
///
/// A token is a maximal run of letters, digits and underscores, or a single
/// other character. The tokens are used to reject control flow that could
/// keep a statement from running.
fn code_tokens(code: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    for character in code.chars() {
        if character.is_ascii_alphanumeric() || character == '_' {
            current.push(character);
            continue;
        }
        if !current.is_empty() {
            tokens.push(std::mem::take(&mut current));
        }
        tokens.push(character.to_string());
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// The body of `fn <name>()`, up to the next top-level item, with its
/// comments removed.
///
/// The function must be defined exactly once. Taking the first match would
/// let a decoy of the same name — defined ahead of the real one — answer
/// every question a control asks about "the" function, so the real one could
/// be gutted while the decoy satisfied the assertions. Comments are removed
/// first, so a mention of the function in a comment is not a definition.
fn function_body(source: &str, name: &str) -> String {
    let code = strip_comments(source);
    let needle = format!("fn {name}(");
    let hits = code
        .match_indices(&needle)
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    assert_eq!(
        hits.len(),
        1,
        "fn {name}() must be defined exactly once, or a control would read a \
         decoy instead of the real function: {hits:?}"
    );
    let rest = &code[hits[0]..];
    let end = [rest.find("\n#[test]"), rest.find("\nfn ")]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(rest.len());
    rest[..end].to_owned()
}

#[test]
fn adr_numbers_are_unique() {
    let root = workspace_root();
    let directory = root.join("docs/adr");

    // The contract is uniqueness only: the numbers need not be contiguous and
    // no particular number needs to exist. There is no allow-list of
    // duplicated numbers, so every ADR number must be unique.
    assert_adr_numbers_are_unique(&directory, "docs/adr");
}

#[test]
fn adr_number_uniqueness_negative_control() {
    // This control drives the same `adr_violations` judgment that
    // `adr_numbers_are_unique` drives, on a synthetic directory. The real tree
    // is clean, so without this control a guard that stops detecting
    // collisions — or one that hides them behind an allow-list — would still
    // pass.
    let directory = tempfile::tempdir().unwrap();
    let label = directory.path().display().to_string();

    // Every number this change touched is exercised, plus the numbers that
    // used to be shared. An exemption keyed by number would let a collision
    // on one of these numbers through, so covering all of them means adding
    // an exemption for any number this PR is about fails here rather than
    // only failing for the single number a narrower control happened to use.
    for number in [4, 11, 12, 13, 17, 18, 19, 20, 21, 22] {
        let padded = format!("{number:04}");
        let first = format!("{padded}-alpha.md");
        let second = format!("{padded}-beta.md");
        // A third file with a different number, which must not be reported.
        // Its number is offset so it can never equal the number under test.
        let other = format!("{:04}-gamma.md", number + 100);

        fs::write(directory.path().join(&first), "# alpha\n").unwrap();
        fs::write(directory.path().join(&second), "# beta\n").unwrap();
        fs::write(directory.path().join(&other), "# gamma\n").unwrap();

        let violations = adr_violations(directory.path(), &label);
        assert_eq!(
            violations.len(),
            1,
            "exactly one violation must be reported for {padded}: {violations:?}"
        );
        let violation = &violations[0];
        assert!(
            violation.contains(&padded),
            "the violation must name the duplicated number {padded}: {violations:?}"
        );
        for expected in [&first, &second] {
            assert!(
                violation.contains(expected),
                "the violation must name {expected}: {violations:?}"
            );
        }
        assert!(
            !violation.contains(&other),
            "a uniquely numbered file must not be reported: {violations:?}"
        );
        // The message carries the file path, so a reader can open the file.
        assert!(
            violation.contains(&label),
            "the violation must carry the file path: {violations:?}"
        );

        // The same tree without the duplicate is clean, so the control above
        // fails for the duplicate alone and the judgment is not vacuously
        // red.
        fs::remove_file(directory.path().join(&second)).unwrap();
        let violations = adr_violations(directory.path(), &label);
        assert!(
            violations.is_empty(),
            "a tree without a duplicate must be clean for {padded}: {violations:?}"
        );

        fs::remove_file(directory.path().join(&first)).unwrap();
        fs::remove_file(directory.path().join(&other)).unwrap();
    }
}

#[test]
fn adr_production_name_fixture_covers_every_production_adr() {
    // The production-name fixtures are only as good as the list behind them.
    // This pins that list's scope, so it cannot quietly drift: the fixture
    // list must cover every markdown file under `docs/adr/`, at any depth, and
    // must name each one by its path relative to that directory.
    //
    // The scope is deliberately wider than "the top level only". A production
    // ADR that later moves into a subdirectory must still be covered, or an
    // exemption keyed by its name would meet no fixture and every control
    // would stay green while the real guard went blind.
    let root = workspace_root();
    let directory = root.join("docs/adr");

    // Every markdown file under the real ADR directory, enumerated
    // independently of the fixture list. `markdown_files` is the helper the
    // documentation-index tests use; it is neither the ADR judgment's walker
    // nor the fixture list's own walk, so a name dropped by either of those
    // shows up here.
    let mut every_markdown = markdown_files(&directory)
        .iter()
        .map(|path| {
            path.strip_prefix(&directory)
                .unwrap()
                .components()
                .map(|component| component.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/")
        })
        .collect::<Vec<_>>();
    every_markdown.sort();
    assert!(
        !every_markdown.is_empty(),
        "the real tree must carry ADR files for this control to exercise"
    );

    let names = production_adr_names();
    for path in &every_markdown {
        // A file that carries no ADR number is not an ADR, so it is not in
        // the list. Every file that does carry one must be. The decision is
        // made from the name text, not from the judgment's own parse, so a
        // relaxation of that parse cannot hide a file from this check.
        let file_name = production_adr_file_name(path);
        let Some(expected) = production_adr_number(file_name) else {
            continue;
        };
        assert!(
            names
                .iter()
                .any(|name| name == path || production_adr_file_name(name) == file_name),
            "the production name fixture must cover {path}: {names:?}"
        );
        // The judgment must read the same number from the name. An exemption
        // keyed by the production file name that remaps its number would
        // otherwise move the file off its own number, and the real guard
        // would be blind to a genuine collision on it.
        assert_eq!(
            adr_number_of(file_name),
            Some(expected),
            "a production ADR name must carry its own number: {path}"
        );
    }

    // Every name in the list must be a real file under the ADR directory, so
    // the list cannot carry a name that production does not use.
    for name in &names {
        assert!(
            directory.join(name).is_file(),
            "the production name fixture must name a real file: {name}"
        );
        assert!(
            production_adr_number(production_adr_file_name(name)).is_some(),
            "the production name fixture must carry an ADR number: {name}"
        );
    }
}

#[test]
fn adr_production_file_name_cannot_exempt_a_collision() {
    // The other uniqueness controls use made-up names such as `NNNN-alpha.md`.
    // An exemption keyed by a production ADR file name — `if name ends with
    // "0022-whatsapp-cloud-outbound-only.md" { continue }` — never meets such
    // a fixture, so every other control stays green while the real guard
    // goes blind. This control drives the same `adr_violations` judgment on a
    // fixture that carries a name production actually uses, so an exemption
    // of that shape is caught here.
    let directory = tempfile::tempdir().unwrap();
    let label = directory.path().display().to_string();

    // Every production ADR name is exercised, not just one, so an exemption
    // keyed by any production name fails here.
    let names = production_adr_names();
    assert!(
        !names.is_empty(),
        "the real tree must carry ADR names for this control to exercise"
    );

    for name in names {
        let file_name = production_adr_file_name(&name);
        // The expected number comes from the name text, not from the
        // judgment's own parse. An exemption keyed by the production file
        // name can remap that file to a number of its own — `if name ==
        // "0022-whatsapp-cloud-outbound-only.md" { return Some(9999) }` — and
        // the real guard would then be blind to a genuine collision on 0022.
        // A fixture built from the relaxed parse would look for 9999, find no
        // collision, and stay green. So the expected number is read from the
        // name text, and the judgment must still agree with it.
        let expected =
            production_adr_number(file_name).expect("a production ADR name carries a number");
        let number = adr_number_of(file_name).expect("a production ADR name carries a number");
        assert_eq!(
            number, expected,
            "a production ADR name must carry its own number: {name}"
        );
        let padded = format!("{expected:04}");

        // The production name itself, plus a probe that shares its number.
        // The probe is named differently, so a collision is not the result
        // of two identical names.
        let probe = format!("{padded}-duplicate-probe.md");
        assert_ne!(probe, name, "the probe must not reuse the production name");

        write_adr_fixture(directory.path(), &name, "# production\n");
        write_adr_fixture(directory.path(), &probe, "# probe\n");

        let violations = adr_violations(directory.path(), &label);
        assert_eq!(
            violations.len(),
            1,
            "exactly one violation must be reported for {name}: {violations:?}"
        );
        let violation = &violations[0];
        assert!(
            violation.contains(&padded),
            "the violation must name the duplicated number {padded}: {violations:?}"
        );
        // Both files must be named, so a report that names only one of them
        // cannot pass. The bare file name is required as well as the relative
        // path, so a report that only names the directory prefix cannot pass.
        for expected in [&name, file_name, &probe] {
            assert!(
                violation.contains(expected),
                "the violation must name {expected}: {violations:?}"
            );
        }
        assert!(
            violation.contains(&label),
            "the violation must carry the file path: {violations:?}"
        );

        // The same tree without the probe is clean, so the control above
        // fails for the collision alone and the judgment is not vacuously
        // red. This is the positive/negative pair: it is the proof that the
        // control turns red for the collision and green without it.
        fs::remove_file(directory.path().join(&probe)).unwrap();
        let violations = adr_violations(directory.path(), &label);
        assert!(
            violations.is_empty(),
            "a tree without a duplicate must be clean for {name}: {violations:?}"
        );

        fs::remove_file(directory.path().join(&name)).unwrap();
    }
}

#[test]
fn adr_guard_assertion_layer_is_not_vacuous() {
    // The controls above cover the `adr_violations` judgment. This one covers
    // the guard's own assertion: the `violations.is_empty()` check that turns
    // a reported violation into a failed test. A guard that never reports a
    // violation — `let violations = Vec::new();` — passes every judgment
    // control, because they all read the judgment's output directly.
    //
    // The guard and this control share one entry point,
    // `assert_adr_numbers_are_unique`, so there is no shadow judgment to
    // drift: this control drives exactly the code path the real guard
    // drives.
    //
    // The fixture carries two collisions at two different numbers, and the
    // caught message must name both. A single collision could not tell a
    // guard that reports everything apart from one that reports only the
    // first violation — `violations.first().is_none()` — and that weaker
    // guard would pass a one-collision fixture while silently dropping
    // every other violation.
    let directory = tempfile::tempdir().unwrap();
    let label = directory.path().display().to_string();

    // A tree with genuine collisions must make the guard fail. The panic is
    // caught so the control can assert on the message.
    fs::write(directory.path().join("0001-alpha.md"), "# alpha\n").unwrap();
    fs::write(directory.path().join("0001-beta.md"), "# beta\n").unwrap();
    fs::write(directory.path().join("0002-alpha.md"), "# alpha\n").unwrap();
    fs::write(directory.path().join("0002-beta.md"), "# beta\n").unwrap();

    let caught = catch_unwind(|| {
        assert_adr_numbers_are_unique(directory.path(), &label);
    })
    .expect_err("a guard that never fails cannot be a guard");
    let message = panic_message(caught);
    assert!(
        message.contains("0001-alpha.md") && message.contains("0001-beta.md"),
        "the failing guard must name both colliding files: {message}"
    );
    assert!(
        message.contains(&label),
        "the failing guard must carry the file path: {message}"
    );
    // Both numbers must be named, so a guard that reports only the first
    // violation cannot pass.
    assert!(
        message.contains("0001") && message.contains("0002"),
        "the failing guard must name every colliding number: {message}"
    );

    // The same tree without the collisions must make the guard pass. Without
    // this half the control could be a guard that always fails, which would
    // not prove the assertion layer reads the judgment at all.
    fs::remove_file(directory.path().join("0001-beta.md")).unwrap();
    fs::remove_file(directory.path().join("0002-beta.md")).unwrap();
    assert_adr_numbers_are_unique(directory.path(), &label);
}

#[test]
fn adr_guard_entry_point_cannot_exempt_a_production_name() {
    // The controls above drive the `adr_violations` judgment directly, so
    // they cannot see a relaxation inside the shared entry point — the one
    // place the real guard actually asserts. An entry point that filters a
    // violation out — `violations.retain(|v| !v.contains("0022-..."))` — would
    // leave every judgment control green while the real guard stopped
    // reporting that collision.
    //
    // This control drives the entry point itself on a fixture that carries a
    // production ADR name, and requires it to fail. It is the entry-point
    // counterpart of `adr_production_file_name_cannot_exempt_a_collision`.
    let directory = tempfile::tempdir().unwrap();
    let label = directory.path().display().to_string();

    let names = production_adr_names();
    assert!(
        !names.is_empty(),
        "the real tree must carry ADR names for this control to exercise"
    );

    for name in names {
        let file_name = production_adr_file_name(&name);
        // The expected number comes from the name text, not from the
        // judgment's own parse, so an exemption that remaps the production
        // file to a number of its own is caught here as well.
        let expected =
            production_adr_number(file_name).expect("a production ADR name carries a number");
        let number = adr_number_of(file_name).expect("a production ADR name carries a number");
        assert_eq!(
            number, expected,
            "a production ADR name must carry its own number: {name}"
        );
        let padded = format!("{expected:04}");

        // The production name itself, plus a probe that shares its number.
        let probe = format!("{padded}-entry-point-probe.md");
        assert_ne!(probe, name, "the probe must not reuse the production name");

        write_adr_fixture(directory.path(), &name, "# production\n");
        write_adr_fixture(directory.path(), &probe, "# probe\n");

        // The entry point must report this collision, so it must panic.
        let caught = catch_unwind(|| {
            assert_adr_numbers_are_unique(directory.path(), &label);
        });
        assert!(
            caught.is_err(),
            "the entry point must not exempt the production name {name}: \
             the collision on {padded} was not reported"
        );
        let message = panic_message(caught.expect_err("the guard must panic"));
        assert!(
            message.contains(&padded),
            "the failing entry point must name the duplicated number {padded}: \
             {message}"
        );

        // The same tree without the probe is clean, so the entry point must
        // pass. Without this half the control could be an entry point that
        // always fails, which would not prove it reads the judgment at all.
        fs::remove_file(directory.path().join(&probe)).unwrap();
        assert_adr_numbers_are_unique(directory.path(), &label);

        fs::remove_file(directory.path().join(&name)).unwrap();
    }
}

#[test]
fn adr_guard_entry_point_is_the_only_judgment_path() {
    // The controls above prove the judgment and the assertion work. This one
    // proves the real guard test still goes through them: a guard test whose
    // body no longer calls the shared entry point asserts nothing, and no
    // behavioral control can see that — every other control drives the entry
    // point itself and would stay green.
    //
    // Merely finding the call in the source is not enough. A call that sits in
    // a branch that is never taken, or one that is skipped when the ADR under
    // test is missing, is present in the source but never executed — the real
    // guard would then stop guarding while every control stayed green. So the
    // call must be the guard test's own statement, unguarded, and it must read
    // the real `docs/adr` directory.
    //
    // The source is read with its comments removed, so a comment cannot
    // stand in for the call, and a comment that merely mentions the judgment
    // cannot fail this control.
    //
    // The check reads this file's own source, so it cannot drift from the
    // code it guards.
    let body = function_body(THIS_FILE, "adr_numbers_are_unique");
    assert!(
        body.contains("\n    assert_adr_numbers_are_unique(&directory, \"docs/adr\");"),
        "the shared entry point must be called as the guard test's own \
         statement: {body}"
    );
    assert!(
        body.contains("\n    let directory = root.join(\"docs/adr\");"),
        "the guard test must read the real docs/adr directory: {body}"
    );
    assert!(
        !body.contains("adr_violations("),
        "the real guard test must not call the judgment directly, or it would \
         bypass the shared assertion: {body}"
    );

    // The call must not sit behind control flow that could keep it from
    // running. A branch that is never taken, or one that is skipped when
    // the ADR under test is missing, leaves the call in the source but never
    // executes it, and then the real guard stops guarding while every
    // behavioral control stays green.
    let tokens = code_tokens(&body);
    for token in &tokens {
        assert!(
            !matches!(
                token.as_str(),
                "if" | "else"
                    | "match"
                    | "loop"
                    | "while"
                    | "for"
                    | "return"
                    | "break"
                    | "continue"
                    | "?"
            ),
            "the guard test must not wrap its call in control flow, or the \
             call may never run: {body}"
        );
    }
    for pair in tokens.windows(2) {
        assert!(
            !((pair[0] == "&" && pair[1] == "&") || (pair[0] == "|" && pair[1] == "|")),
            "the guard test must not make its call conditional: {body}"
        );
    }
}

#[test]
fn adr_number_is_compared_by_value_not_by_spelling() {
    // The number is compared by value, so an unpadded spelling collides with
    // the padded one. This is a separate control because it is a distinct
    // property: a guard that groups by the raw prefix string, or that
    // refuses a prefix that is not zero-padded to four digits, still detects
    // two padded files sharing a number and would pass the uniqueness
    // control. Only this control fails for that shape of relaxation.
    let directory = tempfile::tempdir().unwrap();
    let label = directory.path().display().to_string();

    // The same number, two spellings: `0018` and `18`.
    fs::write(directory.path().join("0018-padded.md"), "# padded\n").unwrap();
    fs::write(directory.path().join("18-unpadded.md"), "# unpadded\n").unwrap();
    // A third file with its own number, which must not be reported.
    fs::write(directory.path().join("0019-other.md"), "# other\n").unwrap();

    let violations = adr_violations(directory.path(), &label);
    assert_eq!(
        violations.len(),
        1,
        "one number written two ways must be one collision: {violations:?}"
    );
    let violation = &violations[0];
    // Both spellings must be named, so a weaker collision report that names
    // only one of them cannot pass.
    for expected in ["0018-padded.md", "18-unpadded.md"] {
        assert!(
            violation.contains(expected),
            "the collision must name {expected}: {violations:?}"
        );
    }
    assert!(
        !violation.contains("0019-other.md"),
        "a differently numbered file must not be reported: {violations:?}"
    );

    // Removing the unpadded spelling leaves a single file on that number, so
    // the tree is clean. The control above therefore fails for the unpadded
    // spelling alone.
    fs::remove_file(directory.path().join("18-unpadded.md")).unwrap();
    let violations = adr_violations(directory.path(), &label);
    assert!(
        violations.is_empty(),
        "a tree without an unpadded spelling must be clean: {violations:?}"
    );
}

#[test]
fn adr_unnumbered_file_is_a_violation() {
    // A markdown file under docs/adr that carries no ADR number is reported
    // rather than skipped: an ADR cannot escape the uniqueness contract by
    // being renamed out of the numeric form.
    let directory = tempfile::tempdir().unwrap();
    let label = directory.path().display().to_string();
    fs::write(directory.path().join("readme.md"), "# readme\n").unwrap();

    let violations = adr_violations(directory.path(), &label);
    assert_eq!(
        violations.len(),
        1,
        "the unnumbered file must be reported: {violations:?}"
    );
    assert!(
        violations[0].contains("readme.md") && violations[0].contains(&label),
        "the violation must carry the file path: {violations:?}"
    );
}

#[test]
fn adr_directory_walk_sees_subdirectories() {
    // The walk is exercised on a synthetic directory, so a walk that stops at
    // the top level fails here instead of silently passing on the real tree.
    // The number-spelling property has its own control,
    // `adr_number_is_compared_by_value_not_by_spelling`.
    let directory = tempfile::tempdir().unwrap();

    // An ADR in a subdirectory of docs/adr must be seen by the walk.
    fs::create_dir(directory.path().join("nested")).unwrap();
    fs::write(directory.path().join("nested/0018-nested.md"), "# nested\n").unwrap();
    // A top-level ADR with the same number, in the same directory the walk
    // starts at.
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

    let label = directory.path().display().to_string();
    let violations = adr_violations(directory.path(), &label);
    assert_eq!(
        violations.len(),
        2,
        "the nested collision and the unnumbered file must be reported: {violations:?}"
    );
    let collision = violations
        .iter()
        .find(|violation| violation.contains("0018"))
        .unwrap_or_else(|| panic!("the nested collision must be reported: {violations:?}"));
    assert!(
        collision.contains("nested/0018-nested.md") && collision.contains("0018-top.md"),
        "the collision must name the nested file: {violations:?}"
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
