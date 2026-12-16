//! App output: what instances print, kept within a fixed size.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::spawn;

/// How much output is kept per instance. Older output is dropped.
pub const MAX_LOG_BYTES: usize = 64 * 1024;

/// The most recent output of one instance.
#[derive(Clone, Debug, Default)]
pub struct LogBuffer(Arc<Mutex<VecDeque<u8>>>);

impl LogBuffer {
    fn push(&self, bytes: &[u8]) {
        let mut buffer = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        buffer.extend(bytes);
        let excess = buffer.len().saturating_sub(MAX_LOG_BYTES);
        buffer.drain(..excess);
    }

    pub fn text(&self) -> String {
        let mut buffer = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        clean_log(buffer.make_contiguous())
    }

    /// Records everything the reader yields, until it is closed.
    pub fn capture(&self, mut reader: impl AsyncRead + Unpin + Send + 'static) {
        let buffer = self.clone();
        spawn(async move {
            let mut chunk = [0; 4096];
            while let Ok(length @ 1..) = reader.read(&mut chunk).await {
                buffer.push(&chunk[..length]);
            }
        });
    }
}

/// Pure function: Turns raw terminal output into plain text of at most `MAX_LOG_BYTES` input bytes,
/// without colors and control characters (PostgreSQL rejects some of them).
pub fn clean_log(bytes: &[u8]) -> String {
    let recent = &bytes[bytes.len().saturating_sub(MAX_LOG_BYTES)..];
    let raw = String::from_utf8_lossy(recent);
    let mut text = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.next_if_eq(&'[').is_some() {
            // An escape sequence ends with its first character in this range
            while chars.next().is_some_and(|c| !('@'..='~').contains(&c)) {}
        } else if c == '\n' || c == '\t' || !c.is_control() {
            text.push(c);
        }
    }
    text
}

/// Pure function: Cuts off what the guest kernel prints when an app exits. It is the first process
/// of its microVM, which the kernel reports as a crash of its own, hiding the app's last words.
pub fn without_exit_report(log: &str) -> &str {
    let Some(report) = log.find("Kernel panic - not syncing: Attempted to kill init!") else {
        return log;
    };
    let line_start = log[..report].rfind('\n').map_or(0, |newline| newline + 1);
    &log[..line_start]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_without_exit_report_keeps_what_the_app_printed() {
        let report = "[    0.47] Kernel panic - not syncing: Attempted to kill init! exitcode=0x100\n[    0.47] Call Trace:\n";
        assert_eq!(without_exit_report(&format!("boom\n{report}")), "boom\n");
        assert_eq!(without_exit_report(report), "");
        assert_eq!(without_exit_report("running\n"), "running\n");
    }

    #[test]
    fn test_clean_log_removes_terminal_codes() {
        assert_eq!(
            clean_log(b"\x1b[1;31mError\x1b[0m:\tboom\r\nnext\0\n"),
            "Error:\tboom\nnext\n"
        );
        assert_eq!(clean_log("caf\u{e9}".as_bytes()), "caf\u{e9}");
        assert_eq!(clean_log(b"cut \x1b[3"), "cut ");
    }

    #[test]
    fn test_log_buffer_keeps_only_recent_output() {
        let buffer = LogBuffer::default();
        for _ in 0..100 {
            buffer.push(&[b'a'; 4096]);
        }
        buffer.push(b"end");
        let text = buffer.text();
        assert_eq!(text.len(), MAX_LOG_BYTES);
        assert!(text.ends_with("aend"));
    }
}
