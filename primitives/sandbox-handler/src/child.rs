//! Isolated single-call dispatcher. Only the Acton protocol may use our stdout.
use acton_sandbox::{Request, Response};
use serde::Deserialize;
use serde_json::Value;
use std::{
    io::{Read, Write},
    process::{Command, Stdio},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Job {
    command: Vec<String>,
    stdin: Value,
    max_output_bytes: u32,
}

pub(super) fn dispatch(request: Request) -> Response {
    let Ok(job) = serde_json::from_value::<Job>(request.args) else {
        return Response::err("invalid_job");
    };
    match run(job) {
        Ok(result) => Response::ok(result),
        Err(kind) => Response::err(kind),
    }
}

fn run(job: Job) -> Result<Value, &'static str> {
    const FAILED: &str = "tool_failed";
    let (executable, args) = job.command.split_first().ok_or(FAILED)?;
    let mut tool = Command::new(executable)
        .args(args)
        .env_clear()
        .env("TMPDIR", ".")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| FAILED)?;
    let mut stdin = tool.stdin.take().ok_or(FAILED)?;
    let stdout = tool.stdout.take().ok_or(FAILED)?;
    let limit = u64::from(job.max_output_bytes);
    let mut output = Vec::new();
    // Feed and drain concurrently, including when both streams exceed the pipe buffers.
    std::thread::scope(|scope| {
        let writer = scope.spawn(move || {
            serde_json::to_writer(&mut stdin, &job.stdin)?;
            stdin.write_all(b"\n").map_err(serde_json::Error::io)
        });
        let read = stdout.take(limit + 1).read_to_end(&mut output);
        if read.is_err() || output.len() > job.max_output_bytes as usize {
            let _ = tool.kill();
            let _ = tool.wait();
            return Err(if read.is_err() {
                FAILED
            } else {
                "output_limit"
            });
        }
        let status = tool.wait().map_err(|_| FAILED)?;
        if !status.success() || !matches!(writer.join(), Ok(Ok(()))) {
            return Err(FAILED);
        }
        serde_json::from_slice(&output).map_err(|_| "invalid_output")
    })
}
