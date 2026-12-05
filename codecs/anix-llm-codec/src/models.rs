//! Upstream `/models` endpoint URL construction, request encoding, and response parsing.

use alloc::{borrow::ToOwned, collections::BTreeSet, format, string::String, vec, vec::Vec};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::common::{ANTHROPIC_BROWSER_DIRECT_HEADER, CodecError};
use crate::{Auth, Dialect, EncodedHttpRequest, anthropic::DEFAULT_ANTHROPIC_VERSION};

/// Standardized per-1M-token USD pricing discovered from upstream `/models` responses.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelPricing {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<f64>,
}

impl ModelPricing {
    pub fn is_empty(&self) -> bool {
        self.input.is_none()
            && self.output.is_none()
            && self.cache_read.is_none()
            && self.cache_write.is_none()
    }
}

/// Standardized model descriptor emitted by `anix-provider --list-models`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ListedModel {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_length: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing: Option<ModelPricing>,
}

/// Resolve the upstream `/models` discovery URL for a dialect and configured `base_url`.
pub fn models_endpoint_url(dialect: Dialect, base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    match dialect {
        Dialect::Anthropic => {
            let root = trimmed
                .strip_suffix("/messages")
                .or_else(|| trimmed.strip_suffix("/models"))
                .unwrap_or(trimmed);
            if root.ends_with("/v1") {
                format!("{root}/models")
            } else {
                format!("{root}/v1/models")
            }
        }
        Dialect::OpenAiCompat | Dialect::OpenAiResponses => {
            if trimmed.ends_with("/models") {
                trimmed.to_owned()
            } else {
                let root = trimmed
                    .strip_suffix("/chat/completions")
                    .or_else(|| trimmed.strip_suffix("/responses"))
                    .or_else(|| trimmed.strip_suffix("/messages"))
                    .unwrap_or(trimmed);
                format!("{root}/models")
            }
        }
    }
}

/// Encode an HTTP `GET` request for upstream `/models` discovery.
pub fn encode_models_request(
    dialect: Dialect,
    base_url: Option<&str>,
    auth: Auth<'_>,
    browser_direct: bool,
) -> EncodedHttpRequest {
    let base = base_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| dialect.default_base_url());
    let url = models_endpoint_url(dialect, base);
    let mut headers = vec![("Accept".to_owned(), "application/json".to_owned())];
    if dialect == Dialect::Anthropic {
        headers.push((
            "anthropic-version".to_owned(),
            DEFAULT_ANTHROPIC_VERSION.to_owned(),
        ));
        if browser_direct {
            headers.push((
                ANTHROPIC_BROWSER_DIRECT_HEADER.to_owned(),
                "true".to_owned(),
            ));
        }
    }
    if let Some((k, v)) = auth.into_header() {
        headers.push((k, v));
    }
    EncodedHttpRequest {
        method: "GET".to_owned(),
        url,
        headers,
        body: String::new(),
        has_media: false,
        warnings: Vec::new(),
    }
}

/// Parse standardized [`ListedModel`] entries from an upstream `/models` JSON string.
pub fn decode_models_response(raw: &str) -> Result<Vec<ListedModel>, CodecError> {
    let parsed: Value =
        serde_json::from_str(raw).map_err(|err| CodecError::InvalidJson(format!("{err}")))?;
    Ok(parse_models_response(&parsed))
}

/// Parse standardized [`ListedModel`] entries from OpenAI / Anthropic / OpenRouter / LiteLLM `/models` JSON.
pub fn parse_models_response(raw: &Value) -> Vec<ListedModel> {
    let items = raw
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| raw.get("models").and_then(Value::as_array))
        .or_else(|| raw.as_array());
    let Some(arr) = items else {
        return Vec::new();
    };

    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for item in arr {
        let Some(id) = item
            .get("id")
            .and_then(Value::as_str)
            .or_else(|| item.get("name").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if !seen.insert(id.to_owned()) {
            continue;
        }
        let context_length = item
            .get("context_length")
            .and_then(Value::as_u64)
            .or_else(|| item.get("context_window").and_then(Value::as_u64))
            .or_else(|| {
                item.get("top_provider")
                    .and_then(|tp| tp.get("context_length"))
                    .and_then(Value::as_u64)
            });
        let pricing = parse_model_pricing(item);
        out.push(ListedModel {
            id: id.to_owned(),
            context_length,
            pricing,
        });
    }
    out
}

/// Round a non-negative finite `f64` to the nearest integer without `std`/`libm`.
#[inline]
fn round_non_negative(x: f64) -> f64 {
    if x >= 4_503_599_627_370_496.0 {
        // Above 2^52 every IEEE-754 f64 is already an exact integer.
        x
    } else {
        ((x + 0.5) as u64) as f64
    }
}

fn parse_per_token_to_per_mtok(val: &Value) -> Option<f64> {
    let per_tok = match val {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => s.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    if !per_tok.is_finite() || per_tok < 0.0 {
        return None;
    }
    // Round to 6 decimal places in USD/1M to avoid IEEE float noise like 3.0000000000000004.
    let scaled = per_tok * 1_000_000.0 * 1_000_000.0;
    let per_mtok = round_non_negative(scaled) / 1_000_000.0;
    Some(per_mtok)
}

fn parse_model_pricing(item: &Value) -> Option<ModelPricing> {
    let mut p = ModelPricing::default();
    if let Some(obj) = item.get("pricing").and_then(Value::as_object) {
        p.input = obj
            .get("prompt")
            .or_else(|| obj.get("input"))
            .and_then(parse_per_token_to_per_mtok);
        p.output = obj
            .get("completion")
            .or_else(|| obj.get("output"))
            .and_then(parse_per_token_to_per_mtok);
        p.cache_read = obj
            .get("input_cache_read")
            .or_else(|| obj.get("cache_read"))
            .and_then(parse_per_token_to_per_mtok);
        p.cache_write = obj
            .get("input_cache_write")
            .or_else(|| obj.get("cache_write"))
            .and_then(parse_per_token_to_per_mtok);
    }
    if p.input.is_none() {
        p.input = item
            .get("input_cost_per_token")
            .and_then(parse_per_token_to_per_mtok);
    }
    if p.output.is_none() {
        p.output = item
            .get("output_cost_per_token")
            .and_then(parse_per_token_to_per_mtok);
    }
    if p.cache_read.is_none() {
        p.cache_read = item
            .get("cache_read_input_token_cost")
            .and_then(parse_per_token_to_per_mtok);
    }
    if p.cache_write.is_none() {
        p.cache_write = item
            .get("cache_creation_input_token_cost")
            .and_then(parse_per_token_to_per_mtok);
    }
    if p.is_empty() { None } else { Some(p) }
}
