use super::*;
use serde::Serialize;

#[test]
fn old_overwatch_records_default_to_provider_model() {
    use uniterm_core::overwatch::{Operation, State};
    let mut old = serde_json::to_value(State::default()).unwrap();
    old.as_object_mut().unwrap().remove("model");
    old.as_object_mut().unwrap().remove("effort");
    old.as_object_mut().unwrap().remove("model_mode");
    let restored = serde_json::from_value::<State>(old).unwrap();
    assert_eq!(restored.model, None);
    assert_eq!(restored.effort, None);
    assert_eq!(restored.model_mode, None);
    let operation: Operation =
        serde_json::from_str(r#"{"configure":{"provider":"codex","project":null,"manage":false}}"#)
            .unwrap();
    assert!(matches!(
        operation,
        Operation::Configure { model: None, .. }
    ));
}

#[test]
fn overwatch_operations_round_trip_on_binary_and_json_transports() {
    use uniterm_core::overwatch::Operation;
    for operation in [
        Operation::Enable,
        Operation::Disable,
        Operation::Models { request: 7 },
        Operation::Selection {
            provider: "codex".into(),
            model: Some("gpt-6-luna".into()),
            effort: Some("medium".into()),
        },
        Operation::Configure {
            provider: "any-provider".into(),
            model: None,
            project: Some(ProjectId(1)),
            manage: false,
        },
    ] {
        let frame = encode_frame(&ClientMessage::Overwatch {
            operation: operation.clone(),
        });
        let mut decoder = FrameDecoder::new();
        decoder.push(&frame);
        let Some(ClientMessage::Overwatch { operation: decoded }) = decoder.decode().unwrap()
        else {
            panic!("missing Overwatch operation");
        };
        assert_eq!(decoded, operation);
        let json = serde_json::to_string(&operation).unwrap();
        assert_eq!(serde_json::from_str::<Operation>(&json).unwrap(), operation);
    }
}

#[test]
fn workspace_scope_defaults_only_apply_when_no_choice_was_saved() {
    let mut catalog = serde_json::json!({
        "version": 2, "active_project": 1, "projects": []
    });
    let defaults: WorkspaceDefinition = serde_json::from_value(catalog.clone()).unwrap();
    assert!(defaults.agent_scope_workspace);
    assert!(defaults.server_scope_workspace);
    for (agents, servers) in [(false, true), (true, false), (false, false)] {
        catalog["agent_scope_workspace"] = agents.into();
        catalog["server_scope_workspace"] = servers.into();
        let saved: WorkspaceDefinition = serde_json::from_value(catalog.clone()).unwrap();
        assert_eq!(saved.agent_scope_workspace, agents);
        assert_eq!(saved.server_scope_workspace, servers);
    }
}

fn wire_variant<T: Serialize>(value: &T) -> u32 {
    let bytes = bincode::serialize(value).unwrap();
    u32::from_le_bytes(bytes[..4].try_into().unwrap())
}

#[test]
fn timeline_ancestry_and_carryovers_round_trip() {
    use uniterm_core::timeline::{TimelineContext, TimelineDay, TimelineEntry, TimelineKind};
    let entry = TimelineEntry {
        work_summary: Some("Repair auth".into()),
        sequence: 12,
        timestamp_ms: 123,
        context: TimelineContext::default(),
        invocation: None,
        provider: "test".into(),
        session_id: Some("child".into()),
        parent_session_id: Some("parent".into()),
        parent_invocation: Some(7),
        kind: TimelineKind::Agent,
        summary: "Child session observed".into(),
    };
    let day = TimelineDay {
        entries: vec![entry.clone()],
        active_agents: vec![entry],
        active_agents_truncated: true,
        ..Default::default()
    };
    let mut decoder = FrameDecoder::new();
    decoder.push(&encode_frame(&day));
    assert_eq!(decoder.decode::<TimelineDay>().unwrap().unwrap(), day);
    let mut legacy = serde_json::to_value(&day).unwrap();
    let object = legacy.as_object_mut().unwrap();
    object.remove("active_agents");
    object.remove("active_agents_truncated");
    object["entries"][0]
        .as_object_mut()
        .unwrap()
        .remove("parent_session_id");
    object["entries"][0]
        .as_object_mut()
        .unwrap()
        .remove("work_summary");
    let decoded: TimelineDay = serde_json::from_value(legacy).unwrap();
    assert!(decoded.active_agents.is_empty());
    assert!(!decoded.active_agents_truncated);
    assert_eq!(decoded.entries[0].parent_session_id, None);
    assert_eq!(decoded.entries[0].work_summary, None);
}

#[test]
fn clicked_tab_rename_preserves_legacy_menu_frames() {
    let open = |tab| ServerMessage::OpenMenu {
        menu: ChromeMenu::Tabs,
        x: 1,
        y: 1,
        width: 12,
        open_up: false,
        tab,
    };
    let target = (PaneId(7), "build".to_owned());
    let mut decoder = FrameDecoder::new();
    let extended = encode_frame(&open(Some(target.clone())));
    decoder.push(&extended);
    assert!(matches!(decoder.decode_server().unwrap(),
        Some(ServerMessage::OpenMenu { tab: Some(actual), .. }) if actual == target));
    decoder.push(&extended);
    assert!(matches!(
        decoder.decode::<ServerMessage>().unwrap(),
        Some(ServerMessage::OpenMenu { tab: None, .. })
    ));
    decoder.push(&encode_frame(&open(None)));
    assert!(matches!(
        decoder.decode_server().unwrap(),
        Some(ServerMessage::OpenMenu { tab: None, .. })
    ));
    decoder.push(&encode_frame(&ClientMessage::RenameClickedTab {
        pane: target.0,
        name: String::new(),
    }));
    assert!(matches!(decoder.decode_client().unwrap(),
        Some(ClientMessage::RenameClickedTab { pane: PaneId(7), name }) if name.is_empty()));
}

#[test]
fn tab_width_patch_preserves_protocol_37_and_legacy_receivers() {
    let patch = SettingsPatch {
        tab_widths: TabWidthPatch {
            tabs: None,
            sub_tabs: Some(37),
        },
        ..Default::default()
    };
    let mut decoder = FrameDecoder::new();
    let extended = patch.clone().encode_apply();
    decoder.push(&extended);
    assert!(
        matches!(decoder.decode_client().unwrap(), Some(ClientMessage::SettingsApply(actual)) if actual == patch)
    );
    decoder.push(&extended);
    assert!(
        matches!(decoder.decode::<ClientMessage>().unwrap(), Some(ClientMessage::SettingsApply(actual)) if actual == SettingsPatch::default())
    );
    decoder.push(&encode_frame(&ClientMessage::SettingsApply(
        SettingsPatch::default(),
    )));
    assert!(
        matches!(decoder.decode_client().unwrap(), Some(ClientMessage::SettingsApply(actual)) if actual == SettingsPatch::default())
    );
}

#[test]
fn combined_projects_settings_and_wire_messages_preserve_protocol_37() {
    assert_eq!(WIRE_PROTOCOL_VERSION, 37);
    let patch = SettingsPatch {
        tab_widths: TabWidthPatch {
            tabs: Some(12),
            sub_tabs: None,
        },
        combined_projects: Some(true),
        ..Default::default()
    };
    let mut decoder = FrameDecoder::new();
    let encoded = patch.clone().encode_apply();
    decoder.push(&encoded);
    assert!(
        matches!(decoder.decode_client().unwrap(), Some(ClientMessage::SettingsApply(actual)) if actual == patch)
    );
    // Legacy receivers still decode the core SettingsApply message cleanly.
    decoder.push(&encoded);
    assert!(
        matches!(decoder.decode::<ClientMessage>().unwrap(), Some(ClientMessage::SettingsApply(actual)) if actual == SettingsPatch::default())
    );
    // Only combined_projects set also round-trips without altering tab_widths.
    let toggle_only = SettingsPatch {
        combined_projects: Some(false),
        ..Default::default()
    };
    decoder.push(&toggle_only.clone().encode_apply());
    assert!(
        matches!(decoder.decode_client().unwrap(), Some(ClientMessage::SettingsApply(actual)) if actual == toggle_only)
    );

    let view = CombinedProjectsView {
        current: CombinedServerBadge {
            label: "Local".into(),
            icon: None,
            color: None,
            local: true,
        },
        before: Vec::new(),
        after: vec![CombinedProjectEntry {
            source: CombinedProjectSource::Remote {
                profile_id: 2,
                workspace: "agents".into(),
            },
            project: ProjectId(5),
            name: "api".into(),
            detail: "~/src/api".into(),
            attention: 1,
            badge: CombinedServerBadge {
                label: "Build".into(),
                icon: Some("★".into()),
                color: Some("amber".into()),
                local: false,
            },
        }],
    };
    decoder.push(&encode_frame(&ClientMessage::CombinedProjects(Some(
        view.clone(),
    ))));
    assert!(matches!(
        decoder.decode_client().unwrap(),
        Some(ClientMessage::CombinedProjects(Some(actual))) if actual == view
    ));
    // Tab moves between Projects are appended to the same vocabulary.
    decoder.push(&encode_frame(&ClientMessage::TabMoveTargets {
        clicked: true,
        request: 9,
    }));
    assert!(matches!(
        decoder.decode_client().unwrap(),
        Some(ClientMessage::TabMoveTargets {
            clicked: true,
            request: 9
        })
    ));
    decoder.push(&encode_frame(&ClientMessage::TabMoveToProject {
        pane: PaneId(7),
        from: ProjectId(1),
        project: ProjectId(2),
    }));
    assert!(matches!(
        decoder.decode_client().unwrap(),
        Some(ClientMessage::TabMoveToProject {
            pane: PaneId(7),
            from: ProjectId(1),
            project: ProjectId(2),
        })
    ));
    let offer = ServerMessage::TabMoveTargets {
        request: 9,
        source: Some(TabMoveSource {
            pane: PaneId(7),
            project: ProjectId(1),
            label: "2:build".into(),
            children: 1,
        }),
        projects: vec![TabMoveDestination {
            project: ProjectId(2),
            name: "docs".into(),
            root: "/tmp".into(),
        }],
        error: None,
    };
    decoder.push(&encode_frame(&offer));
    assert!(matches!(
        decoder.decode_server().unwrap(),
        Some(ServerMessage::TabMoveTargets { request: 9, source: Some(source), projects, error: None })
            if source.pane == PaneId(7) && projects.len() == 1
    ));
    decoder.push(&encode_frame(&ServerMessage::TabMovedToProject {
        error: Some("gone".into()),
    }));
    assert!(matches!(
        decoder.decode_server().unwrap(),
        Some(ServerMessage::TabMovedToProject { error: Some(_) })
    ));
    decoder.push(&encode_frame(&ServerMessage::CombinedProjectSelect {
        source: CombinedProjectSource::Remote {
            profile_id: 2,
            workspace: "agents".into(),
        },
        project: ProjectId(5),
    }));
    assert!(matches!(
        decoder.decode_server().unwrap(),
        Some(ServerMessage::CombinedProjectSelect {
            source: CombinedProjectSource::Remote {
                profile_id: 2,
                ref workspace,
            },
            project: ProjectId(5),
        }) if workspace == "agents"
    ));
}

#[test]
fn tab_label_alignment_settings_round_trip_on_protocol_32() {
    assert_eq!(WIRE_PROTOCOL_VERSION, 37);
    for alignment in uniterm_core::TabLabelAlignment::ALL {
        let patch = SettingsPatch {
            tab_label_alignment: Some(alignment.name().into()),
            ..Default::default()
        };
        let mut decoder = FrameDecoder::new();
        decoder.push(&encode_frame(&ClientMessage::SettingsApply(patch.clone())));
        assert!(
            matches!(decoder.decode::<ClientMessage>().unwrap().unwrap(),
            ClientMessage::SettingsApply(actual) if actual == patch)
        );
    }
}

#[test]
fn guardrail_settings_round_trip_on_current_wire_protocol() {
    assert_eq!(WIRE_PROTOCOL_VERSION, 37);
    let bytes = encode_frame(&ClientMessage::SettingsApply(SettingsPatch {
        guardrail_max_active_runs: Some(4),
        guardrail_max_role_panes: Some(12),
        guardrail_max_iterations: Some(5),
        guardrail_max_elapsed_minutes: Some(90),
        guardrail_allowed_projects: Some("api; /work/web".into()),
        ..SettingsPatch::default()
    }));
    let mut decoder = FrameDecoder::new();
    decoder.push(&bytes);
    assert!(matches!(
        decoder.decode::<ClientMessage>().unwrap().unwrap(),
        ClientMessage::SettingsApply(SettingsPatch {
            guardrail_max_active_runs: Some(4),
            guardrail_max_role_panes: Some(12),
            guardrail_max_iterations: Some(5),
            guardrail_max_elapsed_minutes: Some(90),
            guardrail_allowed_projects: Some(ref selectors),
                ..
        }) if selectors == "api; /work/web"
    ));
}

#[test]
fn delegation_surface_round_trips_on_both_protocols() {
    assert_eq!(WIRE_PROTOCOL_VERSION, 37);

    // Binary attach protocol mirrors.
    let bytes = encode_frame(&ClientMessage::DelegationArm { pane: PaneId(7) });
    let mut decoder = FrameDecoder::new();
    decoder.push(&bytes);
    assert!(matches!(
        decoder.decode::<ClientMessage>().unwrap().unwrap(),
        ClientMessage::DelegationArm { pane: PaneId(7) }
    ));

    let entry = DelegationEntry {
        pane: PaneId(7),
        agent: "claude".into(),
        invocation: Some(3),
        armed_at_ms: 42,
        answers_used: 2,
        answers_remaining: 28,
        unlimited: false,
    };
    decoder.push(&encode_frame(&ServerMessage::Delegation {
        entries: vec![entry.clone()],
        error: None,
    }));
    assert!(matches!(
        decoder.decode::<ServerMessage>().unwrap().unwrap(),
        ServerMessage::Delegation { entries, error: None } if entries == vec![entry.clone()]
    ));

    // The explain reply carries a verdict, and the verdict must decode
    // over bincode: serde's internally-tagged enums cannot (they need
    // `deserialize_any`), which once dropped every explain reply.
    for verdict in [
        uniterm_core::DelegateVerdict::Allow,
        uniterm_core::DelegateVerdict::Withhold {
            reason: "the hourly answer budget is exhausted; re-arm to resume".into(),
        },
    ] {
        decoder.push(&encode_frame(&ServerMessage::DelegationExplained {
            pane: PaneId(7),
            found: true,
            verdict: verdict.clone(),
        }));
        assert!(matches!(
            decoder.decode::<ServerMessage>().unwrap().unwrap(),
            ServerMessage::DelegationExplained { pane: PaneId(7), found: true, verdict: decoded } if decoded == verdict
        ));
    }

    // NDJSON control protocol.
    let request = ControlRequest {
        version: CONTROL_API_VERSION,
        id: 9,
        workspace: "Work".into(),
        command: ControlCommand::DelegationArm {
            pane: PaneId(7),
            confirmed: true,
        },
    };
    let json = serde_json::to_string(&request).unwrap();
    assert_eq!(
        serde_json::from_str::<ControlRequest>(&json).unwrap(),
        request
    );
    assert!(json.contains("\"delegation_arm\""));

    let explanation = ControlResult::DelegationExplanation {
        pane: PaneId(7),
        found: true,
        verdict: uniterm_core::DelegateVerdict::Withhold {
            reason: "no delegation-allow rule matches".into(),
        },
    };
    let response = ControlResponse::ok(9, explanation);
    let json = serde_json::to_string(&response).unwrap();
    assert_eq!(
        serde_json::from_str::<ControlResponse>(&json).unwrap(),
        response
    );
    assert!(json.contains("\"delegation_explanation\""));
    assert!(json.contains("\"withhold\""));

    let response = ControlResponse::ok(
        9,
        ControlResult::Delegation {
            entries: vec![entry],
        },
    );
    let json = serde_json::to_string(&response).unwrap();
    assert!(json.contains("\"delegation\""));
    assert_eq!(
        serde_json::from_str::<ControlResponse>(&json).unwrap(),
        response
    );

    for command in [
        ControlCommand::DelegationDisarm { pane: PaneId(7) },
        ControlCommand::DelegationStatus { pane: None },
        ControlCommand::DelegationExplain { pane: PaneId(7) },
    ] {
        let request = ControlRequest {
            version: CONTROL_API_VERSION,
            id: 1,
            workspace: "W".into(),
            command,
        };
        let json = serde_json::to_string(&request).unwrap();
        assert_eq!(
            serde_json::from_str::<ControlRequest>(&json).unwrap(),
            request
        );
    }
    for (bytes, expected) in [
        (
            encode_frame(&ClientMessage::DelegationDisarm { pane: PaneId(7) }),
            "disarm",
        ),
        (
            encode_frame(&ClientMessage::DelegationStatus {
                pane: Some(PaneId(7)),
            }),
            "status",
        ),
        (
            encode_frame(&ClientMessage::DelegationExplain { pane: PaneId(7) }),
            "explain",
        ),
    ] {
        let mut decoder = FrameDecoder::new();
        decoder.push(&bytes);
        let decoded = decoder.decode::<ClientMessage>().unwrap().unwrap();
        let matched = matches!(
            (expected, decoded),
            (
                "disarm",
                ClientMessage::DelegationDisarm { pane: PaneId(7) }
            ) | (
                "status",
                ClientMessage::DelegationStatus {
                    pane: Some(PaneId(7))
                }
            ) | (
                "explain",
                ClientMessage::DelegationExplain { pane: PaneId(7) }
            )
        );
        assert!(matched, "{expected} mirror must round-trip");
    }
}

#[test]
fn direct_pane_attach_roles_round_trip_on_the_binary_stream() {
    let bytes = encode_frame(&ClientMessage::PaneAttach {
        pane: PaneId(7),
        role: PaneAttachRole::Takeover,
    });
    let mut decoder = FrameDecoder::new();
    decoder.push(&bytes);
    assert!(matches!(
        decoder.decode::<ClientMessage>().unwrap().unwrap(),
        ClientMessage::PaneAttach {
            pane: PaneId(7),
            role: PaneAttachRole::Takeover,
        }
    ));
}

#[test]
fn remote_workspace_catalog_and_project_result_round_trip() {
    let mut decoder = FrameDecoder::new();
    decoder.push(&encode_frame(&ClientMessage::WorkspaceList));
    assert!(matches!(
        decoder.decode::<ClientMessage>().unwrap(),
        Some(ClientMessage::WorkspaceList)
    ));

    decoder.push(&encode_frame(&ServerMessage::Workspaces {
        current: "Work".into(),
        entries: vec![WorkspaceInfo {
            name: "Work".into(),
            windows: 3,
            panes: 5,
            projects: 2,
            running: true,
        }],
    }));
    assert!(matches!(
        decoder.decode::<ServerMessage>().unwrap(),
        Some(ServerMessage::Workspaces { current, entries })
            if current == "Work" && entries[0].panes == 5
    ));

    decoder.push(&encode_frame(&ServerMessage::ProjectCreated {
        error: Some("missing remote folder".into()),
    }));
    assert!(matches!(
        decoder.decode::<ServerMessage>().unwrap(),
        Some(ServerMessage::ProjectCreated { error: Some(error) })
            if error == "missing remote folder"
    ));
}

#[test]
fn run_inspection_round_trips_on_binary_and_handwritten_json() {
    let request = ClientMessage::RunList {
        project: Some(ProjectId(7)),
        active_only: true,
    };
    let bytes = encode_frame(&request);
    let mut decoder = FrameDecoder::new();
    decoder.push(&bytes);
    assert!(matches!(
        decoder.decode::<ClientMessage>().unwrap(),
        Some(ClientMessage::RunList {
            project: Some(ProjectId(7)),
            active_only: true,
        })
    ));

    let control = ControlRequest {
        version: CONTROL_API_VERSION,
        id: 3,
        workspace: "work".into(),
        command: ControlCommand::RunList {
            project: Some(ProjectId(7)),
            active_only: true,
        },
    };
    let json = serde_json::to_value(control).unwrap();
    assert_eq!(json["method"], "run_list");
    assert_eq!(json["params"]["project"], 7);
    assert_eq!(json["params"]["active_only"], true);
}

#[test]
fn artifact_inspection_round_trips_on_binary_and_handwritten_json() {
    let request = ClientMessage::ArtifactList {
        project: Some(ProjectId(7)),
        run: Some(RunId(8)),
        include_superseded: true,
    };
    let bytes = encode_frame(&request);
    let mut decoder = FrameDecoder::new();
    decoder.push(&bytes);
    assert!(matches!(
        decoder.decode::<ClientMessage>().unwrap(),
        Some(ClientMessage::ArtifactList {
            project: Some(ProjectId(7)),
            run: Some(RunId(8)),
            include_superseded: true,
        })
    ));

    let control: ControlRequest = serde_json::from_str(
        r#"{"version":1,"id":5,"workspace":"work","method":"artifact_list","params":{"project":7,"run":8,"include_superseded":false}}"#,
    )
    .unwrap();
    assert_eq!(
        control.command,
        ControlCommand::ArtifactList {
            project: Some(ProjectId(7)),
            run: Some(RunId(8)),
            include_superseded: false,
        }
    );
}

#[test]
fn child_run_fork_round_trips_on_binary_and_control_protocols() {
    let fork = RunForkRequest {
        parent: RunId(8),
        name: "alternative".into(),
        path: "/work/alternative".into(),
        base: Some("main".into()),
    };
    let bytes = encode_frame(&ClientMessage::RunFork { fork: fork.clone() });
    let mut decoder = FrameDecoder::new();
    decoder.push(&bytes);
    assert!(matches!(
        decoder.decode::<ClientMessage>().unwrap(),
        Some(ClientMessage::RunFork { fork: decoded }) if decoded == fork
    ));

    let control: ControlRequest = serde_json::from_str(
        r#"{"version":1,"id":9,"workspace":"work","method":"run_fork","params":{"fork":{"parent":8,"name":"alternative","path":"/work/alternative","base":"main"}}}"#,
    )
    .unwrap();
    assert_eq!(control.command, ControlCommand::RunFork { fork });
}

#[test]
fn broader_control_resources_keep_human_writable_json_shapes() {
    let task: ControlRequest = serde_json::from_str(
        r#"{"version":1,"id":10,"workspace":"work","method":"task_set_status","params":{"id":4,"status":"Doing"}}"#,
    )
    .unwrap();
    assert_eq!(
        task.command,
        ControlCommand::TaskSetStatus {
            id: 4,
            status: uniterm_core::TaskStatus::Doing,
        }
    );

    let tab: ControlRequest = serde_json::from_str(
        r#"{"version":1,"id":11,"workspace":"work","method":"tab_move","params":{"project":2,"tab":3,"direction":"Next"}}"#,
    )
    .unwrap();
    assert_eq!(
        tab.command,
        ControlCommand::TabMove {
            project: ProjectId(2),
            tab: 3,
            direction: TabMoveDirection::Next,
        }
    );
}

#[test]
fn orchestration_launch_has_one_human_writable_control_shape() {
    let request = ControlRequest {
        version: CONTROL_API_VERSION,
        id: 4,
        workspace: "work".into(),
        command: ControlCommand::OrchestrationStart {
            launch: OrchestrationLaunch {
                kind: OrchestrationKind::Workflow,
                template: Some("pair".into()),
                goal: "ship it".into(),
                provider: Some("claude".into()),
                role_providers: vec![RoleProviderSelection {
                    role: "verifier".into(),
                    provider: "codex".into(),
                }],
                project: None,
            },
        },
    };
    let json = serde_json::to_value(request).unwrap();
    assert_eq!(json["method"], "orchestration_start");
    assert_eq!(json["params"]["launch"]["kind"], "workflow");
    assert_eq!(json["params"]["launch"]["provider"], "claude");
    assert_eq!(
        json["params"]["launch"]["role_providers"][0]["role"],
        "verifier"
    );
    assert_eq!(
        json["params"]["launch"]["role_providers"][0]["provider"],
        "codex"
    );
    assert_eq!(
        serde_json::from_str::<OrchestrationKind>("\"Workflow\"").unwrap(),
        OrchestrationKind::Workflow
    );
}

#[test]
fn established_wire_variants_keep_their_discriminants() {
    assert_eq!(wire_variant(&Command::Split(SplitAxis::LeftRight)), 0);
    assert_eq!(wire_variant(&Command::Today), 17);
    assert_eq!(
        wire_variant(&ClientMessage::Mouse {
            x: 1,
            y: 1,
            kind: MouseKind::Click,
        }),
        39
    );
    assert_eq!(wire_variant(&ClientMessage::PaneList), 40);
    assert_eq!(
        wire_variant(&ClientMessage::PaneFocus { pane: PaneId(1) }),
        41
    );
    assert_eq!(
        wire_variant(&ClientMessage::HierarchyFocus {
            project: ProjectId(1),
            tab: 1,
            pane: Some(1),
        }),
        42
    );

    assert_eq!(
        wire_variant(&ServerMessage::OpenMenu {
            menu: ChromeMenu::Tabs,
            x: 1,
            y: 1,
            width: 1,
            open_up: false,
            tab: None,
        }),
        16
    );
    assert_eq!(
        wire_variant(&ServerMessage::OpenChromeAction {
            action: ChromeAction::NewTask,
        }),
        17
    );
    assert_eq!(
        wire_variant(&ServerMessage::Panes {
            workspace: String::new(),
            panes: Vec::new(),
        }),
        18
    );
    assert_eq!(
        wire_variant(&ServerMessage::PaneFocused {
            pane: PaneId(1),
            found: true,
        }),
        19
    );
    assert_eq!(
        wire_variant(&ServerMessage::HierarchyFocused {
            project: ProjectId(1),
            tab: 1,
            pane: Some(1),
            focused: Some(PaneId(1)),
        }),
        20
    );
}

#[test]
fn doctor_reads_older_resource_reports_without_pending_storage() {
    let report = serde_json::json!({"type": "doctor", "data": {
        "soft_limit": 96, "hard_limit": 96, "pending_panes": 0, "durability_error": null
    }});
    assert!(matches!(
        serde_json::from_value(report),
        Ok(ControlResult::Doctor {
            storage_repair_pending: false,
            ..
        })
    ));
}

#[test]
fn workspace_names_are_path_safe_and_bounded() {
    for valid in ["default", "work.api-2", "_scratch"] {
        assert_eq!(validate_workspace_name(valid), Ok(()));
    }
    for invalid in ["", ".", "..", "../work", "a/b", "two words", " trailing"] {
        assert!(validate_workspace_name(invalid).is_err(), "{invalid}");
    }
    assert_eq!(
        validate_workspace_name(&"x".repeat(MAX_WORKSPACE_NAME_BYTES + 1)),
        Err(WorkspaceNameError::TooLong)
    );
}

#[test]
fn agent_evidence_authority_matches_reconciliation_order() {
    assert!(DetectionAuthority::Grid > DetectionAuthority::Process);
    assert!(DetectionAuthority::Log > DetectionAuthority::Grid);
    assert!(DetectionAuthority::Osc777 > DetectionAuthority::Log);
    assert!(DetectionAuthority::KernelExit > DetectionAuthority::Osc777);
}

#[test]
fn workspace_catalog_keys_are_path_safe_and_reversible() {
    for name in ["default", "Client Work", "../../outside", "café"] {
        let key = workspace_catalog_key(name);
        assert!(key.chars().all(|character| character.is_ascii_hexdigit()));
        assert_eq!(workspace_name_from_catalog_key(&key).as_deref(), Some(name));
    }
    assert_eq!(workspace_name_from_catalog_key("../bad"), None);
}

#[test]
fn workspace_layout_rejects_invalid_ratios_and_excessive_panes() {
    let invalid_ratio = WorkspaceLayoutDefinition::Split {
        dir: SplitDir::Horizontal,
        first_ratio: 0,
        first: Box::new(WorkspaceLayoutDefinition::Pane),
        second: Box::new(WorkspaceLayoutDefinition::Pane),
    };
    assert!(!invalid_ratio.is_valid());

    let mut excessive = WorkspaceLayoutDefinition::Pane;
    for _ in 1..=WorkspaceLayoutDefinition::MAX_PANES {
        excessive = WorkspaceLayoutDefinition::Split {
            dir: SplitDir::Vertical,
            first_ratio: 5_000,
            first: Box::new(WorkspaceLayoutDefinition::Pane),
            second: Box::new(excessive),
        };
    }
    assert!(!excessive.is_valid());
}
