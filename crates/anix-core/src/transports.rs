//! Modern-OS implementations of the 4 orthogonal [`anix_transport`] ports.
//!
//! Keeps `anix-core` natively event-driven (Maildir, `flock` JSONL WAL, coprocess Provider pool,
//! `msh`/shell side-channels) while conforming cleanly to the transport-decoupled boundary.

use std::io;
use std::path::PathBuf;

use anix_proto::ir::ToolCall;
use anix_proto::maildir::MaildirEnvelope;
use anix_proto::provider::{ProviderEvent, ProviderRequestRef};
use anix_proto::wal::WalEvent;
use anix_transport::{
    Endpoint, InferenceTransport, JournalTransport, MailboxTransport, ToolInvocationResult,
    ToolTransport,
};

use crate::config::{ProviderConfig, ResolvedConfig};
use crate::fd::{self, ShellRuntimeEnv, StderrTracker};
use crate::maildir::{self, InboxMessage, InboxQueue};
use crate::platform::PreparedSandbox;
use crate::provider::{self, ProviderError, ProviderPool, TextStreamMode};
use crate::signal::SignalState;
use crate::trace::Tracer;
use crate::wal::{WalError, WalStore};

/// Port 4 (Journal): Append-only JSONL Tree WAL backed by `WalStore` (`flock`/atomic append).
impl JournalTransport for WalStore {
    type Error = WalError;

    fn append(&mut self, event: &WalEvent) -> Result<(), Self::Error> {
        WalStore::append(self, event)
    }
}

/// Port 1 (Mailbox): Native Maildir transport (`<dir>/{tmp,new,cur,done}`) implementing
/// [`MailboxTransport`] with crash-safe `ack` (`cur/` -> `done/`) and `Endpoint` routing.
#[derive(Debug)]
pub struct MaildirMailbox<'a> {
    queue: &'a InboxQueue,
    in_flight: Vec<InboxMessage>,
}

impl<'a> MaildirMailbox<'a> {
    pub fn new(queue: &'a InboxQueue) -> Self {
        Self {
            queue,
            in_flight: Vec::new(),
        }
    }

    /// Deliver an envelope to any Maildir [`Endpoint`] (accepts `maildir:///path` or bare `/path`).
    pub fn send_to(to: &Endpoint, envelope: &MaildirEnvelope) -> io::Result<()> {
        let dir = PathBuf::from(to.target());
        maildir::deliver_maildir(&dir, envelope)?;
        Ok(())
    }
}

impl MailboxTransport for MaildirMailbox<'_> {
    type Error = io::Error;

    fn poll_inbound(&mut self) -> Result<Vec<MaildirEnvelope>, Self::Error> {
        let claimed = self.queue.try_claim_all_new()?;
        let mut out = Vec::with_capacity(claimed.len());
        for msg in claimed {
            out.push(msg.envelope.clone());
            self.in_flight.push(msg);
        }
        Ok(out)
    }

    fn send(&mut self, to: &Endpoint, envelope: &MaildirEnvelope) -> Result<(), Self::Error> {
        Self::send_to(to, envelope)
    }

    fn ack(&mut self, message_ids: &[String]) -> Result<(), Self::Error> {
        let mut remaining = Vec::new();
        for msg in self.in_flight.drain(..) {
            if message_ids.iter().any(|id| id == msg.message_id()) {
                self.queue.mark_done(&msg)?;
            } else {
                remaining.push(msg);
            }
        }
        self.in_flight = remaining;
        Ok(())
    }
}

/// Port 2 (Inference): Persistent coprocess / oneshot Provider adapter implementing
/// [`InferenceTransport`] over [`ProviderPool`].
#[allow(missing_debug_implementations)]
pub struct CoprocessInference<'a> {
    pub provider_cfg: &'a ProviderConfig,
    pub model: &'a str,
    pub session_id: &'a str,
    pub cfg: &'a ResolvedConfig,
    pub text_stream_mode: TextStreamMode,
    pub signals: &'a SignalState,
    pub pool: &'a mut ProviderPool,
    pub stderr_tracker: &'a StderrTracker,
    pub tracer: &'a mut Tracer,
}

impl InferenceTransport for CoprocessInference<'_> {
    type Error = ProviderError;

    fn infer(
        &mut self,
        request: ProviderRequestRef<'_>,
        on_event: &mut dyn FnMut(ProviderEvent),
    ) -> Result<(), Self::Error> {
        let stream = anix_proto::ir::IrStream {
            header: anix_proto::ir::IrHeader {
                ir_version: request.ir_version,
                record_type: anix_proto::ir::HeaderTag::Header,
                tools: request.header.tools.to_vec(),
                max_output_tokens: request.header.max_output_tokens,
                params: request.header.params.clone(),
                meta: request.header.meta.clone(),
                extra: request.header.extra.clone(),
            },
            messages: request.messages.to_vec(),
        };
        let result = provider::invoke_provider(
            self.provider_cfg,
            self.model,
            self.session_id,
            &stream,
            &self.cfg.paths,
            self.cfg.stderr,
            true,
            self.text_stream_mode,
            self.signals,
            self.pool,
            self.stderr_tracker,
            self.tracer,
        )?;
        if !result.reasoning.is_empty() {
            on_event(ProviderEvent::ReasoningDelta {
                text: result.reasoning,
            });
        }
        if !result.text.is_empty() {
            on_event(ProviderEvent::TextDelta { text: result.text });
        }
        for call in result.tool_calls {
            on_event(ProviderEvent::ToolCall {
                id: call.id,
                name: call.name,
                arguments: call.arguments,
            });
        }
        if let Some(usage) = result.usage {
            on_event(ProviderEvent::Usage {
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
                cached_tokens: usage.cached_tokens,
                cache_write_tokens: usage.cache_write_tokens,
                reasoning_tokens: usage.reasoning_tokens,
                cost: usage.cost,
            });
        }
        if let Some(data) = result.provider_opaque {
            on_event(ProviderEvent::Opaque { data });
        }
        on_event(ProviderEvent::Done {
            finish_reason: result.finish_reason,
        });
        Ok(())
    }
}

/// Port 3 (Tool): Native shell execution (`msh` / POSIX sh / PowerShell) implementing
/// [`ToolTransport`] with side-channel `$ANIX_CTL` frame collection.
#[allow(missing_debug_implementations)]
pub struct ShellToolTransport<'a> {
    pub shell_bin: &'a std::path::Path,
    pub cfg: &'a ResolvedConfig,
    pub tools_dir: &'a std::path::Path,
    pub wal_abs_path: Option<&'a std::path::Path>,
    pub fork_safe_leaf: Option<u64>,
    pub sandbox: Option<&'a PreparedSandbox>,
    pub signals: &'a SignalState,
    pub stderr_tracker: &'a StderrTracker,
    pub tracer: &'a Tracer,
}

impl ToolTransport for ShellToolTransport<'_> {
    type Error = io::Error;

    fn invoke(
        &mut self,
        _assistant_turn: u64,
        call: &ToolCall,
    ) -> Result<ToolInvocationResult, Self::Error> {
        let cmd_str = call
            .arguments
            .get("cmd")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let timeout_sec = call
            .arguments
            .get("timeout_sec")
            .and_then(serde_json::Value::as_u64);
        let kill_on_timeout = call
            .arguments
            .get("kill_on_timeout")
            .and_then(serde_json::Value::as_bool);
        let tool_args_json = serde_json::to_string(&call.arguments).unwrap_or_else(|_| "{}".into());
        let self_model = format!("{}/{}", self.cfg.provider, self.cfg.model);
        let self_config = self
            .cfg
            .config_file
            .is_file()
            .then_some(self.cfg.config_file.as_path());
        let out = fd::run_shell_command(
            self.shell_bin,
            &self.cfg.shell_prefix_args,
            self.tools_dir,
            cmd_str,
            &tool_args_json,
            &self.cfg.paths.cwd,
            timeout_sec,
            kill_on_timeout,
            ShellRuntimeEnv {
                parent_inbox: self.cfg.inbox.as_deref(),
                wal_path: self.wal_abs_path,
                fork_leaf: self.fork_safe_leaf,
                agent_script: self.cfg.script_path.as_deref(),
                config_file: self_config,
                self_model: Some(&self_model),
                self_shell: Some(&self.cfg.shell),
            },
            self.cfg.output == anix_proto::ir::OutputMode::Explicit,
            self.sandbox,
            self.signals,
            self.stderr_tracker,
            Some(self.tracer.clone()),
        )?;
        Ok(ToolInvocationResult {
            exit_code: out.exit_code,
            is_error: out.exit_code == anix_proto::exit_code::ExitCode::TimeoutOrBudget.as_i32(),
            output: out.stdout,
            media: Vec::new(),
            ctl_frames: out.ctl_frames,
        })
    }
}
