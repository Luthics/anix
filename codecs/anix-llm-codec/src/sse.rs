//! Pure `#![no_std]` incremental Server-Sent Events (`text/event-stream`) byte framer.
//!
//! Safely handles arbitrary chunk boundaries (including multi-byte UTF-8 characters split
//! across TCP packets or browser `ReadableStream` chunks) by framing raw bytes on `\n`
//! (`0x0A`) boundaries before UTF-8 decoding.

use alloc::{borrow::ToOwned, string::String, vec::Vec};

/// Single complete Server-Sent Event frame dispatched on a blank line separator (or EOF).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseFrame {
    pub event: String,
    pub data: String,
}

/// Incremental byte-stream SSE parser with zero OS or I/O dependencies.
#[derive(Debug, Default)]
pub struct SseFramer {
    line_buf: Vec<u8>,
    event_name: String,
    data_lines: Vec<String>,
}

impl SseFramer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed an arbitrary slice of bytes from the HTTP response body, invoking `on_frame` for
    /// every complete SSE frame delimited by a blank line.
    pub fn feed<F>(&mut self, chunk: &[u8], mut on_frame: F)
    where
        F: FnMut(SseFrame),
    {
        for &byte in chunk {
            if byte == b'\n' {
                if self.line_buf.last() == Some(&b'\r') {
                    self.line_buf.pop();
                }
                let line = String::from_utf8_lossy(&self.line_buf).into_owned();
                self.line_buf.clear();
                self.process_line(&line, &mut on_frame);
            } else {
                self.line_buf.push(byte);
            }
        }
    }

    /// Flush any trailing unterminated line and buffered `data:` lines upon clean EOF.
    pub fn finish<F>(&mut self, mut on_frame: F)
    where
        F: FnMut(SseFrame),
    {
        if !self.line_buf.is_empty() {
            if self.line_buf.last() == Some(&b'\r') {
                self.line_buf.pop();
            }
            let line = String::from_utf8_lossy(&self.line_buf).into_owned();
            self.line_buf.clear();
            self.process_line(&line, &mut on_frame);
        }
        if !self.data_lines.is_empty() {
            let data = self.data_lines.join("\n");
            let event = core::mem::take(&mut self.event_name);
            self.data_lines.clear();
            on_frame(SseFrame { event, data });
        } else {
            self.event_name.clear();
        }
    }

    fn process_line<F>(&mut self, line: &str, on_frame: &mut F)
    where
        F: FnMut(SseFrame),
    {
        if line.is_empty() {
            if !self.data_lines.is_empty() {
                let data = self.data_lines.join("\n");
                let event = core::mem::take(&mut self.event_name);
                self.data_lines.clear();
                on_frame(SseFrame { event, data });
            } else {
                self.event_name.clear();
            }
            return;
        }

        if line.starts_with(':') {
            return;
        }
        if let Some(rest) = line.strip_prefix("event:") {
            self.event_name = rest.trim().to_owned();
        } else if let Some(rest) = line.strip_prefix("data:") {
            self.data_lines
                .push(rest.strip_prefix(' ').unwrap_or(rest).to_owned());
        }
    }
}
