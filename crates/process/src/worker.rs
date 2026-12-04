//! Zero-Tokio, std-only NDJSON stdio worker runtime speaking `cordis-process/1`.
//!
//! Compile with `default-features = false` in T3 worker binaries so they never
//! link `rust-cordis-core`, `tokio`, or host runtime dependencies.
//!
//! Execution model: `run_stdio_worker` / `run_stdio_worker_io` executes frames sequentially on the
//! calling thread. Handlers whose work can exceed `heartbeat_timeout` should offload work to a
//! worker pool or raise `WorkerSpec::heartbeat_timeout` so `Ping` frames are not starved.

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

fn write_worker_frame<W: Write>(
    writer: &mut W,
    frame: &WorkerToHost,
    max_frame_bytes: usize,
    error_codes: &WireErrorCodes,
) -> io::Result<()> {
    let mut line =
        serde_json::to_string(frame).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if line.len() > max_frame_bytes {
        if let WorkerToHost::Res {
            id, ok: Some(_), ..
        } = frame
        {
            let bounded_err = WorkerToHost::Res {
                id: *id,
                ok: None,
                err: Some(WireErrorPayload::protocol_unknown(
                    error_codes,
                    format!(
                        "worker response ({} bytes) exceeds max_frame_bytes ({max_frame_bytes})",
                        line.len()
                    ),
                )),
            };
            line = serde_json::to_string(&bounded_err)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        }
        if line.len() > max_frame_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "worker wire frame ({} bytes) exceeds max_frame_bytes ({max_frame_bytes})",
                    line.len()
                ),
            ));
        }
    }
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
    let error_codes = WireErrorCodes::default();
    write_worker_frame(
        writer,
        &WorkerToHost::Hello {
            proto: DEFAULT_WIRE_PROTOCOL_VERSION.to_string(),
            worker_version: worker_version.to_string(),
            pid: std::process::id(),
            capabilities: handler.capabilities(),
        },
        max_frame_bytes,
        &error_codes,
    )?;

    loop {
        match read_bounded_line(reader, max_frame_bytes)? {
            BoundedLine::Eof => break,
            BoundedLine::TooLong(_) => {
                // Frame exceeded max_frame_bytes; stop reading to fail fast rather than desync.
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "inbound host wire frame exceeded max_frame_bytes",
                ));
            }
            BoundedLine::TruncatedEof(bytes) | BoundedLine::Line(bytes) => {
                if bytes.iter().all(|b| b.is_ascii_whitespace()) {
                    continue;
                }
                let frame = serde_json::from_slice::<HostToWorker>(&bytes).map_err(|e| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("malformed host wire frame: {e}"),
                    )
                })?;
                match frame {
                    HostToWorker::Ping { seq } => {
                        write_worker_frame(
                            writer,
                            &WorkerToHost::Pong { seq },
                            max_frame_bytes,
                            &error_codes,
                        )?;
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
                        write_worker_frame(writer, &reply, max_frame_bytes, &error_codes)?;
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
                        write_worker_frame(writer, &reply, max_frame_bytes, &error_codes)?;
                    }
                    HostToWorker::Cancel { .. } => {}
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

    #[test]
    fn stdio_worker_io_fails_fast_on_malformed_json_and_bounds_oversized_reply() {
        let mut reader = Cursor::new(b"{not-json}\n".as_slice());
        let mut output = Vec::new();
        let err = run_stdio_worker_io(
            &mut reader,
            &mut output,
            "0.1.11",
            DEFAULT_MAX_FRAME_BYTES,
            EchoHandler,
        )
        .expect_err("malformed host frame must fail fast");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        struct BigReplyHandler;
        impl StdioWorkerHandler for BigReplyHandler {
            fn capabilities(&self) -> Vec<String> {
                vec!["big".to_string()]
            }
            fn handle(&mut self, _req: WorkerRequest) -> Result<Value, WireErrorPayload> {
                Ok(json!({ "blob": "x".repeat(2048) }))
            }
        }

        let req = concat!(
            r#"{"type":"req","id":9,"method":"big","args":{}}"#,
            "\n",
            r#"{"type":"shutdown","deadline_ms":100}"#,
            "\n",
        );
        let mut reader2 = Cursor::new(req.as_bytes());
        let mut output2 = Vec::new();
        run_stdio_worker_io(&mut reader2, &mut output2, "0.1.11", 1024, BigReplyHandler)
            .expect("oversized reply should fall back to bounded protocol error");
        let lines: Vec<Value> = String::from_utf8(output2)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[1]["id"], json!(9));
        assert_eq!(lines[1]["err"]["code"], json!("process.protocol"));
    }
}
