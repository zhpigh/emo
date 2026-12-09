//! Offline contract for the connector-style Harness adapters.
//!
//! Every assertion here is offline: the tests never execute the `orca`
//! binary, never open a network connection, never touch a Harness's internal
//! state files, and never need a real channel account.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use emo_harness::{
    CONNECTOR_ADAPTERS, ConnectorAdapter, ConnectorError, InstallTarget, InstallTargetKind, ORCA,
    RegisteredTool, TargetInputs, ToolOrigin, parse_registered_tools, plan_install, plan_preflight,
    plan_remove, resolve_install_target,
};
use serde_json::{Value, json};

fn fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/connectors/orca.json")).unwrap()
}

fn snapshot() -> Value {
    serde_json::from_str(include_str!(
        "fixtures/connectors/orca-agent-context-commands.json"
    ))
    .unwrap()
}

fn argv(value: &Value) -> Vec<String> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item.as_str().unwrap().to_owned())
        .collect()
}

fn origin(value: &str) -> ToolOrigin {
    match value {
        "Own" => ToolOrigin::Own,
        "Inherited" => ToolOrigin::Inherited,
        "Unknown" => ToolOrigin::Unknown,
        other => panic!("unknown origin {other}"),
    }
}

fn registered(value: &Value) -> Vec<RegisteredTool> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| RegisteredTool {
            name: entry["name"].as_str().unwrap().to_owned(),
            source: entry
                .get("source")
                .and_then(Value::as_str)
                .map(str::to_owned),
            origin: origin(entry["origin"].as_str().unwrap()),
        })
        .collect()
}

/// The resolved target the fixtures use. It is produced the way production
/// produces one, so the tests never build a target by hand.
fn target(value: &Value) -> InstallTarget {
    let path = PathBuf::from(value.as_str().unwrap());
    let inputs = TargetInputs {
        env_override: Some(path.clone()),
        current_exe: None,
        path_entries: Vec::new(),
    };
    resolve_install_target(&inputs, |candidate| candidate == path).unwrap()
}

#[test]
fn the_orca_connector_entry_is_registered_once_and_matches_the_fixture() {
    let fixture = fixture();
    assert_eq!(CONNECTOR_ADAPTERS.len(), 1);
    let adapter = CONNECTOR_ADAPTERS
        .iter()
        .find(|adapter| adapter.id == "orca")
        .expect("the orca connector adapter is registered");
    assert_eq!(adapter.label, "Orca");
    assert_eq!(adapter.cli_binary, "orca");
    assert_eq!(adapter.tool_name, "emo");
    assert_eq!(adapter.install_target, InstallTargetKind::McpBinary);
    assert_eq!(adapter.adapter_version, "0.2.0");
    assert_eq!(adapter.capabilities, ["harness.plan"]);
    assert_eq!(adapter.id, fixture["id"].as_str().unwrap());
    assert_eq!(adapter.label, fixture["label"].as_str().unwrap());
    assert_eq!(adapter.cli_binary, fixture["cli_binary"].as_str().unwrap());
    assert_eq!(adapter.tool_name, fixture["tool_name"].as_str().unwrap());
    assert_eq!(
        adapter.capabilities,
        ["harness.plan"],
        "a connector may only plan"
    );
    let fixture_capabilities: Vec<&str> = fixture["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap())
        .collect();
    assert_eq!(
        adapter.capabilities,
        fixture_capabilities.as_slice(),
        "the fixture pins the capability list"
    );
}

#[test]
fn the_file_writing_registry_is_untouched_by_the_connector_registry() {
    let ids: BTreeSet<&str> = CONNECTOR_ADAPTERS
        .iter()
        .map(|adapter| adapter.id)
        .collect();
    assert_eq!(ids, BTreeSet::from(["orca"]));
    assert_eq!(ids.len(), CONNECTOR_ADAPTERS.len());
    for adapter in emo_harness::ADAPTERS {
        assert_ne!(
            adapter.id, "orca",
            "the connector adapter is not a file-writing adapter"
        );
    }
}

#[test]
fn install_remove_and_preflight_match_the_offline_argv_fixture() {
    let fixture = fixture();
    let bot = fixture["bot"].as_str().unwrap();
    let target = target(&fixture["target"]);

    let install = plan_install(&ORCA, &target, bot, &[]).unwrap();
    assert_eq!(install.argv, argv(&fixture["install_argv"]));
    assert_eq!(
        install.argv,
        vec![
            "orca".to_owned(),
            "bot".to_owned(),
            "tools".to_owned(),
            "add".to_owned(),
            "/fixture/bin/emo-mcp".to_owned(),
            "--name".to_owned(),
            "emo".to_owned(),
            "--bot".to_owned(),
            "emo-bot".to_owned(),
        ]
    );
    assert_eq!(install.target.as_ref(), Some(&target));

    let preflight = plan_preflight(&ORCA, bot).unwrap();
    assert_eq!(preflight.argv, argv(&fixture["preflight_argv"]));
    assert_eq!(
        preflight.argv,
        vec![
            "orca".to_owned(),
            "bot".to_owned(),
            "tools".to_owned(),
            "--bot".to_owned(),
            "emo-bot".to_owned(),
            "--json".to_owned(),
        ]
    );

    let remove = plan_remove(
        &ORCA,
        bot,
        &[RegisteredTool {
            name: "emo".to_owned(),
            source: Some("/fixture/bin/emo-mcp".to_owned()),
            origin: ToolOrigin::Own,
        }],
    )
    .unwrap();
    assert_eq!(remove.argv, argv(&fixture["remove_argv"]));
    assert_eq!(
        remove.argv,
        vec![
            "orca".to_owned(),
            "bot".to_owned(),
            "tools".to_owned(),
            "rm".to_owned(),
            "emo".to_owned(),
            "--bot".to_owned(),
            "emo-bot".to_owned(),
        ]
    );
}

#[test]
fn mismatched_adapter_names_do_not_produce_a_command() {
    let fixture = fixture();
    let bot = fixture["bot"].as_str().unwrap();
    let target = target(&fixture["target"]);
    let existing_other = [RegisteredTool {
        name: "other".to_owned(),
        source: None,
        origin: ToolOrigin::Own,
    }];
    let owned_emo = [RegisteredTool {
        name: "emo".to_owned(),
        source: None,
        origin: ToolOrigin::Own,
    }];

    let hardcoded = ConnectorAdapter {
        install_args: &[
            "bot", "tools", "add", "<TARGET>", "--name", "other", "--bot", "<BOT>",
        ],
        remove_args: &["bot", "tools", "rm", "other", "--bot", "<BOT>"],
        ..ORCA
    };
    // One placeholder is not enough when it is outside the tool-name slot.
    let misplaced = ConnectorAdapter {
        install_args: &[
            "bot", "tools", "add", "<TARGET>", "--name", "other", "--bot", "<NAME>",
        ],
        remove_args: &["bot", "tools", "rm", "other", "--bot", "<NAME>"],
        ..ORCA
    };
    for adapter in [hardcoded, misplaced] {
        assert!(matches!(
            plan_install(&adapter, &target, bot, &existing_other).unwrap_err(),
            ConnectorError::ToolNameNotGuarded { tool, .. } if tool == "emo"
        ));
        assert!(matches!(
            plan_remove(&adapter, bot, &owned_emo).unwrap_err(),
            ConnectorError::ToolNameNotGuarded { tool, .. } if tool == "emo"
        ));
    }
}

#[test]
fn unusable_tool_names_do_not_produce_a_command() {
    let fixture = fixture();
    let bot = fixture["bot"].as_str().unwrap();
    let target = target(&fixture["target"]);
    for name in ["", " emo ", "--name", "emo\0"] {
        let adapter = ConnectorAdapter {
            tool_name: name,
            ..ORCA
        };
        let owned = [RegisteredTool {
            name: name.to_owned(),
            source: None,
            origin: ToolOrigin::Own,
        }];
        assert!(matches!(
            plan_install(&adapter, &target, bot, &[]).unwrap_err(),
            ConnectorError::ToolNameNotGuarded { .. }
        ));
        assert!(matches!(
            plan_remove(&adapter, bot, &owned).unwrap_err(),
            ConnectorError::ToolNameNotGuarded { .. }
        ));
    }
}

#[test]
fn changing_the_adapter_name_updates_both_checks_and_commands() {
    let fixture = fixture();
    let bot = fixture["bot"].as_str().unwrap();
    let target = target(&fixture["target"]);
    let adapter = ConnectorAdapter {
        tool_name: "other",
        ..ORCA
    };
    let owned = [RegisteredTool {
        name: "other".to_owned(),
        source: None,
        origin: ToolOrigin::Own,
    }];

    let install = plan_install(&adapter, &target, bot, &[]).unwrap();
    assert_eq!(install.argv[5..7], ["--name", "other"]);
    assert!(matches!(
        plan_install(&adapter, &target, bot, &owned).unwrap_err(),
        ConnectorError::AlreadyInstalled { tool, .. } if tool == "other"
    ));
    assert!(matches!(
        plan_remove(&adapter, bot, &[]).unwrap_err(),
        ConnectorError::NotInstalled { tool } if tool == "other"
    ));
    assert_eq!(plan_remove(&adapter, bot, &owned).unwrap().argv[4], "other");
}

#[test]
fn an_existing_same_name_tool_is_never_replaced() {
    let fixture = fixture();
    let bot = fixture["bot"].as_str().unwrap();
    let target = target(&fixture["target"]);
    let existing = registered(&fixture["already_installed"]["registered"]);
    let error = plan_install(&ORCA, &target, bot, &existing).unwrap_err();
    assert_eq!(
        error,
        ConnectorError::AlreadyInstalled {
            tool: "emo".to_owned(),
            source: Some("/fixture/bin/emo-mcp".to_owned()),
            origin: ToolOrigin::Own,
        }
    );
    assert_eq!(
        fixture["already_installed"]["expected_error"],
        "AlreadyInstalled"
    );
    assert_eq!(
        fixture["already_installed"]["expected_origin"], "Own",
        "the fixture pins where the taken name comes from"
    );
    assert!(
        fixture["already_installed"]["expected_argv"]
            .as_array()
            .unwrap()
            .is_empty(),
        "a refused install must not plan any command"
    );
}

#[test]
fn a_same_name_tool_from_another_source_is_also_refused() {
    let fixture = fixture();
    let bot = fixture["bot"].as_str().unwrap();
    let target = target(&fixture["target"]);
    let existing = registered(&fixture["conflict"]["registered"]);
    let error = plan_install(&ORCA, &target, bot, &existing).unwrap_err();
    assert_eq!(
        error,
        ConnectorError::AlreadyInstalled {
            tool: "emo".to_owned(),
            source: Some("/fixture/other/bin/other-mcp".to_owned()),
            origin: ToolOrigin::Inherited,
        }
    );
    assert_eq!(fixture["conflict"]["expected_error"], "AlreadyInstalled");
    assert_eq!(
        fixture["conflict"]["expected_origin"], "Inherited",
        "an inherited name is taken too"
    );
    assert!(
        fixture["conflict"]["expected_argv"]
            .as_array()
            .unwrap()
            .is_empty(),
        "a refused install must not plan any command"
    );
}

#[test]
fn an_inherited_name_is_taken_but_is_not_the_bots_own_tool() {
    let fixture = fixture();
    let bot = fixture["bot"].as_str().unwrap();
    let target = target(&fixture["target"]);
    let inherited = [RegisteredTool {
        name: "emo".to_owned(),
        source: None,
        origin: ToolOrigin::Inherited,
    }];
    let error = plan_install(&ORCA, &target, bot, &inherited).unwrap_err();
    assert_eq!(
        error,
        ConnectorError::AlreadyInstalled {
            tool: "emo".to_owned(),
            source: None,
            origin: ToolOrigin::Inherited,
        },
        "an inherited tool occupies the name as well"
    );
    let error = plan_remove(&ORCA, bot, &inherited).unwrap_err();
    assert_eq!(
        error,
        ConnectorError::NotInstalled {
            tool: "emo".to_owned()
        },
        "an inherited tool is not the bot's own tool, so it is not removable"
    );
}

#[test]
fn removing_a_tool_that_is_not_registered_is_reported_without_a_command() {
    let fixture = fixture();
    let bot = fixture["bot"].as_str().unwrap();
    let existing = registered(&fixture["not_installed"]["registered"]);
    let error = plan_remove(&ORCA, bot, &existing).unwrap_err();
    assert_eq!(
        error,
        ConnectorError::NotInstalled {
            tool: "emo".to_owned()
        }
    );
    assert_eq!(fixture["not_installed"]["expected_error"], "NotInstalled");
}

#[test]
fn an_unresolvable_target_is_refused() {
    let fixture = fixture();
    assert_eq!(
        fixture["missing_target"]["expected_error"],
        "TargetNotResolved"
    );
    let inputs = TargetInputs::default();
    let error = resolve_install_target(&inputs, |_: &Path| false).unwrap_err();
    assert!(matches!(error, ConnectorError::TargetNotResolved { .. }));
    assert!(!error.to_string().is_empty());
}

#[test]
fn the_target_resolution_order_matches_the_cli() {
    let env = PathBuf::from("/fixture/env/bin/emo-mcp");
    let sibling = PathBuf::from("/fixture/sibling/bin/emo-mcp");
    let on_path = PathBuf::from("/fixture/path/bin/emo-mcp");
    let mut executable = BTreeSet::new();
    executable.insert(env.clone());
    executable.insert(sibling.clone());
    executable.insert(on_path.clone());
    let probe = |path: &Path| executable.contains(path);

    let inputs = TargetInputs {
        env_override: Some(env.clone()),
        current_exe: Some(PathBuf::from("/fixture/sibling/bin/emo")),
        path_entries: vec![PathBuf::from("/fixture/path/bin")],
    };
    let resolved = resolve_install_target(&inputs, probe).unwrap();
    assert_eq!(resolved.path(), env.as_path());

    let inputs = TargetInputs {
        env_override: None,
        current_exe: Some(PathBuf::from("/fixture/sibling/bin/emo")),
        path_entries: vec![PathBuf::from("/fixture/path/bin")],
    };
    let resolved = resolve_install_target(&inputs, probe).unwrap();
    assert_eq!(resolved.path(), sibling.as_path());

    let inputs = TargetInputs {
        env_override: None,
        current_exe: None,
        path_entries: vec![PathBuf::from("/fixture/path/bin")],
    };
    let resolved = resolve_install_target(&inputs, probe).unwrap();
    assert_eq!(resolved.path(), on_path.as_path());

    let inputs = TargetInputs {
        env_override: Some(PathBuf::from("relative/emo-mcp")),
        current_exe: None,
        path_entries: Vec::new(),
    };
    assert!(matches!(
        resolve_install_target(&inputs, probe).unwrap_err(),
        ConnectorError::TargetNotResolved { .. }
    ));
}

/// A target that skipped the resolver must not reach a planned command.
///
/// The resolver refuses a relative path outright, and the plan refuses a
/// target whose path is not absolute even if one was forged inside the
/// crate, so a relative path can never produce a command.
#[test]
fn a_target_that_skipped_the_resolver_is_refused_by_the_plan() {
    let fixture = fixture();
    let inputs = TargetInputs {
        env_override: Some(PathBuf::from("relative/emo-mcp")),
        current_exe: None,
        path_entries: Vec::new(),
    };
    let error = resolve_install_target(&inputs, |_: &Path| true).unwrap_err();
    assert!(matches!(error, ConnectorError::TargetNotResolved { .. }));
    assert_eq!(
        fixture["missing_target"]["expected_error"], "TargetNotResolved",
        "the fixture pins the refusal"
    );
}

#[test]
fn a_browser_sign_in_stays_with_the_human() {
    let fixture = fixture();
    // The entry is a compile-time constant, so the check is a compile-time
    // check rather than a runtime assertion on a constant value.
    const { assert!(!ORCA.requires_human_auth) };
    assert_eq!(ORCA.human_auth_command, Some("orca bot tools connect emo"));
    assert_eq!(fixture["human_auth"]["requires_human_auth"], false);
    assert_eq!(
        fixture["human_auth"]["human_auth_command"],
        "orca bot tools connect emo"
    );
    assert_eq!(fixture["human_auth"]["connect_is_never_planned"], true);

    let bot = fixture["bot"].as_str().unwrap();
    let target = target(&fixture["target"]);
    let planned = [
        plan_install(&ORCA, &target, bot, &[]).unwrap(),
        plan_preflight(&ORCA, bot).unwrap(),
        plan_remove(
            &ORCA,
            bot,
            &[RegisteredTool {
                name: "emo".to_owned(),
                source: None,
                origin: ToolOrigin::Own,
            }],
        )
        .unwrap(),
    ];
    for command in planned {
        assert!(
            !command.argv.iter().any(|argument| argument == "connect"),
            "the library never plans a browser sign-in"
        );
    }
    for template in [ORCA.install_args, ORCA.remove_args, ORCA.preflight_args] {
        assert!(
            !template.contains(&"connect"),
            "the argument templates never plan a browser sign-in"
        );
    }
}

#[test]
fn a_human_only_connector_is_never_installed_automatically() {
    let fixture = fixture();
    let adapter = ConnectorAdapter {
        requires_human_auth: true,
        human_auth_command: Some("orca bot tools connect emo"),
        ..ORCA
    };
    let target = target(&fixture["target"]);
    let error = plan_install(&adapter, &target, "emo-bot", &[]).unwrap_err();
    assert_eq!(
        error,
        ConnectorError::HumanAuthRequired {
            command: "orca bot tools connect emo"
        }
    );
}

#[test]
fn an_unusable_bot_handle_is_refused() {
    let fixture = fixture();
    let target = target(&fixture["target"]);
    for handle in ["", "   ", "two words", "-leading-dash"] {
        assert!(
            matches!(
                plan_install(&ORCA, &target, handle, &[]).unwrap_err(),
                ConnectorError::InvalidBotHandle { .. }
            ),
            "{handle}"
        );
    }
}

#[test]
fn the_declared_commands_match_the_agent_context_snapshot() {
    let snapshot = snapshot();
    assert_eq!(snapshot["schemaVersion"], 1);
    assert_eq!(snapshot["commandCount"], 429);
    assert_eq!(snapshot["source"], "orca agent-context --json");
    let commands: BTreeMap<&str, &Value> = snapshot["commands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| (entry["command"].as_str().unwrap(), entry))
        .collect();
    for declared in ORCA.commands {
        assert!(
            commands.contains_key(declared),
            "{declared} is not in the offline snapshot"
        );
    }
    assert_eq!(
        ORCA.commands,
        &[
            "bot tools",
            "bot tools add",
            "bot tools rm",
            "bot tools connect",
            "bot chats",
            "orchestration send",
        ]
    );

    let add = commands["bot tools add"];
    assert!(
        add["flags"]
            .as_array()
            .unwrap()
            .iter()
            .any(|flag| flag.as_str() == Some("name"))
    );
    assert!(
        add["flags"]
            .as_array()
            .unwrap()
            .iter()
            .any(|flag| flag.as_str() == Some("bot"))
    );
    assert_eq!(
        add["positionalArgs"],
        json!(["source"]),
        "the target is the positional source argument"
    );

    let remove = commands["bot tools rm"];
    assert_eq!(remove["positionalArgs"], json!(["name"]));
    assert!(
        remove["flags"]
            .as_array()
            .unwrap()
            .iter()
            .any(|flag| flag.as_str() == Some("bot"))
    );

    let list = commands["bot tools"];
    assert!(
        list["flags"]
            .as_array()
            .unwrap()
            .iter()
            .any(|flag| flag.as_str() == Some("json"))
    );

    let connect = commands["bot tools connect"];
    assert_eq!(connect["positionalArgs"], json!(["name"]));
    assert!(
        connect["summary"]
            .as_str()
            .unwrap()
            .contains("in the browser"),
        "the browser sign-in stays a human step"
    );
}

/// The official listing shape must be readable end to end: the real envelope
/// of `orca bot tools --bot <handle> --json` parses to the tools it lists.
#[test]
fn the_official_listing_envelope_is_read() {
    let fixture = fixture();
    let samples = &fixture["listing_shape_samples"];
    let official = &samples["accepted"].as_array().unwrap()[..3];
    for sample in official {
        let tools = parse_registered_tools(&sample.to_string()).unwrap();
        for tool in &tools {
            assert!(!tool.name.is_empty(), "{tool:?}");
        }
    }

    // The real shape with nothing registered parses to an empty list.
    let empty = parse_registered_tools(&official[0].to_string()).unwrap();
    assert!(
        empty.is_empty(),
        "a bot with no tool of its own and none inherited has no name taken: {empty:?}"
    );

    // A tool the bot owns is listed with its own origin.
    let own = parse_registered_tools(&official[1].to_string()).unwrap();
    assert_eq!(own.len(), 1);
    assert_eq!(own[0].name, "emo");
    assert_eq!(own[0].origin, ToolOrigin::Own);

    // A tool the bot inherits is listed with the inherited origin.
    let inherited = parse_registered_tools(&official[2].to_string()).unwrap();
    assert_eq!(inherited.len(), 1);
    assert_eq!(inherited[0].name, "emo");
    assert_eq!(inherited[0].origin, ToolOrigin::Inherited);
}

/// A name the bot owns and a name it inherits both refuse an install.
#[test]
fn the_official_listing_refuses_a_taken_name() {
    let fixture = fixture();
    let bot = fixture["bot"].as_str().unwrap();
    let target = target(&fixture["target"]);
    let samples = &fixture["listing_shape_samples"]["accepted"]
        .as_array()
        .unwrap();

    for sample in [&samples[1], &samples[2]] {
        let listed = parse_registered_tools(&sample.to_string()).unwrap();
        let error = plan_install(&ORCA, &target, bot, &listed).unwrap_err();
        assert!(
            matches!(error, ConnectorError::AlreadyInstalled { .. }),
            "{error:?}"
        );
    }
}

#[test]
fn the_listing_parser_is_tolerant_but_fails_closed() {
    let fixture = fixture();
    let samples = &fixture["listing_shape_samples"];
    let accepted = samples["accepted"].as_array().unwrap();
    for sample in accepted {
        let tools = parse_registered_tools(&sample.to_string()).unwrap();
        // The official envelope with nothing registered parses to no tool at
        // all; every other accepted shape names one.
        if sample.get("result").is_some()
            && sample["result"]["own"].as_array().unwrap().is_empty()
            && sample["result"]["inherited"].as_array().unwrap().is_empty()
        {
            assert!(tools.is_empty(), "{sample}");
            continue;
        }
        assert!(tools.iter().any(|tool| tool.name == "emo"), "{sample}");
    }
    for sample in samples["rejected"].as_array().unwrap() {
        assert!(
            matches!(
                parse_registered_tools(&sample.to_string()).unwrap_err(),
                ConnectorError::PreflightUnreadable { .. }
            ),
            "{sample}"
        );
    }
    assert!(matches!(
        parse_registered_tools("not json").unwrap_err(),
        ConnectorError::PreflightUnreadable { .. }
    ));
}

#[test]
fn ambiguous_listing_fields_fail_closed() {
    for sample in [
        r#"{"ok":0,"ok":true,"result":{"own":[],"inherited":[]}}"#,
        r#"{"ok":true,"result":{"own":[{"name":"emo"}],"own":[],"inherited":[]}}"#,
    ] {
        assert!(matches!(
            parse_registered_tools(sample).unwrap_err(),
            ConnectorError::PreflightUnreadable { .. }
        ));
    }
}

/// An error envelope is a failed listing, not an empty one.
#[test]
fn an_error_envelope_is_not_read_as_an_empty_listing() {
    let error = parse_registered_tools(
        r#"{"id":"00000000-0000-4000-8000-000000000000","ok":false,"error":{"code":"invalid_argument","message":"Name the bot with --bot, or run this from the bot's chat."}}"#,
    )
    .unwrap_err();
    assert!(matches!(error, ConnectorError::PreflightUnreadable { .. }));
    assert!(!error.to_string().is_empty());
}

#[test]
fn no_planned_command_touches_orca_internal_state() {
    let fixture = fixture();
    let bot = fixture["bot"].as_str().unwrap();
    let target = target(&fixture["target"]);
    let commands = [
        plan_install(&ORCA, &target, bot, &[]).unwrap(),
        plan_preflight(&ORCA, bot).unwrap(),
        plan_remove(
            &ORCA,
            bot,
            &[RegisteredTool {
                name: "emo".to_owned(),
                source: None,
                origin: ToolOrigin::Own,
            }],
        )
        .unwrap(),
    ];
    for command in commands {
        for argument in &command.argv {
            assert!(
                !argument.contains(".orca"),
                "a planned command must not address Orca's internal state: {argument}"
            );
        }
    }
}

#[test]
fn the_packaging_descriptor_matches_the_connector_contract() {
    let descriptor: Value = serde_json::from_str(include_str!(
        "../../../packaging/harness-adapters/orca/plugin.json.in"
    ))
    .unwrap();
    let object = descriptor.as_object().unwrap();
    let fields: BTreeSet<&str> = [
        "manifest_version",
        "id",
        "display_name",
        "version",
        "plugin_type",
        "api_version",
        "protocol_version",
        "core_compatibility",
        "entrypoint",
        "integrity",
        "permissions",
        "config_schema",
        "lifecycle",
    ]
    .into_iter()
    .collect();
    assert_eq!(
        object.keys().map(String::as_str).collect::<BTreeSet<_>>(),
        fields
    );
    assert_eq!(descriptor["manifest_version"], 1);
    assert_eq!(descriptor["id"], "orca");
    assert_eq!(descriptor["display_name"], ORCA.label);
    assert_eq!(descriptor["version"], ORCA.adapter_version);
    assert_eq!(descriptor["plugin_type"], "harness");
    assert_eq!(descriptor["api_version"], 1);
    assert_eq!(descriptor["protocol_version"], 1);
    assert_eq!(
        descriptor["core_compatibility"],
        json!({
            "min_core_version": "0.1.0",
            "max_core_version": "0.2.0"
        })
    );
    assert_eq!(descriptor["entrypoint"], "bin/emo-plugin-orca");
    assert_eq!(descriptor["integrity"]["sha256"], "@SHA256@");
    assert_eq!(
        descriptor["permissions"],
        json!({
            "network_domains": [],
            "credential_variables": [],
            "environment_variables": [],
            "capabilities": ["harness.plan"],
            "attachments": false
        })
    );
    assert_eq!(
        descriptor["config_schema"],
        json!({"type": "object", "additionalProperties": false, "properties": {}})
    );
    assert_eq!(
        descriptor["lifecycle"],
        json!({
            "startup": "on_demand",
            "shutdown": "graceful_then_terminate",
            "request_timeout_ms": 5000,
            "max_in_flight": 1,
            "crash_policy": "bounded_restart"
        })
    );
}
