use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, Read};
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

/// Reads a stream line-by-line into fixed `head` and circular `tail` buffers without unbounded RAM growth.
pub fn capture_stream<R: Read>(reader: R, limits: OutputLimits) -> io::Result<StreamOutput> {
    let mut buf_reader = BufReader::new(reader);
    let mut line = String::new();
    let mut captured_bytes = 0usize;
    let mut truncated = false;

    let mut head = String::new();
    let mut head_lines = 0usize;
    let mut in_head = true;

    let mut tail_queue: VecDeque<String> = VecDeque::new();
    let mut tail_bytes = 0usize;

    loop {
        line.clear();
        let n = buf_reader.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        captured_bytes += n;

        if in_head {
            let fits_lines = head_lines < limits.max_head_lines;
            let fits_bytes = head.len() + line.len() <= limits.max_head_bytes;
            if fits_lines && fits_bytes {
                head.push_str(&line);
                head_lines += 1;
                continue;
            }
            in_head = false;
        }

        truncated = true;
        if limits.max_tail_lines == 0 || limits.max_tail_bytes == 0 {
            continue;
        }

        if line.len() > limits.max_tail_bytes {
            tail_queue.clear();
            let slice_start = floor_char_boundary(&line, line.len() - limits.max_tail_bytes);
            let clipped = line[slice_start..].to_string();
            tail_bytes = clipped.len();
            tail_queue.push_back(clipped);
            continue;
        }

        tail_bytes += line.len();
        tail_queue.push_back(line.clone());

        while tail_queue.len() > limits.max_tail_lines || tail_bytes > limits.max_tail_bytes {
            if let Some(evicted) = tail_queue.pop_front() {
                tail_bytes = tail_bytes.saturating_sub(evicted.len());
            } else {
                break;
            }
        }
    }

    let mut tail = String::with_capacity(tail_bytes);
    for segment in tail_queue {
        tail.push_str(&segment);
    }

    Ok(StreamOutput {
        captured_bytes,
        truncated,
        head,
        tail,
    })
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

fn floor_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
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
            max_tail_bytes: 8,
        };

        let res = capture_stream(Cursor::new(input.as_bytes()), limits).unwrap();
        assert!(res.truncated);
        assert_eq!(res.head, "h1\n");
        assert_eq!(res.tail, "abcd\n");
    }
}
