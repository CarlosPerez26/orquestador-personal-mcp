use std::collections::VecDeque;
use std::io::{self, Read};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::error::OrchestratorError;

/// Bounds for independent `stdout` and `stderr` streaming capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputLimits {
    pub max_head_lines: usize,
    pub max_head_bytes: usize,
    pub max_tail_lines: usize,
    pub max_tail_bytes: usize,
}

impl Default for OutputLimits {
    fn default() -> Self {
        Self {
            max_head_lines: 40,
            max_head_bytes: 4096,
            max_tail_lines: 40,
            max_tail_bytes: 4096,
        }
    }
}

/// Bounded representation of a single output stream (`head` + circular `tail`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamOutput {
    pub captured_bytes: usize,
    pub truncated: bool,
    pub head: String,
    pub tail: String,
}

/// Execution metadata returned alongside bounded `stdout` and `stderr`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionMetadata {
    pub exit_code: Option<i32>,
    pub duration_ms: u128,
    pub timed_out: bool,
}

/// Combined result from a bounded command execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoundedCommandResult {
    pub stdout: StreamOutput,
    pub stderr: StreamOutput,
    pub execution: ExecutionMetadata,
}

/// Reads a stream in fixed-size byte chunks into bounded `head` and circular `tail` buffers.
/// Memory usage stays O(max_head_bytes + max_tail_bytes) even on huge single lines without newlines.
pub fn capture_stream<R: Read>(mut reader: R, limits: OutputLimits) -> io::Result<StreamOutput> {
    let mut chunk = [0u8; 4096];
    let mut captured_bytes = 0usize;
    let mut truncated = false;

    let mut head_bytes: Vec<u8> = Vec::with_capacity(limits.max_head_bytes.min(4096));
    let mut head_lines = 0usize;
    let mut in_head = limits.max_head_lines > 0 && limits.max_head_bytes > 0;

    let mut tail_ring: VecDeque<u8> = VecDeque::with_capacity(limits.max_tail_bytes.min(4096));

    loop {
        let n = reader.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        captured_bytes += n;

        let mut offset = 0usize;
        if in_head {
            while offset < n && in_head {
                if head_bytes.len() >= limits.max_head_bytes || head_lines >= limits.max_head_lines
                {
                    in_head = false;
                    break;
                }
                let b = chunk[offset];
                head_bytes.push(b);
                offset += 1;
                if b == b'\n' {
                    head_lines += 1;
                    if head_lines >= limits.max_head_lines {
                        in_head = false;
                    }
                }
            }
        }

        if offset < n {
            truncated = true;
            if limits.max_tail_bytes > 0 && limits.max_tail_lines > 0 {
                for &b in &chunk[offset..n] {
                    if tail_ring.len() == limits.max_tail_bytes {
                        tail_ring.pop_front();
                    }
                    tail_ring.push_back(b);
                }
            }
        }
    }

    let head = String::from_utf8_lossy(&head_bytes).into_owned();
    let tail_raw: Vec<u8> = tail_ring.into_iter().collect();
    let tail_lossy = String::from_utf8_lossy(&tail_raw).into_owned();
    let tail = trim_to_last_lines(&tail_lossy, limits.max_tail_lines);

    Ok(StreamOutput {
        captured_bytes,
        truncated,
        head,
        tail,
    })
}

fn trim_to_last_lines(text: &str, max_lines: usize) -> String {
    if text.is_empty() || max_lines == 0 {
        return String::new();
    }
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    if lines.len() <= max_lines {
        return text.to_string();
    }
    lines[lines.len() - max_lines..].concat()
}

/// Spawns a command, captures `stdout` and `stderr` concurrently with bounded buffers, and enforces a timeout.
pub fn run_command_bounded(
    cmd: &mut Command,
    timeout: Duration,
    limits: OutputLimits,
) -> Result<BoundedCommandResult, OrchestratorError> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

    let start = Instant::now();
    let mut child = cmd.spawn()?;

    let stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| OrchestratorError::InvalidInput("failed to capture stdout".into()))?;
    let stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| OrchestratorError::InvalidInput("failed to capture stderr".into()))?;

    let out_handle = thread::spawn(move || capture_stream(stdout_pipe, limits));
    let err_handle = thread::spawn(move || capture_stream(stderr_pipe, limits));

    let (exit_code, timed_out) = wait_with_timeout(&mut child, timeout)?;
    let duration_ms = start.elapsed().as_millis();

    let stdout = out_handle
        .join()
        .map_err(|_| OrchestratorError::InvalidInput("stdout reader thread panicked".into()))??;
    let stderr = err_handle
        .join()
        .map_err(|_| OrchestratorError::InvalidInput("stderr reader thread panicked".into()))??;

    Ok(BoundedCommandResult {
        stdout,
        stderr,
        execution: ExecutionMetadata {
            exit_code,
            duration_ms,
            timed_out,
        },
    })
}

fn wait_with_timeout(child: &mut Child, timeout: Duration) -> io::Result<(Option<i32>, bool)> {
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok((status.code(), false));
        }
        if start.elapsed() >= timeout {
            let _ = child.kill();
            let status = child.wait()?;
            return Ok((status.code(), true));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn captures_small_stream_without_truncation() {
        let data = "line 1\nline 2\n";
        let res = capture_stream(Cursor::new(data.as_bytes()), OutputLimits::default()).unwrap();
        assert!(!res.truncated);
        assert_eq!(res.captured_bytes, data.len());
        assert_eq!(res.head, data);
        assert!(res.tail.is_empty());
    }

    #[test]
    fn truncates_large_stream_keeping_head_and_circular_tail() {
        let mut input = String::new();
        for i in 1..=100 {
            input.push_str(&format!("line-{i:03}\n"));
        }

        let limits = OutputLimits {
            max_head_lines: 3,
            max_head_bytes: 1024,
            max_tail_lines: 2,
            max_tail_bytes: 1024,
        };

        let res = capture_stream(Cursor::new(input.as_bytes()), limits).unwrap();
        assert!(res.truncated);
        assert_eq!(res.captured_bytes, input.len());
        assert_eq!(res.head, "line-001\nline-002\nline-003\n");
        assert_eq!(res.tail, "line-099\nline-100\n");
    }

    #[test]
    fn enforces_byte_limits_on_tail() {
        let input = "h1\n1234567890\n1234567890\nabcd\n";
        let limits = OutputLimits {
            max_head_lines: 1,
            max_head_bytes: 10,
            max_tail_lines: 10,
            max_tail_bytes: 5,
        };

        let res = capture_stream(Cursor::new(input.as_bytes()), limits).unwrap();
        assert!(res.truncated);
        assert_eq!(res.head, "h1\n");
        assert_eq!(res.tail, "abcd\n");
    }

    #[test]
    fn truncates_huge_single_line_without_newlines_in_bounded_memory() {
        struct HugeSingleLineReader {
            remaining: usize,
        }

        impl Read for HugeSingleLineReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.remaining == 0 {
                    return Ok(0);
                }
                let n = buf.len().min(self.remaining);
                for (i, b) in buf[..n].iter_mut().enumerate() {
                    *b = if self.remaining - i <= 8 { b'Z' } else { b'A' };
                }
                self.remaining -= n;
                Ok(n)
            }
        }

        let total = 1_000_000;
        let limits = OutputLimits {
            max_head_lines: 10,
            max_head_bytes: 16,
            max_tail_lines: 10,
            max_tail_bytes: 8,
        };

        let res = capture_stream(HugeSingleLineReader { remaining: total }, limits).unwrap();
        assert!(res.truncated);
        assert_eq!(res.captured_bytes, total);
        assert_eq!(res.head, "AAAAAAAAAAAAAAAA");
        assert_eq!(res.tail, "ZZZZZZZZ");
    }
}
