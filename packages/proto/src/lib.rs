//! The GeneHub client session protocol, defined once.
//!
//! Rust is the source of truth and the TypeScript definitions are generated
//! from it (`cargo test -p genehub-proto`, output in `bindings/index.ts`).
//! Writing the protocol twice is how frontend and backend drift apart around
//! the third field rename; generating one from the other makes that impossible.

// Shared wire types use the same base derives and TypeScript export.
// A wire_optional field is omitted when absent and optional in TypeScript.
// wire_tag sets the serde tag and camelCase variants and fields.
macro_rules! wire_types {
    ($($(#[$($attribute:tt)*])* pub $kind:ident $name:ident $fields:tt)*) => {
        $(wire_types!(@$kind [$(#[$($attribute)*])*] $name $fields);)*
    };
    (@struct [$($attribute:tt)*] $name:ident $fields:tt) => {
        wire_types!(@fields [
            $($attribute)*
            #[serde(rename_all = "camelCase")]
            pub struct $name
        ] [] $fields);
    };
    (@enum [#[wire_tag($tag:literal $(, $ts_fields:literal)?)] $($attribute:tt)*] $name:ident $variants:tt) => {
        wire_types!(@wire
            $($attribute)*
            #[serde(tag = $tag, rename_all = "camelCase", rename_all_fields = "camelCase")]
            $(#[ts(rename_all_fields = $ts_fields)])?
            pub enum $name $variants
        );
    };
    (@enum [$($attribute:tt)*] $name:ident $variants:tt) => {
        wire_types!(@wire $($attribute)* pub enum $name $variants);
    };
    (@wire $($item:tt)*) => {
        #[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize, ts_rs::TS)]
        #[ts(export, export_to = "index.ts")]
        $($item)*
    };
    (@fields $header:tt [$($out:tt)*] {
        #[wire_optional] $(#[$attr:meta])* pub $name:ident: Option<$ty:ty>, $($rest:tt)*
    }) => {
        wire_types!(@fields $header [
            $($out)*
            $(#[$attr])*
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            pub $name: Option<$ty>,
        ] { $($rest)* });
    };
    // ts-rs needs to see the Option constructor for explicit ts(optional) fields.
    (@fields $header:tt [$($out:tt)*] {
        $(#[$attr:meta])* $vis:vis $name:ident: Option<$ty:ty>, $($rest:tt)*
    }) => {
        wire_types!(@fields $header [$($out)* $(#[$attr])* $vis $name: Option<$ty>,] { $($rest)* });
    };
    (@fields $header:tt [$($out:tt)*] {
        $(#[$attr:meta])* $vis:vis $name:ident: $ty:ty, $($rest:tt)*
    }) => {
        wire_types!(@fields $header [$($out)* $(#[$attr])* $vis $name: $ty,] { $($rest)* });
    };
    (@fields [$($header:tt)*] [$($out:tt)*] {}) => {
        wire_types!(@wire $($header)* { $($out)* });
    };
}

macro_rules! frame_kinds {
    ($(#[$doc:meta])* $name:ident { $($kind:ident = $code:literal),+ $(,)? }) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        #[repr(u8)]
        pub enum $name { $($kind = $code),+ }

        impl $name {
            pub fn from_byte(value: u8) -> Option<Self> {
                match value { $($code => Some(Self::$kind),)+ _ => None }
            }

            #[cfg(test)]
            pub(crate) const OPCODES: &[(&str, u8)] = &[$((stringify!($kind), $code)),+];
        }
    };
}

pub mod access;
pub use access::*;
pub mod call;
pub use call::*;
pub mod client_debug;
pub use client_debug::*;
pub mod preview_feedback;
pub use preview_feedback::*;
pub mod data;
pub mod domain;
pub mod event;
pub mod live;
pub use live::*;
pub mod pty;
pub use pty::*;
pub mod registry;
pub mod remote_desktop;
pub mod rpc;
pub mod session_views;
pub mod speech;
pub mod sync;
pub use remote_desktop::*;
pub mod timeline;

pub use data::*;
pub use domain::*;
pub use event::*;
pub use rpc::*;
pub use speech::*;
pub use sync::*;
pub use timeline::*;

/// Preserve an explicitly supplied JSON null, distinct from an omitted field.
/// Use with serde(default) on optional JSON data fields.
pub fn deserialize_present_json<'de, D>(
    deserializer: D,
) -> Result<Option<serde_json::Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    serde::Deserialize::deserialize(deserializer).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Round-trip is the property worth pinning: the wire form is the contract,
    /// and an independent check that it survives a serialize/deserialize cycle
    /// catches tag and rename mistakes that no amount of reading will.
    fn round_trip<T>(value: T)
    where
        T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        let encoded = serde_json::to_string(&value).expect("serialize");
        let decoded: T = serde_json::from_str(&encoded).expect("deserialize");
        assert_eq!(value, decoded, "round trip changed the value: {encoded}");
    }

    #[test]
    fn removed_state_paths_are_rejected_on_the_wire() {
        for request in [
            json!({"type": "agent.list"}),
            json!({"type": "agent.requests"}),
            json!({"type": "catalog.sync", "payload": {"knownSessions": [], "knownWorkspaces": []}}),
            json!({"type": "update.downloadState"}),
            json!({"type": "workspace.list"}),
            json!({"type": "settings.get"}),
            json!({"type": "session.page", "payload": {"requests": []}}),
            json!({"type": "session.list", "payload": {"lean": true}}),
            json!({"type": "session.changes", "payload": {"workspaceIds": ["w"], "lean": true, "limit": 5}}),
            json!({"type": "process.list"}),
            json!({"type": "process.workspaceList", "payload": {"workspaceId": "w"}}),
            json!({"type": "hub.status"}),
            json!({"type": "hub.machines"}),
            json!({"type": "device.list"}),
            json!({"type": "access.list"}),
            json!({"type": "fileAccess.list"}),
            json!({"type": "provider.list"}),
            json!({"type": "speech.capabilities"}),
            json!({"type": "agentSpace.children", "payload": {"workspaceId": "w"}}),
            json!({"type": "session.forkRouted", "payload": {"sessionId": "s", "turnId": "t", "workspaceId": "w", "tags": ["Max"]}}),
            json!({"type": "file.tree", "payload": {"workspaceId": "w", "depth": 1}}),
            json!({"type": "git.status", "payload": {"workspaceId": "w"}}),
            json!({"type": "subscribe", "payload": {"sessionId": "s", "sinceSeq": 1}}),
            json!({"type": "unsubscribe", "payload": {"sessionId": "s"}}),
        ] {
            let call = Call {
                key: "machine".into(),
                name: request["type"].as_str().unwrap().into(),
                args: request.get("payload").cloned(),
                if_token: None,
                op_id: None,
            };
            assert!(call.decode().is_err());
        }
    }

    #[test]
    fn timeline_items_survive_a_round_trip() {
        round_trip(TimelineItem::AssistantMessage {
            id: "i1".into(),
            text: "hi".into(),
            received_at_ms: None,
        });
        round_trip(TimelineItem::ToolCall {
            id: "i2".into(),
            name: "shell".into(),
            status: ToolStatus::Ok,
            detail: ToolCallDetail::Shell {
                command: "ls".into(),
                output: "a\nb".into(),
                exit_code: Some(0),
            },
            images: vec![],
            started_at_ms: None,
            finished_at_ms: None,
        });
        round_trip(TimelineItem::ToolCall {
            id: "i3".into(),
            name: "mystery".into(),
            status: ToolStatus::Running,
            detail: ToolCallDetail::Unknown {
                raw: json!({"anything": [1, 2, 3]}),
            },
            images: vec![],
            started_at_ms: None,
            finished_at_ms: None,
        });
    }

    #[test]
    fn every_request_variant_parses_from_its_wire_name() {
        let artifact = Call::from_arguments(
            "session.artifact.begin",
            json!({
                "sessionId": "s",
                "files": [{"name": "events.jsonl", "mime": "application/x-ndjson", "bytes": 0}],
                "metadata": {"schema": "genehub.preview-runtime.v2"}
            }),
        )
        .unwrap();
        assert!(matches!(
            artifact.decode().unwrap(),
            registry::NativeAction::SessionArtifactBegin(_)
        ));
        for destination in [json!({}), json!({"workspaceId": "w", "tags": ["Max"]})] {
            let call = Call::from_arguments(
                "session.fork",
                json!({
                    "source": {"kind": "local", "data": {"sessionId": "s", "turnId": "t"}},
                    "destination": destination,
                }),
            )
            .unwrap();
            assert!(matches!(
                call.decode().unwrap(),
                registry::NativeAction::SessionFork(_)
            ));
        }
        assert!(
            serde_json::from_value::<ForkRead>(json!({"sessionId": "s", "turnId": "t"})).is_ok()
        );
        let rename = Call::from_arguments(
            "workspace.rename",
            json!({"workspaceId": "w", "name": "demo"}),
        )
        .unwrap();
        assert!(matches!(
            rename.decode().unwrap(),
            registry::NativeAction::WorkspaceRename(_)
        ));
        let send =
            Call::from_arguments("session.send", json!({"sessionId": "s", "text": "go"})).unwrap();
        assert!(matches!(
            send.decode().unwrap(),
            registry::NativeAction::SessionSend(args)
                if args.attachments.is_empty() && args.message_id.is_none()
        ));
        let commit =
            Call::from_arguments("git.commit", json!({"workspaceId": "w", "message": "m"}))
                .unwrap();
        assert!(matches!(
            commit.decode().unwrap(),
            registry::NativeAction::GitCommit(args) if args.paths.is_empty()
        ));
    }

    #[test]
    fn session_runtime_actions_accept_only_the_registered_arguments() {
        for (name, args) in [
            (
                "session.configure",
                json!({"sessionId": "s", "modelId": "gpt"}),
            ),
            (
                "session.configure",
                json!({"sessionId": "s", "axisId": "verbosity", "valueId": "brief"}),
            ),
            (
                "session.switchAgent",
                json!({"sessionId": "s", "target": {"agentId": "codex", "modelId": "gpt"}}),
            ),
            ("session.route", json!({"sessionId": "s", "tags": ["Pro"]})),
        ] {
            let call = Call::from_arguments(name, args).unwrap();
            let decoded = call.decode();
            assert!(decoded.is_ok(), "{name} {decoded:?}");
        }
        let bad = json!({"sessionId": "s", "modelId": "gpt", "effortId": "high"});
        assert!(Call::from_arguments("session.configure", bad)
            .unwrap()
            .decode()
            .is_err());
    }

    #[test]
    fn preview_annotation_edits_restore_conditions_from_the_call_envelope() {
        let call = Call::from_arguments(
            "session.previewAnnotations.edit",
            json!({
                "sessionId": "s", "operation": "remove", "expectedRevision": 8, "ids": ["sent"],
            }),
        )
        .unwrap();
        assert_eq!(call.if_token, Some(json!(8)));
        let decoded = call.decode().unwrap();
        assert!(matches!(
            decoded,
            registry::NativeAction::SessionPreviewAnnotationsEdit(SessionPreviewEditArgs {
                change: PreviewAnnotationEdit::Remove {
                    expected_revision: Some(8),
                    ..
                },
                ..
            })
        ));
    }

    #[test]
    fn optional_request_fields_may_be_omitted() {
        let request: registry::NativeAction = serde_json::from_value(
            json!({"type": "session.create", "payload": {"workspaceId": "w", "agentId": "genet"}}),
        )
        .expect("parse");
        let registry::NativeAction::SessionCreate(args) = request else {
            panic!("wrong variant: {request:?}");
        };
        let SessionCreationRoute::Concrete {
            model_id,
            effort_id,
            ..
        } = args.route
        else {
            panic!("wrong route: {:?}", args.route);
        };
        assert!(model_id.is_none());
        assert!(effort_id.is_none());
        assert!(args.title.is_none());
        let fork: ForkArgs = serde_json::from_value(json!({
            "source": {"kind": "local", "data": {"sessionId": "s", "turnId": "t"}},
            "destination": {}
        }))
        .expect("parse a fork without an explicit target");
        assert!(matches!(
            fork.destination,
            ForkDestination::Explicit { target: None }
        ));
    }

    #[test]
    fn diagnostics_omit_an_absent_categorical_code() {
        let event = SupportDiagnosticEvent {
            at: "2026-08-12T00:00:00.000Z".into(),
            component: "daemon".into(),
            operation: "lifecycle".into(),
            outcome: "started".into(),
            code: None,
            count: 1,
        };
        let encoded = serde_json::to_value(event).expect("serialize diagnostic event");
        assert_eq!(encoded.get("code"), None, "None must be absent, not null");
    }

    #[test]
    fn fork_target_survives_the_wire() {
        round_trip(ForkArgs {
            source: ForkSource::Local(ForkRead {
                session_id: "source".into(),
                turn_id: "turn-7".into(),
            }),
            destination: ForkDestination::Explicit {
                target: Some(ForkTarget {
                    workspace_id: Some("target-workspace".into()),
                    runtime: SessionAgentTarget {
                        agent_id: "claude".into(),
                        model_id: Some("sonnet".into()),
                        mode_id: None,
                        effort_id: None,
                        fast: None,
                        runtime_values: Default::default(),
                    },
                }),
            },
        });
    }

    #[test]
    fn portable_fork_transfer_survives_the_wire() {
        round_trip(ForkTransfer {
            source_session_id: "source".into(),
            source_turn_id: "turn-7".into(),
            source_agent_id: "codex".into(),
            source_round_id: Some("round-3".into()),
            title: Some("Investigate".into()),
            items: vec![TimelineItem::AssistantMessage {
                id: "a1".into(),
                text: "done".into(),
                received_at_ms: None,
            }],
            blob_appendix: vec![],
            coverage: HistoryCoverage {
                source_item_count: Some(1),
                retained_item_count: 1,
                omitted_item_count: 0,
                retrieval: RetrievalCapability::Genehub,
                reason: None,
            },
        });
    }

    #[test]
    fn session_events_survive_a_round_trip() {
        round_trip(SessionEvent::ItemDelta {
            turn_id: "t".into(),
            item_id: "i".into(),
            delta: ItemDelta::Text {
                delta: "chunk".into(),
            },
        });
        round_trip(SessionEvent::TurnFailed {
            turn_id: "t".into(),
            error: TurnError {
                code: TurnErrorCode::MissingCredentials,
                message: "no api key configured".into(),
            },
        });
    }

    #[test]
    fn appending_text_only_applies_to_streaming_items() {
        let mut message = TimelineItem::AssistantMessage {
            id: "i".into(),
            text: "a".into(),
            received_at_ms: None,
        };
        assert!(message.append_text("b"));
        assert_eq!(
            message,
            TimelineItem::AssistantMessage {
                id: "i".into(),
                text: "ab".into(),
                received_at_ms: None,
            }
        );

        let mut todo = TimelineItem::Todo {
            id: "i".into(),
            items: vec![],
        };
        assert!(
            !todo.append_text("b"),
            "a text delta for a todo item is a protocol error, not a no-op"
        );
    }

    #[test]
    fn protocol_identity_is_camel_case_on_the_wire() {
        // The numbers themselves are pinned in `genehub-identity`, which owns
        // them. What this crate owns is the shape they travel in.
        let encoded = serde_json::to_value(ProtocolIdentity {
            web_protocol: WEB_PROTOCOL_VERSION,
        })
        .expect("serialize");
        assert_eq!(encoded, json!({"webProtocol": WEB_PROTOCOL_VERSION}));
        round_trip(ProtocolIdentity {
            web_protocol: WEB_PROTOCOL_VERSION,
        });
    }

    #[test]
    fn device_invites_decode_from_a_registered_call_on_the_machine_subject() {
        let unrestricted = Call::from_arguments("device.invite", serde_json::Value::Null).unwrap();
        assert_eq!(unrestricted.key, "machine");
        assert!(matches!(
            unrestricted.decode().unwrap(),
            registry::NativeAction::DeviceInvite(None)
        ));
        let payload = json!({"grants": ["read", "session"]});
        let restricted = Call::from_arguments("device.invite", payload.clone()).unwrap();
        assert!(matches!(restricted.decode().unwrap(),
            registry::NativeAction::DeviceInvite(Some(requested)) if requested == payload));
    }
}

pub mod service_preview;
pub use service_preview::*;

pub mod provider_control;
pub use provider_control::*;
