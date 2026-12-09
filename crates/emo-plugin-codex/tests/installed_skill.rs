//! Exercise the packaged plugin's real planner, host authorization and installed bytes.
use std::{fs, path::Path};

use emo_cli::setup::{self, SetupOptions, SetupPolicy};
use emo_plugin_host::PluginManager;

#[tokio::test]
async fn actual_codex_overlay_installs_the_release_matched_skill() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let user = root.join("user");
    let home = root.join("configured home");
    let codex = user.join(".codex");
    fs::create_dir_all(&codex).unwrap();
    let package = root.join("package");
    fs::create_dir_all(package.join("bin")).unwrap();
    let planner = Path::new(env!("CARGO_BIN_EXE_emo-plugin-codex"));
    let digest = emo_core::hash_bytes(&fs::read(planner).unwrap());
    fs::copy(planner, package.join("bin/emo-plugin-codex")).unwrap();
    fs::write(
        package.join("plugin.json"),
        include_str!("../../../packaging/plugins/codex/plugin.json.in")
            .replace("@SHA256@", &digest),
    )
    .unwrap();
    let manager = PluginManager::new(home.join("plugins"), env!("CARGO_PKG_VERSION"));
    manager.install(&package).unwrap();
    manager.enable("codex").unwrap();
    // Config-only needs executable paths but never executes an MCP or daemon.
    let options = SetupOptions {
        user_home: user,
        config_overrides: Default::default(),
        emo_home: home.clone(),
        mcp_command: planner.to_owned(),
        daemon_command: Some(planner.to_owned()),
        path_entries: vec![],
        project_root: None,
        acknowledge_project_overrides: false,
        dry_run: false,
    };
    let mut report = setup::plan_with_plugins_and_policy(
        &options,
        &manager,
        &[],
        SetupPolicy {
            strict: true,
            config_only: true,
        },
    )
    .await
    .unwrap();
    setup::apply(&mut report).unwrap();
    let native = fs::read_to_string(codex.join("skills/emo/SKILL.md")).unwrap();
    let (header, body) = native
        .strip_prefix("---\n")
        .unwrap()
        .split_once("\n---\n")
        .unwrap();
    let doc = yaml_edit::YamlFile::parse(header).to_result().unwrap();
    let mapping = doc.document().unwrap().as_mapping().unwrap();
    assert!(yaml_edit::yaml_eq(&mapping.get("name").unwrap(), &"emo"));
    assert!(mapping.get("description").unwrap().as_scalar().is_some());
    // Prove this is the plugin replacement, not the built-in Skill write.
    assert!(body.contains("Read GUIDE.md in the exact absolute home"));
    assert!(body.contains(setup::PORTABLE_QUICKSTART.trim_end()));
    assert!(body.contains("--home <home> access-guide"));
    let config: toml_edit::DocumentMut = fs::read_to_string(codex.join("config.toml"))
        .unwrap()
        .parse()
        .unwrap();
    let configured = config["mcp_servers"]["emo"]["env"]["EMO_HOME"]
        .as_str()
        .unwrap();
    assert_eq!(Path::new(configured), home);
    assert_eq!(
        fs::read_to_string(Path::new(configured).join("GUIDE.md")).unwrap(),
        setup::guide_text()
    );
}
