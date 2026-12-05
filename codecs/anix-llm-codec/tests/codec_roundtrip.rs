//! Golden roundtrip and incremental streaming tests for `anix-llm-codec`.

use std::collections::BTreeMap;

use anix_llm_codec::{
    ANTHROPIC_BROWSER_DIRECT_HEADER, Auth, CodecError, Dialect, EncodeOptions, ResolvedMedia,
    ResponseKind, StreamDecoder, classify_http_error, decode_models_response, encode_ir_stream,
    encode_models_request, encode_request, required_media, sanitize_error_text,
};
use anix_proto::IR_VERSION;
use anix_proto::ir::{
    HeaderTag, IrHeader, IrMessage, IrMeta, IrStream, MediaAttachment, StderrMode, ToolCall,
    ToolDef,
};
use anix_proto::provider::{ERROR_CODE_UNSUPPORTED_MEDIA, ProviderEvent, ProviderRequestRef};
use serde_json::{Value, json};

fn base_header(tools: Vec<ToolDef>) -> IrHeader {
    IrHeader {
        ir_version: IR_VERSION,
        record_type: HeaderTag::Header,
        tools,
        max_output_tokens: None,
        params: BTreeMap::new(),
        meta: IrMeta {
            output_mode: None,
            stderr_mode: StderrMode::Auto,
            cwd: "/tmp".into(),
            turn_budget: None,
            extra: BTreeMap::new(),
        },
        extra: BTreeMap::new(),
    }
}

fn decode_chunked(
    dialect: Dialect,
    headers: &[(&str, &str)],
    raw: &[u8],
    chunk_size: usize,
) -> (Vec<ProviderEvent>, bool) {
    let mut dec = StreamDecoder::new(dialect);
    dec.on_response_headers(headers);
    let mut out = Vec::new();
    for chunk in raw.chunks(chunk_size.max(1)) {
        dec.feed(chunk, &mut out);
    }
    dec.finish(&mut out);
    (out, dec.had_error())
}

#[test]
fn dialect_parsing_handles_paths_exe_and_symlinks() {
    assert_eq!(
        Dialect::from_name("/usr/local/libexec/anix/anix-provider-openai-responses"),
        Some(Dialect::OpenAiResponses)
    );
    assert_eq!(
        Dialect::from_name(r"C:\anix\anix-provider-openai-compat.exe"),
        Some(Dialect::OpenAiCompat)
    );
    assert_eq!(
        Dialect::from_name("anix-provider-anthropic"),
        Some(Dialect::Anthropic)
    );
    assert_eq!(Dialect::from_name("anthropic"), Some(Dialect::Anthropic));
    assert_eq!(Dialect::from_name("unknown"), None);
}

#[test]
fn encodes_openai_responses_with_turn_state_and_session_affinity() {
    let mut header = base_header(vec![IrStream::shell_tool_def("shell")]);
    header.max_output_tokens = Some(4096);
    header
        .params
        .insert("reasoning_effort".into(), json!("off"));
    header
        .params
        .insert("instructions".into(), json!("DYNAMIC_TAIL"));

    let messages = vec![
        IrMessage::system(0, "FROZEN_SYS"),
        IrMessage::user(1, "hi"),
        IrMessage::Assistant {
            turn_id: 2,
            text: Some("ok".into()),
            reasoning: None,
            tool_calls: vec![],
            provider_opaque: Some(json!({
                "responses_turn_state": "turn-tok-99",
                "responses_reasoning_items": [{"type": "reasoning", "encrypted_content": "enc1"}]
            })),
            extra: BTreeMap::new(),
        },
        IrMessage::system(3, "<runtime_update>ok</runtime_update>"),
    ];

    let view = ProviderRequestRef::new(
        &header,
        &messages,
        Some("req-1"),
        Some("sid-123"),
        Some("gpt-5"),
        Some(60),
    );
    let opts = EncodeOptions {
        base_url: Some("https://api.example.com/v1/"),
        api_key: Some("sk-test"),
        ..Default::default()
    };

    let req = encode_request(
        Dialect::OpenAiResponses,
        &view,
        &opts,
        &ResolvedMedia::new(),
    )
    .expect("encode responses");
    assert_eq!(req.method, "POST");
    assert_eq!(req.url, "https://api.example.com/v1/responses");
    assert!(
        req.headers
            .contains(&("Authorization".into(), "Bearer sk-test".into()))
    );
    assert!(
        req.headers
            .contains(&("x-session-id".into(), "sid-123".into()))
    );
    assert!(
        req.headers
            .contains(&("x-codex-turn-state".into(), "turn-tok-99".into()))
    );

    let body: Value = serde_json::from_str(&req.body).expect("json body");
    assert_eq!(body["model"], "gpt-5");
    assert_eq!(body["prompt_cache_key"], "sid-123");
    assert_eq!(body["reasoning"], json!({"effort": "none"}));
    assert_eq!(body["instructions"], "DYNAMIC_TAIL");
    assert_eq!(body["input"][0]["role"], "developer");
    assert_eq!(body["input"][2]["encrypted_content"], "enc1");
    assert_eq!(body["input"][4]["role"], "user");
}

#[test]
fn encodes_anthropic_browser_direct_cors_and_two_step_media() {
    let mut header = base_header(vec![IrStream::shell_tool_def("shell")]);
    header.max_output_tokens = Some(4096);
    header
        .params
        .insert("reasoning_effort".into(), json!("low"));
    header.params.insert(
        "anthropic_beta".into(),
        json!(["prompt-caching-2024-07-31"]),
    );

    let stream = IrStream {
        header,
        messages: vec![
            IrMessage::system(0, "SYS"),
            IrMessage::User {
                turn_id: 1,
                text: "look".into(),
                media: vec![
                    MediaAttachment {
                        mime: "image/png".into(),
                        path: "/virtual/a.png".into(),
                    },
                    MediaAttachment {
                        mime: "image/png".into(),
                        path: "data:image/png;base64,iVBORw==".into(),
                    },
                ],
                extra: BTreeMap::new(),
            },
        ],
    };

    let needed: Vec<&str> = required_media(&stream.messages)
        .map(|m| m.path.as_str())
        .collect();
    assert_eq!(
        needed,
        vec!["/virtual/a.png", "data:image/png;base64,iVBORw=="]
    );

    // Missing non-inline media returns MediaNotFound.
    let err = encode_ir_stream(
        Dialect::Anthropic,
        &stream,
        &EncodeOptions {
            model: Some("claude-sonnet-4-5"),
            ..Default::default()
        },
        &ResolvedMedia::new(),
    )
    .unwrap_err();
    assert_eq!(
        err,
        CodecError::MediaNotFound {
            path: "/virtual/a.png".into()
        }
    );

    let mut resolved = ResolvedMedia::new();
    resolved.insert_bytes("/virtual/a.png", b"\x89PNG\r\n\x1a\n".to_vec());

    let req = encode_ir_stream(
        Dialect::Anthropic,
        &stream,
        &EncodeOptions {
            api_key: Some("sk-ant-1"),
            model: Some("claude-sonnet-4-5"),
            browser_direct: true,
            ..Default::default()
        },
        &resolved,
    )
    .expect("encode anthropic");

    assert_eq!(req.url, "https://api.anthropic.com/v1/messages");
    assert!(req.has_media);
    assert!(
        req.headers
            .contains(&("x-api-key".into(), "sk-ant-1".into()))
    );
    assert!(
        req.headers
            .contains(&(ANTHROPIC_BROWSER_DIRECT_HEADER.into(), "true".into()))
    );
    assert!(
        req.headers
            .contains(&("anthropic-beta".into(), "prompt-caching-2024-07-31".into()))
    );

    let body: Value = serde_json::from_str(&req.body).expect("json");
    assert_eq!(
        body["messages"][0]["content"][1]["source"]["data"],
        "iVBORw0KGgo="
    );
    assert_eq!(
        body["messages"][0]["content"][2]["source"]["data"],
        "iVBORw=="
    );
}

#[test]
fn streams_sse_identically_under_1_byte_and_multibyte_utf8_splits() {
    // Includes multi-byte UTF-8 Chinese + emoji + CRLF line endings.
    let compat_sse = concat!(
        ": ping\r\n\r\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"思考🧠\"}}]}\r\n\r\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"你好，世界！\"}}]}\r\n\r\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"shell\",\"arguments\":\"{\\\"cmd\\\":\\\"echo 嗨\\\"}\"}}]}}]}\r\n\r\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":30,\"completion_tokens\":10,\"cost\":0.001}}\r\n\r\n",
        "data: [DONE]\r\n\r\n"
    );

    let (events_1b, err_1b) = decode_chunked(
        Dialect::OpenAiCompat,
        &[("Content-Type", "text/event-stream")],
        compat_sse.as_bytes(),
        1,
    );
    let (events_full, err_full) = decode_chunked(
        Dialect::OpenAiCompat,
        &[("Content-Type", "text/event-stream")],
        compat_sse.as_bytes(),
        compat_sse.len(),
    );
    assert!(!err_1b);
    assert!(!err_full);
    assert_eq!(events_1b, events_full);
    assert_eq!(
        events_1b,
        vec![
            ProviderEvent::ReasoningDelta {
                text: "思考🧠".into()
            },
            ProviderEvent::TextDelta {
                text: "你好，世界！".into()
            },
            ProviderEvent::ToolCall {
                id: "call_1".into(),
                name: "shell".into(),
                arguments: json!({"cmd": "echo 嗨"}),
            },
            ProviderEvent::Usage {
                input_tokens: 30,
                output_tokens: 10,
                cached_tokens: None,
                cache_write_tokens: None,
                reasoning_tokens: None,
                cost: Some(0.001),
            },
            ProviderEvent::Opaque {
                data: json!({"openai_compat": {"reasoning_field": "reasoning_content"}}),
            },
            ProviderEvent::Done {
                finish_reason: "tool_calls".into()
            },
        ]
    );
}

#[test]
fn responses_decoder_captures_turn_state_header_under_tiny_chunks() {
    let sse = concat!(
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Hi 🚀\"}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"output\":[],\"usage\":{\"input_tokens\":12,\"output_tokens\":3}}}\n\n"
    );
    let (events, had_err) = decode_chunked(
        Dialect::OpenAiResponses,
        &[
            ("content-type", "text/event-stream"),
            ("X-Codex-Turn-State", "tok-abc"),
        ],
        sse.as_bytes(),
        3,
    );
    assert!(!had_err);
    assert!(events.contains(&ProviderEvent::TextDelta {
        text: "Hi 🚀".into()
    }));
    assert!(events.contains(&ProviderEvent::Opaque {
        data: json!({"responses_turn_state": "tok-abc"}),
    }));
    assert_eq!(
        events.last(),
        Some(&ProviderEvent::Done {
            finish_reason: "stop".into()
        })
    );
}

#[test]
fn anthropic_decoder_handles_sse_and_non_streaming_json_fallback() {
    let json_body = r#"{
        "content": [
            {"type": "thinking", "thinking": "plan", "signature": "sig_1"},
            {"type": "text", "text": "done"},
            {"type": "tool_use", "id": "toolu_1", "name": "shell", "input": {"cmd": "ls"}}
        ],
        "stop_reason": "tool_use",
        "usage": {
            "input_tokens": 100,
            "cache_read_input_tokens": 500,
            "cache_creation_input_tokens": 50,
            "output_tokens": 25
        }
    }"#;

    let mut dec = StreamDecoder::new(Dialect::Anthropic);
    assert_eq!(
        dec.on_response_headers(&[("Content-Type", "application/json; charset=utf-8")]),
        ResponseKind::Json
    );
    let mut events = Vec::new();
    for chunk in json_body.as_bytes().chunks(7) {
        dec.feed(chunk, &mut events);
    }
    dec.finish(&mut events);
    assert!(!dec.had_error());
    assert!(events.contains(&ProviderEvent::Usage {
        input_tokens: 650,
        output_tokens: 25,
        cached_tokens: Some(500),
        cache_write_tokens: Some(50),
        reasoning_tokens: None,
        cost: None,
    }));
    assert!(events.contains(&ProviderEvent::ToolCall {
        id: "toolu_1".into(),
        name: "shell".into(),
        arguments: json!({"cmd": "ls"}),
    }));
    assert_eq!(
        events.last(),
        Some(&ProviderEvent::Done {
            finish_reason: "tool_calls".into()
        })
    );
}

#[test]
fn classifies_http_errors_and_parses_models_discovery() {
    assert!(matches!(
        classify_http_error(429, "slow", false),
        ProviderEvent::Error { code, retryable: true, .. } if code == "rate_limit"
    ));
    assert!(matches!(
        classify_http_error(529, "busy", false),
        ProviderEvent::Error { code, retryable: true, .. } if code == "server_error"
    ));
    assert!(matches!(
        classify_http_error(400, "model does not support image inputs", true),
        ProviderEvent::Error { code, retryable: false, .. } if code == ERROR_CODE_UNSUPPORTED_MEDIA
    ));
    assert!(matches!(
        classify_http_error(401, "invalid key", false),
        ProviderEvent::Error { code, retryable: false, .. } if code == "auth_error"
    ));
    assert!(matches!(
        classify_http_error(402, "insufficient credits", false),
        ProviderEvent::Error { code, retryable: false, .. } if code == "payment_required"
    ));
    assert!(matches!(
        classify_http_error(404, "model not found", false),
        ProviderEvent::Error { code, retryable: false, .. } if code == "not_found"
    ));
    assert!(matches!(
        classify_http_error(400, "model does not support image inputs", false),
        ProviderEvent::Error { code, retryable: false, .. } if code == "client_error"
    ));

    let req = encode_models_request(
        Dialect::Anthropic,
        Some("https://api.anthropic.com"),
        Auth::XApiKey("sk-ant"),
        true,
    );
    assert_eq!(req.method, "GET");
    assert_eq!(req.url, "https://api.anthropic.com/v1/models");
    assert!(
        req.headers
            .contains(&(ANTHROPIC_BROWSER_DIRECT_HEADER.into(), "true".into()))
    );

    let models = decode_models_response(
        r#"{"data":[{"id":"claude-sonnet-4-5","context_length":200000,"pricing":{"prompt":"0.000003","completion":"0.000015","input_cache_read":"0.0000003","input_cache_write":"0.00000375"}}]}"#,
    )
    .expect("decode models");
    assert_eq!(models.len(), 1);
    let pr = models[0].pricing.as_ref().expect("pricing");
    assert_eq!(pr.input, Some(3.0));
    assert_eq!(pr.output, Some(15.0));
    assert_eq!(pr.cache_read, Some(0.3));
    assert_eq!(pr.cache_write, Some(3.75));

    assert_eq!(
        sanitize_error_text("err sk-123 ?key=abc tail", "sk-123"),
        "err [REDACTED] ?key=[REDACTED] tail"
    );
}

#[test]
fn openai_compat_replays_opaque_and_flushes_tool_media_after_batch() {
    let mut resolved = ResolvedMedia::new();
    resolved.insert_bytes("/img.png", b"\x89PNG\r\n\x1a\n".to_vec());

    let stream = IrStream {
        header: base_header(vec![IrStream::shell_tool_def("shell")]),
        messages: vec![
            IrMessage::user(1, "inspect"),
            IrMessage::Assistant {
                turn_id: 2,
                text: None,
                reasoning: Some("plan".into()),
                tool_calls: vec![
                    ToolCall {
                        id: "call_1".into(),
                        name: "msh".into(),
                        arguments: json!({"cmd": "aview a.png"}),
                    },
                    ToolCall {
                        id: "call_2".into(),
                        name: "msh".into(),
                        arguments: json!({"cmd": "ls"}),
                    },
                ],
                provider_opaque: Some(json!({
                    "openai_compat": {
                        "reasoning_field": "reasoning_content",
                        "tool_call_extra_content": {
                            "call_1": { "google": { "thought_signature": "sig" } }
                        }
                    }
                })),
                extra: BTreeMap::new(),
            },
            IrMessage::Tool {
                turn_id: 3,
                tool_call_id: "call_1".into(),
                is_error: false,
                text: "ok".into(),
                media: vec![MediaAttachment {
                    mime: "image/png".into(),
                    path: "/img.png".into(),
                }],
                extra: BTreeMap::new(),
            },
            IrMessage::Tool {
                turn_id: 4,
                tool_call_id: "call_2".into(),
                is_error: false,
                text: "ok2".into(),
                media: vec![],
                extra: BTreeMap::new(),
            },
        ],
    };

    let req = encode_ir_stream(
        Dialect::OpenAiCompat,
        &stream,
        &EncodeOptions {
            model: Some("deepseek"),
            ..Default::default()
        },
        &resolved,
    )
    .expect("encode compat");
    let body: Value = serde_json::from_str(&req.body).expect("json");
    let msgs = body["messages"].as_array().expect("messages");
    assert_eq!(msgs.len(), 5);
    assert_eq!(msgs[1]["reasoning_content"], "plan");
    assert_eq!(
        msgs[1]["tool_calls"][0]["extra_content"],
        json!({"google": {"thought_signature": "sig"}})
    );
    assert_eq!(msgs[4]["role"], "user");
}
