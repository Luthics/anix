//! Shared `$ANIX_CTL` side-channel frame writer and helpers for `a*` tools (Section 7.2).

use std::fs::File;
use std::io::Write;
use std::path::PathBuf;

use anix_proto::ctl::{CtlFrame, MAX_CTL_FRAME_BYTES};
use thiserror::Error;

/// Environment variable pointing to the `$ANIX_CTL` write channel.
pub const ANIX_CTL_ENV: &str = "ANIX_CTL";

#[derive(Debug, Error)]
pub enum CtlError {
    #[error("{ANIX_CTL_ENV} is not set (must be invoked inside an `msh` tool session)")]
    MissingEnv,
    #[error("control frame exceeds {MAX_CTL_FRAME_BYTES} byte limit ({0} bytes)")]
    FrameTooLarge(usize),
    #[error("failed to serialize control frame: {0}")]
    Serialize(#[from] serde_json::Error),
    #[error("failed to write control frame to {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
}

/// Serialize `frame` as a single JSONL line and write it to `$ANIX_CTL`.
pub fn send_ctl_frame(frame: &CtlFrame) -> Result<(), CtlError> {
    let path = std::env::var(ANIX_CTL_ENV).map_err(|_| CtlError::MissingEnv)?;
    let mut line = serde_json::to_string(frame)?;
    line.push('\n');
    if line.len() > MAX_CTL_FRAME_BYTES {
        return Err(CtlError::FrameTooLarge(line.len()));
    }

    let mut file = anix_os::open_ctl_writer(&path).map_err(|source| CtlError::Io {
        path: path.clone(),
        source,
    })?;
    file.write_all(line.as_bytes())
        .map_err(|source| CtlError::Io { path, source })?;
    Ok(())
}

/// Create a new private `0600` temporary file (`<tmp>/<prefix>_<uuid>.<ext>`).
pub fn create_secure_tmp_file(prefix: &str, ext: &str) -> std::io::Result<(PathBuf, File)> {
    anix_os::create_tmp_0600(prefix, ext)
}
