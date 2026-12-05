//! Round-trip and wire-compatibility tests for [`anix_proto`].

use std::collections::BTreeMap;

use anix_proto::IR_VERSION;
use anix_proto::ctl::{CtlFrame, MAX_CTL_FRAME_BYTES, PlanStep, PlanStepStatus, SubagentStatus};
use anix_proto::ir::{
    HeaderTag, IrHeader, IrMessage, IrMeta, IrStream, MediaAttachment, OutputMode, StderrMode,
    ToolCall,
};
use anix_proto::maildir::{
    MAX_EXTRA_HEADER_VAL_BYTES, MAX_EXTRA_HEADERS, MaildirEnvelope, MaildirHeaders,
    format_x_header_name, normalize_x_header_key,
};
use anix_proto::provider::{
    ProviderEvent, ProviderRequestEnvelope, ProviderRequestRef, TokenUsage,
};
use anix_proto::wal::{WalConfigSnapshot, WalEvent};
use serde_json::Value;

#[test]
fn ctl_frames_round_trip() {
    let frames = [
        CtlFrame::Media {
            mime: "image/png".into(),
            path: "/tmp/aview_123.png".into(),
            source: Some("screenshot.png".into()),
        },
        CtlFrame::Compact,
        CtlFrame::Fold {
            from_turn: 3,
            summary: Some("dead end".into()),
        },
        CtlFrame::Fold {
            from_turn: 4,
            summary: None,
        },
        CtlFrame::Hold {
            id: "j_1234abcd".into(),
            deadline_sec: 600,
            label: Some("cargo build".into()),
        },
        CtlFrame::Release {
            id: "j_1234abcd".into(),
        },
        CtlFrame::Plan {
            steps: vec![
                PlanStep {
                    title: "Inspect code".into(),
                    status: PlanStepStatus::Done,
                },
                PlanStep {
                    title: "Apply fix".into(),
                    status: PlanStepStatus::InProgress,
                },
            ],
        },
        CtlFrame::Plan { steps: Vec::new() },
        CtlFrame::Subagent {
            id: "sub-1a2b".into(),
            status: SubagentStatus::Started,
            pid: Some(4242),
            agent: Some("default.agent".into()),
            model: Some("ds/deepseek-v4.1".into()),
            task: Some("check system time".into()),
            is_async: false,
            exit_code: None,
        },
        CtlFrame::Subagent {
            id: "sub-1a2b".into(),
            status: SubagentStatus::Finished,
            pid: Some(4242),
            agent: None,
            model: None,
            task: None,
            is_async: false,
            exit_code: Some(0),
        },
    ];

    for frame in frames {
        let line = serde_json::to_string(&frame).expect("serialize ctl frame");
        assert!(line.len() <= MAX_CTL_FRAME_BYTES);
        if matches!(frame, CtlFrame::Fold { summary: None, .. }) {
            assert_eq!(line, "{\"op\":\"fold\",\"from_turn\":4}");
        }
        let parsed: CtlFrame = serde_json::from_str(&line).expect("deserialize ctl frame");
        assert_eq!(parsed, frame);
    }
}

#[test]
fn ir_jsonl_header_and_messages_round_trip() {
    let stream = IrStream {
        header: IrHeader {
            ir_version: IR_VERSION,
            record_type: HeaderTag::Header,
            tools: vec![IrStream::shell_tool_def("shell")],
            max_output_tokens: Some(16384),
            params: BTreeMap::from([("reasoning_effort".into(), Value::String("high".into()))]),
            meta: IrMeta {
                output_mode: Some(OutputMode::Reply),
                stderr_mode: StderrMode::Auto,
                cwd: "/tmp".into(),
                turn_budget: Some(20),
                extra: BTreeMap::new(),
            },
            extra: BTreeMap::new(),
        },
        messages: vec![
            IrMessage::system(0, "sys"),
            IrMessage::user(1, "hello"),
            IrMessage::Assistant {
                turn_id: 2,
                text: None,
                reasoning: None,
                tool_calls: vec![ToolCall {
                    id: "call_1".into(),
                    name: "shell".into(),
                    arguments: serde_json::json!({"cmd": "ls"}),
                }],
                provider_opaque: None,
                extra: BTreeMap::new(),
            },
            IrMessage::Tool {
                turn_id: 3,
                tool_call_id: "call_1".into(),
                is_error: false,
                text: "[t3] exit=0\n".into(),
                media: vec![MediaAttachment {
                    mime: "image/png".into(),
                    path: "/tmp/aview_1.png".into(),
                }],
                extra: BTreeMap::new(),
            },
        ],
    };

    stream.validate_invariants().expect("valid invariants");
    let jsonl = stream.to_jsonl().expect("serialize ir");
    let parsed = IrStream::from_jsonl(&jsonl).expect("parse ir");
    assert_eq!(parsed, stream);
}

#[test]
fn plain_text_maildir_parses_with_filename_fallback_id() {
    let env = MaildirEnvelope::parse("Check deploy status\nline 2", "001-check.msg");
    assert_eq!(env.message_id(), "001-check.msg");
    assert_eq!(env.headers.reply_to, None);
    assert_eq!(env.body, "Check deploy status\nline 2");
}

#[test]
fn framed_maildir_envelope_round_trips_all_headers() {
    let orig = MaildirEnvelope {
        headers: MaildirHeaders {
            message_id: Some("msg-123".into()),
            reply_to: Some("/tmp/anix-reply-1".into()),
            in_reply_to: Some("hold-9".into()),
            from: Some("msh".into()),
            control: Some("compact".into()),
            exit_code: Some(0),
            media: vec![MediaAttachment {
                mime: "image/png".into(),
                path: "/tmp/shot 1.png".into(),
            }],
            extra: BTreeMap::from([
                ("hop-limit".into(), "4".into()),
                ("to".into(), "cap://coder".into()),
            ]),
        },
        body: "Job done.\n\nDetails here.".into(),
    };
    let encoded = orig.format();
    assert!(encoded.contains("Anix-X-Hop-Limit: 4\n"));
    assert!(encoded.contains("Anix-X-To: cap://coder\n"));
    let decoded = MaildirEnvelope::parse(&encoded, "fallback");
    assert_eq!(decoded, orig);

    // JSON round-trip preserves `extra` cleanly and omits it when empty.
    let json = serde_json::to_string(&orig).expect("serialize envelope");
    let from_json: MaildirEnvelope = serde_json::from_str(&json).expect("deserialize envelope");
    assert_eq!(from_json, orig);

    let plain = MaildirEnvelope {
        headers: MaildirHeaders {
            message_id: Some("m1".into()),
            ..Default::default()
        },
        body: "hi".into(),
    };
    let plain_json = serde_json::to_string(&plain).expect("serialize plain envelope");
    assert!(!plain_json.contains("\"extra\""));
}

#[test]
fn maildir_x_headers_only_parse_round_trip_and_enforce_bounds() {
    // Envelope starting with `Anix-X-*` (no standard Anix-* headers before it) is still framed.
    let raw = concat!(
        "Anix-X-To: cap://researcher\n",
        "anix-x-to: cap://coder\n",
        "ANIX-X-Hop-Limit: 3\n",
        "Anix-Unknown-Header: ignored\n",
        "X-Random: also-ignored\n",
        "Anix-X--BadKey: rejected\n",
        "\n",
        "run task\n"
    );
    let parsed = MaildirEnvelope::parse(raw, "001.msg");
    assert_eq!(parsed.message_id(), "001.msg");
    assert_eq!(parsed.body, "run task\n");
    assert_eq!(parsed.headers.extra.len(), 2);
    assert_eq!(
        parsed.headers.extra.get("to").map(String::as_str),
        Some("cap://coder")
    );
    assert_eq!(
        parsed.headers.extra.get("hop-limit").map(String::as_str),
        Some("3")
    );

    // Key normalization & wire formatting helpers.
    assert_eq!(normalize_x_header_key("Anix-X-To").as_deref(), Some("to"));
    assert_eq!(
        normalize_x_header_key("Hop-Limit").as_deref(),
        Some("hop-limit")
    );
    assert_eq!(
        format_x_header_name("hop-limit").as_deref(),
        Some("Anix-X-Hop-Limit")
    );
    assert_eq!(normalize_x_header_key(""), None);
    assert_eq!(normalize_x_header_key("anix-x-"), None);
    assert_eq!(normalize_x_header_key("-bad"), None);
    assert_eq!(normalize_x_header_key("bad:key"), None);
    assert_eq!(normalize_x_header_key("bad key"), None);

    // Safety bounds: oversized values and headers beyond MAX_EXTRA_HEADERS are safely ignored.
    let mut bounded_raw = String::new();
    for i in 0..(MAX_EXTRA_HEADERS + 5) {
        bounded_raw.push_str(&format!("Anix-X-K{i}: v{i}\n"));
    }
    let big_val = "x".repeat(MAX_EXTRA_HEADER_VAL_BYTES + 1);
    bounded_raw.push_str(&format!("Anix-X-TooBig: {big_val}\n\nbody"));
    let bounded = MaildirEnvelope::parse(&bounded_raw, "b.msg");
    assert_eq!(bounded.headers.extra.len(), MAX_EXTRA_HEADERS);
    assert!(!bounded.headers.extra.contains_key("toobig"));
    assert_eq!(bounded.body, "body");
}

#[test]
fn control_only_header_without_body_parses_cleanly() {
    let env = MaildirEnvelope::parse("Anix-Control: compact\n", "ctl-1.msg");
    assert_eq!(env.message_id(), "ctl-1.msg");
    assert_eq!(env.headers.control.as_deref(), Some("compact"));
    assert!(env.body.is_empty());
}

#[test]
fn provider_events_round_trip() {
    let hb = ProviderEvent::Heartbeat;
    let hb_s = serde_json::to_string(&hb).expect("serialize heartbeat");
    assert_eq!(hb_s, r#"{"type":"heartbeat"}"#);
    let hb_parsed: ProviderEvent = serde_json::from_str(&hb_s).expect("deserialize heartbeat");
    assert_eq!(hb_parsed, hb);

    let evt = ProviderEvent::Usage {
        input_tokens: 4200,
        output_tokens: 380,
        cached_tokens: Some(3600),
        cache_write_tokens: Some(400),
        reasoning_tokens: Some(200),
        cost: Some(0.0142),
    };
    let s = serde_json::to_string(&evt).expect("serialize provider event");
    let parsed: ProviderEvent = serde_json::from_str(&s).expect("deserialize provider event");
    assert_eq!(parsed, evt);

    let mut acc = TokenUsage::default();
    acc.add_assign(&TokenUsage {
        input_tokens: 100,
        output_tokens: 20,
        cached_tokens: None,
        cache_write_tokens: None,
        reasoning_tokens: None,
        cost: Some(0.001),
    });
    acc.add_assign(&TokenUsage {
        input_tokens: 50,
        output_tokens: 10,
        cached_tokens: None,
        cache_write_tokens: None,
        reasoning_tokens: None,
        cost: Some(0.002),
    });
    assert!((acc.cost.unwrap() - 0.003).abs() < 1e-9);
}

#[test]
fn provider_request_ref_matches_owned_envelope_wire_json() {
    let stream = IrStream {
        header: IrHeader {
            ir_version: IR_VERSION,
            record_type: HeaderTag::Header,
            tools: Vec::new(),
            max_output_tokens: Some(512),
            params: BTreeMap::new(),
            meta: IrMeta {
                stderr_mode: StderrMode::Auto,
                output_mode: Some(OutputMode::Reply),
                cwd: "/".into(),
                turn_budget: Some(4),
                extra: BTreeMap::new(),
            },
            extra: BTreeMap::new(),
        },
        messages: vec![IrMessage::system(0, "sys"), IrMessage::user(1, "hi")],
    };
    let owned = ProviderRequestEnvelope::from_stream(&stream, "req-1", "gpt-5", 80)
        .with_session_id("sid-1");
    let borrowed = ProviderRequestRef::new(
        &stream.header,
        &stream.messages,
        Some("req-1"),
        Some("sid-1"),
        Some("gpt-5"),
        Some(80),
    );
    assert_eq!(
        serde_json::to_string(&owned).unwrap(),
        serde_json::to_string(&borrowed).unwrap()
    );
}

#[test]
fn wal_events_round_trip() {
    let init = WalEvent::SessionInit {
        id: Some(1),
        ir_version: IR_VERSION,
        ts: "2026-11-27T00:00:00Z".into(),
        session_id: Some("550e8400-e29b-41d4-a716-446655440000".into()),
        config: WalConfigSnapshot {
            output: Some(OutputMode::Reply),
            shell: Some("msh".into()),
            tool_name: Some("shell".into()),
            stderr: Some(StderrMode::Auto),
        },
    };
    let raw = serde_json::to_string(&init).expect("serialize wal init");
    let parsed: WalEvent = serde_json::from_str(&raw).expect("deserialize wal init");
    assert_eq!(parsed, init);
    assert_eq!(parsed.id(), Some(1));
    assert_eq!(parsed.parent_id(), None);

    let base = WalEvent::BranchBase {
        id: Some(1),
        ir_version: IR_VERSION,
        base: "/tmp/parent.jsonl#4".into(),
        ts: "2026-11-27T00:01:00Z".into(),
        session_id: Some("sid-fork".into()),
        config: WalConfigSnapshot::default(),
    };
    let base_raw = serde_json::to_string(&base).expect("serialize branch_base");
    let parsed_base: WalEvent = serde_json::from_str(&base_raw).expect("deserialize branch_base");
    assert_eq!(parsed_base, base);

    // Legacy pre-v0.4 WAL with `approval`/`vision` and without `id` must still deserialize cleanly.
    let legacy = r#"{"ir_version":1,"type":"session_init","ts":"2026-11-24T12:00:00Z","config":{"stderr":"auto","approval":"ask","vision":true}}"#;
    let parsed_legacy: WalEvent = serde_json::from_str(legacy).expect("deserialize legacy");
    assert!(matches!(
        parsed_legacy,
        WalEvent::SessionInit {
            id: None,
            session_id: None,
            ..
        }
    ));
}
