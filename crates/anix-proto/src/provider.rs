//! Provider Adapter wire schemas: `coprocess` request envelope, `oneshot` mode,
//! and streaming stdout JSONL events (Section 9.2).

use alloc::{collections::BTreeMap, format, string::String, vec::Vec};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::IR_VERSION;
use crate::ir::{HeaderTag, IrHeader, IrMessage, IrMeta, IrStream, ToolDef};

/// Provider execution mode (v1.1 Section 9.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderMode {
    /// Persistent coprocess reusing HTTP/2 connection pools and TLS sessions across turns (default).
    #[default]
    Coprocess,
    /// Legacy v1.0 single-shot invocation (Canonical IR JSONL + EOF per turn).
    Oneshot,
}

impl ProviderMode {
    pub fn parse_str(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "coprocess" => Ok(Self::Coprocess),
            "oneshot" => Ok(Self::Oneshot),
            other => Err(format!("expected `coprocess` or `oneshot`, got `{other}`")),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Coprocess => "coprocess",
            Self::Oneshot => "oneshot",
        }
    }
}

/// Fixed literal `"request"` tag for [`ProviderRequestEnvelope`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RequestTag {
    #[default]
    Request,
}

/// Header section embedded inside a single-line `coprocess` [`ProviderRequestEnvelope`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RequestHeader {
    pub tools: Vec<ToolDef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, Value>,
    pub meta: IrMeta,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl From<&IrHeader> for RequestHeader {
    fn from(h: &IrHeader) -> Self {
        Self {
            tools: h.tools.clone(),
            max_output_tokens: h.max_output_tokens,
            params: h.params.clone(),
            meta: h.meta.clone(),
            extra: h.extra.clone(),
        }
    }
}

/// Single-line JSON request envelope written to a `coprocess` Provider's `stdin` (v1.1 / v1.1.1 §9.2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderRequestEnvelope {
    pub ir_version: u32,
    #[serde(rename = "type")]
    pub record_type: RequestTag,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_sec: Option<u64>,
    pub header: RequestHeader,
    pub messages: Vec<IrMessage>,
}

impl ProviderRequestEnvelope {
    pub fn from_stream(
        stream: &IrStream,
        request_id: impl Into<String>,
        model: impl Into<String>,
        timeout_sec: u64,
    ) -> Self {
        Self {
            ir_version: IR_VERSION,
            record_type: RequestTag::Request,
            request_id: Some(request_id.into()),
            session_id: None,
            model: Some(model.into()),
            timeout_sec: Some(timeout_sec),
            header: RequestHeader::from(&stream.header),
            messages: stream.messages.clone(),
        }
    }

    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        let sid = session_id.into();
        if !sid.trim().is_empty() {
            self.session_id = Some(sid);
        }
        self
    }

    pub fn into_ir_stream(self) -> IrStream {
        IrStream {
            header: IrHeader {
                ir_version: self.ir_version,
                record_type: HeaderTag::Header,
                tools: self.header.tools,
                max_output_tokens: self.header.max_output_tokens,
                params: self.header.params,
                meta: self.header.meta,
                extra: self.header.extra,
            },
            messages: self.messages,
        }
    }
}

/// Zero-copy borrowed header section matching [`RequestHeader`] byte-for-byte on serialization.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct RequestHeaderRef<'a> {
    pub tools: &'a [ToolDef],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub params: &'a BTreeMap<String, Value>,
    pub meta: &'a IrMeta,
    #[serde(flatten)]
    pub extra: &'a BTreeMap<String, Value>,
}

impl<'a> From<&'a IrHeader> for RequestHeaderRef<'a> {
    fn from(h: &'a IrHeader) -> Self {
        Self {
            tools: &h.tools,
            max_output_tokens: h.max_output_tokens,
            params: &h.params,
            meta: &h.meta,
            extra: &h.extra,
        }
    }
}

/// Zero-copy borrowed view of [`ProviderRequestEnvelope`] for memory-constrained and Sans-I/O targets.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct ProviderRequestRef<'a> {
    pub ir_version: u32,
    #[serde(rename = "type")]
    pub record_type: RequestTag,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_sec: Option<u64>,
    pub header: RequestHeaderRef<'a>,
    pub messages: &'a [IrMessage],
}

impl<'a> ProviderRequestRef<'a> {
    pub fn new(
        header: &'a IrHeader,
        messages: &'a [IrMessage],
        request_id: Option<&'a str>,
        session_id: Option<&'a str>,
        model: Option<&'a str>,
        timeout_sec: Option<u64>,
    ) -> Self {
        Self {
            ir_version: IR_VERSION,
            record_type: RequestTag::Request,
            request_id,
            session_id: session_id.filter(|s| !s.trim().is_empty()),
            model,
            timeout_sec,
            header: RequestHeaderRef::from(header),
            messages,
        }
    }
}

/// Standard non-retryable error code when an upstream model rejects image/media inputs (v1.1 §5.5).
pub const ERROR_CODE_UNSUPPORTED_MEDIA: &str = "unsupported_media";

/// Unified 5-field inclusive token usage (plus optional passthrough `cost`) shared across
/// Provider events, WAL, Trace, and `on-exit.d/`
/// (Sections 4.1, 6.1, 6.2, 9.2, 9.3, 9.5; strictly excluded from Canonical IR).
///
/// - `input_tokens` MUST be inclusive of `cached_tokens` and `cache_write_tokens`.
/// - `output_tokens` MUST be inclusive of `reasoning_tokens`.
/// - `cost` is strictly passthrough of provider-reported USD spend (never computed by kernel).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,
}

impl TokenUsage {
    pub fn cached(&self) -> u64 {
        self.cached_tokens.unwrap_or(0)
    }

    pub fn cache_write(&self) -> u64 {
        self.cache_write_tokens.unwrap_or(0)
    }

    pub fn reasoning(&self) -> u64 {
        self.reasoning_tokens.unwrap_or(0)
    }

    /// Accumulate another [`TokenUsage`], treating omitted optional fields as `0` (Section 9.2).
    pub fn add_assign(&mut self, other: &Self) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.cached_tokens = Some(self.cached().saturating_add(other.cached()));
        self.cache_write_tokens = Some(self.cache_write().saturating_add(other.cache_write()));
        self.reasoning_tokens = Some(self.reasoning().saturating_add(other.reasoning()));
        if let Some(c) = other.cost.filter(|v| v.is_finite() && *v >= 0.0) {
            self.cost = Some(self.cost.unwrap_or(0.0) + c);
        }
    }

    /// Return a copy with all 5 token fields explicitly populated (omitted optional fields become `Some(0)`).
    pub fn normalized_5(&self) -> Self {
        Self {
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            cached_tokens: Some(self.cached()),
            cache_write_tokens: Some(self.cache_write()),
            reasoning_tokens: Some(self.reasoning()),
            cost: self.cost,
        }
    }

    pub fn is_zero(&self) -> bool {
        self.input_tokens == 0
            && self.output_tokens == 0
            && self.cached() == 0
            && self.cache_write() == 0
            && self.reasoning() == 0
            && self.cost.is_none()
    }
}

/// Single JSONL event emitted on a Provider adapter's `stdout`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProviderEvent {
    ReasoningDelta {
        text: String,
    },
    TextDelta {
        text: String,
    },
    ToolCall {
        id: String,
        name: String,
        arguments: Value,
    },
    Usage {
        input_tokens: u64,
        output_tokens: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cached_tokens: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_write_tokens: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning_tokens: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cost: Option<f64>,
    },
    /// Provider-opaque state (e.g., encrypted reasoning signature) persisted on the assistant turn.
    Opaque {
        data: Value,
    },
    /// Throttled liveness signal emitted while SSE `data:` frames (e.g., long tool-call arguments)
    /// are actively streaming so `anix-core` refreshes its sliding stream-idle deadline.
    Heartbeat,
    Error {
        code: String,
        message: String,
        #[serde(default)]
        retryable: bool,
    },
    Done {
        finish_reason: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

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
                    stderr_mode: crate::ir::StderrMode::Auto,
                    output_mode: Some(crate::ir::OutputMode::Reply),
                    cwd: "/".into(),
                    turn_budget: Some(4),
                    extra: BTreeMap::new(),
                },
                extra: BTreeMap::new(),
            },
            messages: alloc::vec![IrMessage::system(0, "sys"), IrMessage::user(1, "hi")],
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
}
