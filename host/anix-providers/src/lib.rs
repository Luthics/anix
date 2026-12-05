//! Unified stateless Canonical IR v1 Provider adapter (`anix-provider`, Section 9.2).
//!
//! Thin `ureq` + filesystem CLI driver around [`anix_llm_codec`]. Dispatches to built-in
//! HTTP/SSE protocol dialects using POSIX BusyBox `argv[0]` symlink names (with optional CLI
//! subcommand / `--dialect` / `ANIX_PROVIDER_DIALECT` fallback):
//! - `anix-provider-openai-responses` → OpenAI Responses API (`/v1/responses`)
//! - `anix-provider-openai-compat` → OpenAI-compatible Chat Completions API (`/v1/chat/completions`)
//! - `anix-provider-anthropic` → Anthropic Messages API (`/v1/messages`)

pub mod common;

pub use anix_llm_codec::{Dialect, ListedModel, ModelPricing};

use anix_proto::exit_code::ExitCode;
use anix_proto::ir::IrStream;

use crate::common::{
    ProviderEnv, TranslateError, build_http_agent, emit_event, execute_encoded_with_agent,
    fetch_models_http, prepare_http_request,
};

/// Execute one stateless streaming HTTP request and emit `ProviderEvent` JSONL to `stdout`.
pub fn execute_streaming(
    dialect: Dialect,
    env: &ProviderEnv,
    stream: &IrStream,
) -> Result<ExitCode, TranslateError> {
    let agent = build_http_agent(env.timeout_sec);
    execute_streaming_with_agent(dialect, &agent, env, stream)
}

/// Execute one streaming HTTP request reusing a pooled `ureq::Agent` (coprocess mode).
pub fn execute_streaming_with_agent(
    dialect: Dialect,
    agent: &ureq::Agent,
    env: &ProviderEnv,
    stream: &IrStream,
) -> Result<ExitCode, TranslateError> {
    let encoded = prepare_http_request(dialect, env, stream)?;
    Ok(execute_encoded_with_agent(
        agent,
        dialect,
        env.timeout_sec,
        &encoded,
        emit_event,
    ))
}

/// Fetch and standardize available models from the upstream `/models` endpoint.
pub fn list_models(dialect: Dialect, env: &ProviderEnv) -> Result<Vec<ListedModel>, String> {
    fetch_models_http(dialect, env)
}

/// Parsed CLI invocation outcome for `anix-provider`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Invocation {
    Version(Option<Dialect>),
    Help,
    ListModels(Dialect),
    Run(Dialect),
}

/// Resolve dialect and CLI control flags from `argv` and optional `ANIX_PROVIDER_DIALECT`.
pub fn parse_invocation(args: &[String], env_dialect: Option<&str>) -> Result<Invocation, String> {
    let argv0 = args.first().map(String::as_str).unwrap_or("anix-provider");
    let mut dialect = Dialect::from_name(argv0);
    let mut list_models = false;

    let mut idx = 1;
    while idx < args.len() {
        let arg = args[idx].as_str();
        match arg {
            "--version" | "-V" => return Ok(Invocation::Version(dialect)),
            "--help" | "-h" => return Ok(Invocation::Help),
            "--list-models" => list_models = true,
            "--dialect" => {
                idx += 1;
                let Some(val) = args.get(idx) else {
                    return Err("--dialect requires a value".into());
                };
                dialect = Some(Dialect::from_name(val).ok_or_else(|| {
                    format!(
                        "unknown dialect `{val}` (expected: openai-responses, openai-compat, anthropic)"
                    )
                })?);
            }
            _ if arg.starts_with("--dialect=") => {
                let val = &arg["--dialect=".len()..];
                dialect = Some(Dialect::from_name(val).ok_or_else(|| {
                    format!(
                        "unknown dialect `{val}` (expected: openai-responses, openai-compat, anthropic)"
                    )
                })?);
            }
            other if dialect.is_none() => {
                dialect = Some(Dialect::from_name(other).ok_or_else(|| {
                    format!(
                        "unknown dialect or argument `{other}` (expected: openai-responses, openai-compat, anthropic)"
                    )
                })?);
            }
            other => {
                return Err(format!("unexpected argument `{other}`"));
            }
        }
        idx += 1;
    }

    if dialect.is_none()
        && let Some(raw) = env_dialect.filter(|s| !s.trim().is_empty())
    {
        dialect = Some(Dialect::from_name(raw.trim()).ok_or_else(|| {
            format!(
                "unknown ANIX_PROVIDER_DIALECT `{raw}` (expected: openai-responses, openai-compat, anthropic)"
            )
        })?);
    }

    match dialect {
        Some(d) if list_models => Ok(Invocation::ListModels(d)),
        Some(d) => Ok(Invocation::Run(d)),
        None => Err(
            "no provider dialect selected: invoke via symlink `anix-provider-<dialect>`, pass `<dialect>` / `--dialect <dialect>`, or set ANIX_PROVIDER_DIALECT"
                .into(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|x| (*x).to_owned()).collect()
    }

    #[test]
    fn resolves_dialect_from_argv0_symlink_and_version() {
        assert_eq!(
            parse_invocation(
                &s(&["/home/u/.local/libexec/anix/anix-provider-openai-responses"]),
                None
            ),
            Ok(Invocation::Run(Dialect::OpenAiResponses))
        );
        assert_eq!(
            parse_invocation(&s(&["anix-provider-openai-compat"]), None),
            Ok(Invocation::Run(Dialect::OpenAiCompat))
        );
        assert_eq!(
            parse_invocation(&s(&["anix-provider-anthropic", "--version"]), None),
            Ok(Invocation::Version(Some(Dialect::Anthropic)))
        );
    }

    #[test]
    fn resolves_dialect_from_subcommand_flag_and_env() {
        assert_eq!(
            parse_invocation(&s(&["anix-provider", "--version"]), None),
            Ok(Invocation::Version(None))
        );
        assert_eq!(
            parse_invocation(&s(&["anix-provider", "openai-compat"]), None),
            Ok(Invocation::Run(Dialect::OpenAiCompat))
        );
        assert_eq!(
            parse_invocation(&s(&["anix-provider", "--dialect=anthropic"]), None),
            Ok(Invocation::Run(Dialect::Anthropic))
        );
        assert_eq!(
            parse_invocation(&s(&["anix-provider"]), Some("openai-responses")),
            Ok(Invocation::Run(Dialect::OpenAiResponses))
        );
        assert!(parse_invocation(&s(&["anix-provider"]), None).is_err());
    }
}
