//! Zero-Tokio, std-only NDJSON stdio worker runtime speaking `cordis-process/1`.
//!
//! Compile with `default-features = false` in T3 worker binaries so they never
//! link `rust-cordis-core`, `tokio`, or host runtime dependencies.

use crate::wire::{
    read_bounded_line, BoundedLine, HostToWorker, WireCallerIdentity, WireErrorCodes,
    WireErrorPayload, WorkerToHost, DEFAULT_MAX_FRAME_BYTES, DEFAULT_WIRE_PROTOCOL_VERSION,
};
use serde_json::Value;
use std::io::{self, BufRead, Write};

/// Incoming RPC request decoded from a `HostToWorker::Req` frame.
#[derive(Debug, Clone)]
pub struct WorkerRequest {
    pub id: u64,
    pub method: String,
    pub args: Value,
    pub deadline_ms: Option<u64>,
    pub correlation_id: Option<String>,
    pub caller: Option<WireCallerIdentity>,
}

/// Pure synchronous handler trait implemented by T3 out-of-process worker binaries.
pub trait StdioWorkerHandler {
    fn capabilities(&self) -> Vec<String>;

    fn on_configure(&mut self, _config: Value) -> Result<(), WireErrorPayload> {
        Ok(())
    }

    fn handle(&mut self, req: WorkerRequest) -> Result<Value, WireErrorPayload>;
}

fn write_worker_frame<W: Write>(writer: &mut W, frame: &WorkerToHost) -> io::Result<()> {
    let mut line =
        serde_json::to_string(frame).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    line.push('\n');
    writer.write_all(line.as_bytes())?;
    writer.flush()
}

/// Run the `cordis-process/1` stdio loop over arbitrary `BufRead`/`Write` streams.
pub fn run_stdio_worker_io<R: BufRead, W: Write, H: StdioWorkerHandler>(
    reader: &mut R,
    writer: &mut W,
    worker_version: &str,
    max_frame_bytes: usize,
    mut handler: H,
) -> io::Result<()> {
    write_worker_frame(
        writer,
        &WorkerToHost::Hello {
            proto: DEFAULT_WIRE_PROTOCOL_VERSION.to_string(),
            worker_version: worker_version.to_string(),
            pid: std::process::id(),
            capabilities: handler.capabilities(),
        },
    )?;

    let error_codes = WireErrorCodes::default();
    loop {
        match read_bounded_line(reader, max_frame_bytes)? {
            BoundedLine::Eof => break,
            BoundedLine::TooLong(_) => {
                // Frame exceeded max_frame_bytes; stop reading to fail fast rather than desync.
                break;
            }
            BoundedLine::TruncatedEof(bytes) | BoundedLine::Line(bytes) => {
                if bytes.iter().all(|b| b.is_ascii_whitespace()) {
                    continue;
                }
                let Ok(frame) = serde_json::from_slice::<HostToWorker>(&bytes) else {
                    continue;
                };
                match frame {
                    HostToWorker::Ping { seq } => {
                        write_worker_frame(writer, &WorkerToHost::Pong { seq })?;
                    }
                    HostToWorker::Configure { id, config } => {
                        let reply = match handler.on_configure(config) {
                            Ok(()) => WorkerToHost::Res {
                                id,
                                ok: Some(Value::Bool(true)),
                                err: None,
                            },
                            Err(err) => WorkerToHost::Res {
                                id,
                                ok: None,
                                err: Some(err),
                            },
                        };
                        write_worker_frame(writer, &reply)?;
                    }
                    HostToWorker::Req {
                        id,
                        method,
                        args,
                        deadline_ms,
                        correlation_id,
                        caller,
                    } => {
                        let req = WorkerRequest {
                            id,
                            method,
                            args,
                            deadline_ms,
                            correlation_id,
                            caller,
                        };
                        let reply = match handler.handle(req) {
                            Ok(val) => WorkerToHost::Res {
                                id,
                                ok: Some(val),
                                err: None,
                            },
                            Err(err) => WorkerToHost::Res {
                                id,
                                ok: None,
                                err: Some(err),
                            },
                        };
                        write_worker_frame(writer, &reply)?;
                    }
                    HostToWorker::Cancel { .. } => {
                        let _ = &error_codes;
                    }
                    HostToWorker::Shutdown { .. } => break,
                }
            }
        }
    }

    Ok(())
}

/// Run the `cordis-process/1` worker loop on `stdin`/`stdout`.
pub fn run_stdio_worker<H: StdioWorkerHandler>(worker_version: &str, handler: H) -> io::Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = stdin.lock();
    let mut writer = stdout.lock();
    run_stdio_worker_io(
        &mut reader,
        &mut writer,
        worker_version,
        DEFAULT_MAX_FRAME_BYTES,
        handler,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Cursor;

    struct EchoHandler;

    impl StdioWorkerHandler for EchoHandler {
        fn capabilities(&self) -> Vec<String> {
            vec!["echo".to_string()]
        }

        fn handle(&mut self, req: WorkerRequest) -> Result<Value, WireErrorPayload> {
            if req.method == "echo" {
                Ok(req.args)
            } else {
                Err(WireErrorPayload::new(
                    "echo.unknown_method",
                    "protocol",
                    "not_executed",
                    "never",
                    format!("unknown method `{}`", req.method),
                ))
            }
        }
    }

    #[test]
    fn stdio_worker_io_handles_hello_ping_configure_req_and_shutdown() {
        let input = concat!(
            r#"{"type":"ping","seq":7}"#,
            "\n",
            r#"{"type":"configure","id":1,"config":{"k":"v"}}"#,
            "\n",
            r#"{"type":"req","id":2,"method":"echo","args":{"msg":"hi"}}"#,
            "\n",
            r#"{"type":"req","id":3,"method":"missing","args":{}}"#,
            "\n",
            r#"{"type":"shutdown","deadline_ms":100}"#,
            "\n",
        );
        let mut reader = Cursor::new(input.as_bytes());
        let mut output = Vec::new();
        run_stdio_worker_io(
            &mut reader,
            &mut output,
            "0.1.11",
            DEFAULT_MAX_FRAME_BYTES,
            EchoHandler,
        )
        .expect("run_stdio_worker_io");

        let lines: Vec<Value> = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 5);
        assert_eq!(lines[0]["type"], json!("hello"));
        assert_eq!(lines[0]["capabilities"], json!(["echo"]));
        assert_eq!(lines[1], json!({"type": "pong", "seq": 7}));
        assert_eq!(lines[2], json!({"type": "res", "id": 1, "ok": true}));
        assert_eq!(
            lines[3],
            json!({"type": "res", "id": 2, "ok": {"msg": "hi"}})
        );
        assert_eq!(lines[4]["type"], json!("res"));
        assert_eq!(lines[4]["id"], json!(3));
        assert_eq!(lines[4]["err"]["code"], json!("echo.unknown_method"));
    }
}
