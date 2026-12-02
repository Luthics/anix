//! Provider model discovery (`anix models [--json] [--offline] [--provider <NAME>]`).
//!
//! Keeps HTTP & auth protocol details strictly inside `anix-provider-*` binaries while giving
//! Layer 3 clients (e.g. `anix-agent`) a clean, key-free JSON interface (`schema = 1`) that
//! merges live `/models` results with any statically declared `[providers.<name>].models`.

use std::collections::{BTreeMap, HashMap};
use std::env;
use std::path::Path;
use std::process::{Command, Stdio};

use anix_proto::exit_code::ExitCode;
use serde::{Deserialize, Serialize};

use crate::config::{
    AgentPaths, ApiKeySource, ProviderConfig, default_providers, load_config_file, merge_providers,
};
use crate::strict_modes;

/// Wire schema version for `anix models --json`.
pub const MODELS_SCHEMA_VERSION: u32 = 1;
const DEFAULT_DISCOVERY_TIMEOUT_SEC: u64 = 15;

/// Standardized per-1M-token USD pricing surfaced from upstream `/models` responses.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DiscoveredPricing {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<f64>,
}

/// Single discovered model entry for a provider.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiscoveredModel {
    pub id: String,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_length: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing: Option<DiscoveredPricing>,
}

/// Per-provider discovery report (never contains API keys or secret credentials).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderModelsReport {
    pub id: String,
    pub bin: String,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub models: Vec<DiscoveredModel>,
}

/// Top-level JSON output contract for `anix models --json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelsCatalogOutput {
    pub schema: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    pub providers: Vec<ProviderModelsReport>,
}

#[derive(Debug, Deserialize)]
struct ProviderListResponse {
    #[serde(default)]
    models: Vec<RawListedModel>,
}

#[derive(Debug, Deserialize)]
struct RawListedModel {
    id: String,
    #[serde(default)]
    context_length: Option<u64>,
    #[serde(default)]
    pricing: Option<DiscoveredPricing>,
}

pub fn run(
    json_out: bool,
    provider_filter: Option<&str>,
    offline: bool,
    timeout_sec: Option<u64>,
    config_override: Option<&Path>,
) -> ExitCode {
    let cwd = match env::current_dir() {
        Ok(c) => c,
        Err(err) => {
            eprintln!("anix models: cannot determine cwd: {err}");
            return ExitCode::RuntimeError;
        }
    };
    let paths = match AgentPaths::discover(&cwd) {
        Ok(p) => p,
        Err(err) => {
            eprintln!("anix models: {err}");
            return ExitCode::UsageError;
        }
    };
    let (config_file, must_exist) = paths.resolve_config_file(config_override);
    let file_cfg = match load_config_file(&config_file, must_exist) {
        Ok(c) => c.unwrap_or_default(),
        Err(err) => {
            eprintln!("anix models: {err}");
            return ExitCode::UsageError;
        }
    };

    let mut providers = default_providers();
    if let Err(err) = merge_providers(&mut providers, &file_cfg.providers) {
        eprintln!("anix models: {err}");
        return ExitCode::UsageError;
    }

    let (default_provider, default_model) = resolve_default_provider_and_model(
        file_cfg.defaults.provider.as_deref(),
        file_cfg.defaults.model.as_deref(),
        &providers,
    );

    let target_names: Vec<String> = if let Some(filter) = provider_filter {
        let name = filter.trim();
        if !providers.contains_key(name) {
            eprintln!(
                "anix models: unknown provider `{name}` (not defined in `{}`)",
                config_file.display()
            );
            return ExitCode::UsageError;
        }
        vec![name.to_owned()]
    } else if !file_cfg.providers.is_empty() {
        file_cfg.providers.keys().cloned().collect()
    } else {
        providers.keys().cloned().collect()
    };

    let targets: Vec<ProviderConfig> = target_names
        .iter()
        .filter_map(|name| providers.get(name).cloned())
        .collect();
    let timeout = timeout_sec.unwrap_or(DEFAULT_DISCOVERY_TIMEOUT_SEC).max(1);

    let reports: Vec<ProviderModelsReport> = if offline || targets.len() <= 1 {
        targets
            .iter()
            .map(|prov| discover_for_provider(&paths, prov, offline, timeout))
            .collect()
    } else {
        std::thread::scope(|scope| {
            let handles: Vec<_> = targets
                .iter()
                .map(|prov| scope.spawn(|| discover_for_provider(&paths, prov, offline, timeout)))
                .collect();
            handles.into_iter().filter_map(|h| h.join().ok()).collect()
        })
    };

    let catalog = ModelsCatalogOutput {
        schema: MODELS_SCHEMA_VERSION,
        default_provider,
        default_model,
        providers: reports,
    };

    if json_out {
        match serde_json::to_string(&catalog) {
            Ok(s) => println!("{s}"),
            Err(err) => {
                eprintln!("anix models: failed to serialize output: {err}");
                return ExitCode::RuntimeError;
            }
        }
    } else {
        for report in &catalog.providers {
            if !report.ok
                && let Some(ref err) = report.error
            {
                eprintln!("warning: [{}] {err}", report.id);
            }
            for m in &report.models {
                let mut extras = Vec::new();
                if m.source == "static" {
                    extras.push("static".to_owned());
                }
                if let Some(ctx) = m.context_length {
                    extras.push(format!("ctx={ctx}"));
                }
                if let Some(ref p) = m.pricing
                    && let (Some(i), Some(o)) = (p.input, p.output)
                {
                    extras.push(format!("${i:.2}/${o:.2}/1M"));
                }
                if extras.is_empty() {
                    println!("{}/{}", report.id, m.id);
                } else {
                    println!("{}/{}  ({})", report.id, m.id, extras.join(", "));
                }
            }
        }
    }

    // Per contract: partial provider errors are reported per-provider inside the payload and exit 0.
    ExitCode::Success
}

fn resolve_default_provider_and_model(
    cfg_provider: Option<&str>,
    cfg_model: Option<&str>,
    providers: &BTreeMap<String, ProviderConfig>,
) -> (Option<String>, Option<String>) {
    let mut prov = cfg_provider
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let mut model = cfg_model
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    if let Some(ref raw_m) = model
        && let Some((prefix, rest)) = raw_m.split_once('/')
        && providers.contains_key(prefix)
        && !rest.trim().is_empty()
    {
        if prov.is_none() {
            prov = Some(prefix.to_owned());
        }
        model = Some(rest.trim().to_owned());
    }
    if prov.is_none() {
        prov = Some("openai-responses".to_owned());
    }
    (prov, model)
}

fn discover_for_provider(
    paths: &AgentPaths,
    prov: &ProviderConfig,
    offline: bool,
    timeout_sec: u64,
) -> ProviderModelsReport {
    let static_entries: Vec<DiscoveredModel> = prov
        .static_models
        .iter()
        .map(|id| DiscoveredModel {
            id: id.clone(),
            source: "static".to_owned(),
            context_length: None,
            pricing: None,
        })
        .collect();

    if offline {
        return ProviderModelsReport {
            id: prov.name.clone(),
            bin: prov.bin.clone(),
            ok: true,
            error: None,
            models: static_entries,
        };
    }

    let resolved_bin = paths.resolve_component_bin(&prov.bin);
    if !anix_os::is_executable_file(&resolved_bin) {
        return ProviderModelsReport {
            id: prov.name.clone(),
            bin: prov.bin.clone(),
            ok: false,
            error: Some(format!(
                "provider binary `{}` not found or not executable",
                prov.bin
            )),
            models: static_entries,
        };
    }
    if let Err(err) = strict_modes::verify_file(&resolved_bin) {
        return ProviderModelsReport {
            id: prov.name.clone(),
            bin: prov.bin.clone(),
            ok: false,
            error: Some(err.to_string()),
            models: static_entries,
        };
    }

    let (api_key, key_source) = prov.resolve_api_key();
    if let ApiKeySource::Missing(env_name) = key_source {
        return ProviderModelsReport {
            id: prov.name.clone(),
            bin: prov.bin.clone(),
            ok: false,
            error: Some(format!(
                "missing API key (set env `{env_name}` or `api_key` in config.toml)"
            )),
            models: static_entries,
        };
    }

    let mut cmd = Command::new(&resolved_bin);
    cmd.arg("--list-models")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("ANIX_PROVIDER_TIMEOUT_SEC", timeout_sec.to_string());
    if !prov.base_url.trim().is_empty() {
        cmd.env("ANIX_PROVIDER_BASE_URL", &prov.base_url);
    }
    if !api_key.trim().is_empty() {
        cmd.env("ANIX_PROVIDER_API_KEY", &api_key);
    }
    if let Some(dialect) = prov.bin.strip_prefix("anix-provider-") {
        cmd.env("ANIX_PROVIDER_DIALECT", dialect);
    }

    let out = match cmd.output() {
        Ok(o) => o,
        Err(err) => {
            return ProviderModelsReport {
                id: prov.name.clone(),
                bin: prov.bin.clone(),
                ok: false,
                error: Some(redact_secret(
                    &format!("failed to execute `{}`: {err}", prov.bin),
                    &api_key,
                )),
                models: static_entries,
            };
        }
    };

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        let detail = if stderr.is_empty() {
            format!("provider exited with status {}", out.status)
        } else {
            stderr
        };
        return ProviderModelsReport {
            id: prov.name.clone(),
            bin: prov.bin.clone(),
            ok: false,
            error: Some(redact_secret(&detail, &api_key)),
            models: static_entries,
        };
    }

    let parsed: ProviderListResponse = match serde_json::from_slice(&out.stdout) {
        Ok(p) => p,
        Err(err) => {
            return ProviderModelsReport {
                id: prov.name.clone(),
                bin: prov.bin.clone(),
                ok: false,
                error: Some(redact_secret(
                    &format!("invalid JSON from `{} --list-models`: {err}", prov.bin),
                    &api_key,
                )),
                models: static_entries,
            };
        }
    };

    let merged = merge_remote_and_static(parsed.models, &prov.static_models);
    ProviderModelsReport {
        id: prov.name.clone(),
        bin: prov.bin.clone(),
        ok: true,
        error: None,
        models: merged,
    }
}

fn merge_remote_and_static(
    remote: Vec<RawListedModel>,
    static_ids: &[String],
) -> Vec<DiscoveredModel> {
    let mut out = Vec::new();
    let mut idx_by_id: HashMap<String, usize> = HashMap::new();

    for m in remote {
        let id = m.id.trim().to_owned();
        if id.is_empty() || idx_by_id.contains_key(&id) {
            continue;
        }
        idx_by_id.insert(id.clone(), out.len());
        out.push(DiscoveredModel {
            id,
            source: "remote".to_owned(),
            context_length: m.context_length,
            pricing: m.pricing,
        });
    }

    for raw_id in static_ids {
        let id = raw_id.trim();
        if id.is_empty() || idx_by_id.contains_key(id) {
            continue;
        }
        idx_by_id.insert(id.to_owned(), out.len());
        out.push(DiscoveredModel {
            id: id.to_owned(),
            source: "static".to_owned(),
            context_length: None,
            pricing: None,
        });
    }

    out
}

fn redact_secret(text: &str, secret: &str) -> String {
    let mut s = text.to_owned();
    let trimmed = secret.trim();
    if !trimmed.is_empty() {
        s = s.replace(trimmed, "[REDACTED]");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_remote_and_static_models_preserving_remote_metadata() {
        let remote = vec![
            RawListedModel {
                id: "deepseek-chat".into(),
                context_length: Some(128_000),
                pricing: Some(DiscoveredPricing {
                    input: Some(0.27),
                    output: Some(1.10),
                    cache_read: Some(0.07),
                    cache_write: None,
                }),
            },
            RawListedModel {
                id: "deepseek-reasoner".into(),
                context_length: Some(128_000),
                pricing: None,
            },
        ];
        let merged = merge_remote_and_static(
            remote,
            &["deepseek-chat".into(), "custom-static-model".into()],
        );
        assert_eq!(merged.len(), 3);
        assert_eq!(merged[0].id, "deepseek-chat");
        assert_eq!(merged[0].source, "remote");
        assert_eq!(merged[0].context_length, Some(128_000));
        assert_eq!(merged[2].id, "custom-static-model");
        assert_eq!(merged[2].source, "static");
    }

    #[test]
    fn redacts_api_key_in_error_text() {
        assert_eq!(
            redact_secret("upstream rejected sk-secret-xyz", "sk-secret-xyz"),
            "upstream rejected [REDACTED]"
        );
    }
}
