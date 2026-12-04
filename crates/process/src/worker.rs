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
use std::collections::VecDeque;
use std::io::{self, BufRead, Write};

const MAX_DEFERRED_FRAMES: usize = 256;

/// Incoming RPC request decoded from a `HostToWorker::Req` frame.
#[derive(Debug, Clone)]
pub struct WorkerRequest {
    pub id: u64,
    pub method: String,
    pub args: Value,
    pub deadline_ms: Option<u64>,
    pub correlation_id: Option<String>,
    pub caller: Option<WireCallerIdentity>,
    pub call_id: Option<u64>,
    pub parent_call_id: Option<u64>,
}

/// Pure synchronous handler trait implemented by T3 out-of-process worker binaries.
pub trait StdioWorkerHandler {
    fn capabilities(&self) -> Vec<String>;

    fn on_configure(&mut self, _config: Value) -> Result<(), WireErrorPayload> {
        Ok(())
    }

    fn handle(&mut self, req: WorkerRequest) -> Result<Value, WireErrorPayload>;

    fn handle_stream(
        &mut self,
        req: WorkerRequest,
        emit: &mut dyn FnMut(Value) -> Result<(), WireErrorPayload>,
    ) -> Result<(), WireErrorPayload> {
        let single = self.handle(req)?;
        emit(single)
    }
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
        let fallback = match frame {
            WorkerToHost::Res { id, .. } => Some(WorkerToHost::Res {
                id: *id,
                ok: None,
                err: Some(WireErrorPayload::protocol_unknown(
                    error_codes,
                    format!(
                        "worker response ({} bytes) exceeds max_frame_bytes ({max_frame_bytes})",
                        line.len()
                    ),
                )),
            }),
            WorkerToHost::StreamEnd { id, .. } => Some(WorkerToHost::StreamEnd {
                id: *id,
                err: Some(WireErrorPayload::protocol_unknown(
                    error_codes,
                    format!(
                        "worker stream_end ({} bytes) exceeds max_frame_bytes ({max_frame_bytes})",
                        line.len()
                    ),
                )),
            }),
            _ => None,
        };
        if let Some(bounded_err) = fallback {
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
    write_encoded_line(writer, line)
}

fn write_encoded_line<W: Write>(writer: &mut W, mut line: String) -> io::Result<()> {
    line.push('\n');
    writer.write_all(line.as_bytes())?;
    writer.flush()
}

fn excise_deferred_request(deferred: &mut VecDeque<HostToWorker>, target_id: u64) {
    if let Some(pos) = deferred.iter().position(|f| match f {
        HostToWorker::Req { id, .. } | HostToWorker::ReqStream { id, .. } => *id == target_id,
        _ => false,
    }) {
        deferred.remove(pos);
    }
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

    let mut deferred_frames: VecDeque<HostToWorker> = VecDeque::new();

    loop {
        let frame = if let Some(queued) = deferred_frames.pop_front() {
            queued
        } else {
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
                    serde_json::from_slice::<HostToWorker>(&bytes).map_err(|e| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("malformed host wire frame: {e}"),
                        )
                    })?
                }
            }
        };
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
                call_id,
                parent_call_id,
            } => {
                let req = WorkerRequest {
                    id,
                    method,
                    args,
                    deadline_ms,
                    correlation_id,
                    caller,
                    call_id,
                    parent_call_id,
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
            HostToWorker::ReqStream {
                id,
                method,
                args,
                initial_credits,
                deadline_ms,
                correlation_id,
                caller,
                call_id,
                parent_call_id,
            } => {
                let req = WorkerRequest {
                    id,
                    method,
                    args,
                    deadline_ms,
                    correlation_id,
                    caller,
                    call_id,
                    parent_call_id,
                };
                enum StreamAbortReason {
                    Cancelled(String),
                    Shutdown,
                    Eof,
                }
                let mut credits = initial_credits;
                let mut abort_reason: Option<StreamAbortReason> = None;
                let mut io_err: Option<io::Error> = None;

                let stream_res = {
                    let mut emit = |chunk: Value| -> Result<(), WireErrorPayload> {
                        if let Some(reason) = &abort_reason {
                            return Err(match reason {
                                StreamAbortReason::Cancelled(r) => {
                                    WireErrorPayload::host_cancel("unknown", r.clone())
                                }
                                StreamAbortReason::Shutdown => WireErrorPayload::host_lifecycle(
                                    "unknown",
                                    "worker shutting down during stream",
                                ),
                                StreamAbortReason::Eof => WireErrorPayload::host_lifecycle(
                                    "unknown",
                                    "host stdin closed during stream",
                                ),
                            });
                        }
                        while credits == 0 {
                            match read_bounded_line(reader, max_frame_bytes) {
                                Ok(BoundedLine::Eof) => {
                                    abort_reason = Some(StreamAbortReason::Eof);
                                    return Err(WireErrorPayload::host_lifecycle(
                                        "unknown",
                                        "host stdin closed during stream",
                                    ));
                                }
                                Ok(BoundedLine::TooLong(_)) => {
                                    io_err = Some(io::Error::new(
                                        io::ErrorKind::InvalidData,
                                        "inbound host wire frame exceeded max_frame_bytes",
                                    ));
                                    return Err(WireErrorPayload::protocol_unknown(
                                        &error_codes,
                                        "inbound host wire frame exceeded max_frame_bytes",
                                    ));
                                }
                                Ok(BoundedLine::TruncatedEof(b) | BoundedLine::Line(b)) => {
                                    if b.iter().all(|ch| ch.is_ascii_whitespace()) {
                                        continue;
                                    }
                                    let next_frame =
                                        match serde_json::from_slice::<HostToWorker>(&b) {
                                            Ok(f) => f,
                                            Err(e) => {
                                                io_err = Some(io::Error::new(
                                                    io::ErrorKind::InvalidData,
                                                    format!("malformed host wire frame: {e}"),
                                                ));
                                                return Err(WireErrorPayload::protocol_unknown(
                                                    &error_codes,
                                                    format!("malformed host wire frame: {e}"),
                                                ));
                                            }
                                        };
                                    match next_frame {
                                        HostToWorker::Ping { seq } => {
                                            if let Err(e) = write_worker_frame(
                                                writer,
                                                &WorkerToHost::Pong { seq },
                                                max_frame_bytes,
                                                &error_codes,
                                            ) {
                                                io_err = Some(e);
                                                return Err(WireErrorPayload::disconnected(
                                                    &error_codes,
                                                    "failed writing pong during stream",
                                                ));
                                            }
                                        }
                                        HostToWorker::StreamCredit {
                                            id: cid,
                                            credits: delta,
                                        } if cid == id => {
                                            credits = credits.saturating_add(delta);
                                        }
                                        HostToWorker::Cancel { id: cid, reason } if cid == id => {
                                            abort_reason =
                                                Some(StreamAbortReason::Cancelled(reason.clone()));
                                            return Err(WireErrorPayload::host_cancel(
                                                "unknown", reason,
                                            ));
                                        }
                                        HostToWorker::Cancel { id: other_id, .. } => {
                                            excise_deferred_request(&mut deferred_frames, other_id);
                                        }
                                        HostToWorker::Shutdown { .. } => {
                                            abort_reason = Some(StreamAbortReason::Shutdown);
                                            return Err(WireErrorPayload::host_lifecycle(
                                                "unknown",
                                                "worker shutting down during stream",
                                            ));
                                        }
                                        other @ (HostToWorker::Req { .. }
                                        | HostToWorker::ReqStream { .. }
                                        | HostToWorker::Configure { .. }) => {
                                            if deferred_frames.len() >= MAX_DEFERRED_FRAMES {
                                                io_err = Some(io::Error::new(
                                                            io::ErrorKind::InvalidData,
                                                            "worker deferred frame queue exceeded cap during stream",
                                                        ));
                                                return Err(
                                                            WireErrorPayload::protocol_unknown(
                                                                &error_codes,
                                                                "worker deferred frame queue exceeded cap during stream",
                                                            ),
                                                        );
                                            }
                                            deferred_frames.push_back(other);
                                        }
                                        HostToWorker::StreamCredit { .. } => {}
                                    }
                                }
                                Err(e) => {
                                    io_err = Some(e);
                                    return Err(WireErrorPayload::disconnected(
                                        &error_codes,
                                        "failed reading host wire frame during stream",
                                    ));
                                }
                            }
                        }

                        let frame = WorkerToHost::StreamChunk { id, chunk };
                        let line = serde_json::to_string(&frame).map_err(|e| {
                            WireErrorPayload::protocol_unknown(
                                &error_codes,
                                format!("failed to encode stream chunk: {e}"),
                            )
                        })?;
                        if line.len() > max_frame_bytes {
                            return Err(WireErrorPayload::protocol_unknown(
                                        &error_codes,
                                        format!(
                                            "worker stream chunk ({} bytes) exceeds max_frame_bytes ({max_frame_bytes})",
                                            line.len()
                                        ),
                                    ));
                        }
                        credits -= 1;
                        if let Err(e) = write_encoded_line(writer, line) {
                            io_err = Some(e);
                            return Err(WireErrorPayload::disconnected(
                                &error_codes,
                                "failed writing stream chunk",
                            ));
                        }
                        Ok(())
                    };
                    handler.handle_stream(req, &mut emit)
                };

                if let Some(e) = io_err {
                    return Err(e);
                }
                if matches!(abort_reason, Some(StreamAbortReason::Eof)) {
                    break;
                }
                let end_err = match (stream_res, &abort_reason) {
                    (Err(e), _) => Some(e),
                    (Ok(()), Some(StreamAbortReason::Cancelled(r))) => {
                        Some(WireErrorPayload::host_cancel("unknown", r.clone()))
                    }
                    (Ok(()), Some(StreamAbortReason::Shutdown)) => {
                        Some(WireErrorPayload::host_lifecycle(
                            "unknown",
                            "worker shutting down during stream",
                        ))
                    }
                    (Ok(()), _) => None,
                };
                let end_frame = WorkerToHost::StreamEnd { id, err: end_err };
                write_worker_frame(writer, &end_frame, max_frame_bytes, &error_codes)?;
                if matches!(abort_reason, Some(StreamAbortReason::Shutdown)) {
                    break;
                }
            }
            HostToWorker::StreamCredit { .. } | HostToWorker::Cancel { .. } => {}
            HostToWorker::Shutdown { .. } => break,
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

    #[test]
    fn stdio_worker_io_handles_req_stream_credits_ping_and_cancel() {
        struct StreamHandler;
        impl StdioWorkerHandler for StreamHandler {
            fn capabilities(&self) -> Vec<String> {
                vec!["stream".to_string()]
            }

            fn handle(&mut self, _req: WorkerRequest) -> Result<Value, WireErrorPayload> {
                Ok(Value::Null)
            }

            fn handle_stream(
                &mut self,
                req: WorkerRequest,
                emit: &mut dyn FnMut(Value) -> Result<(), WireErrorPayload>,
            ) -> Result<(), WireErrorPayload> {
                let count = req.args["count"].as_u64().unwrap_or(0);
                for i in 0..count {
                    emit(json!({ "seq": i, "call_id": req.call_id }))?;
                }
                Ok(())
            }
        }

        let input = concat!(
            r#"{"type":"req_stream","id":10,"method":"range","args":{"count":3},"initial_credits":1,"call_id":99}"#,
            "\n",
            r#"{"type":"ping","seq":4}"#,
            "\n",
            r#"{"type":"stream_credit","id":10,"credits":2}"#,
            "\n",
            r#"{"type":"req_stream","id":11,"method":"range","args":{"count":5},"initial_credits":1}"#,
            "\n",
            r#"{"type":"cancel","id":11,"reason":"host_cancel"}"#,
            "\n",
            r#"{"type":"shutdown","deadline_ms":100}"#,
            "\n",
        );
        let mut reader = Cursor::new(input.as_bytes());
        let mut output = Vec::new();
        run_stdio_worker_io(
            &mut reader,
            &mut output,
            "0.2.0",
            DEFAULT_MAX_FRAME_BYTES,
            StreamHandler,
        )
        .expect("run_stdio_worker_io streaming");

        let lines: Vec<Value> = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines[0]["type"], json!("hello"));
        assert_eq!(lines[0]["capabilities"], json!(["stream"]));
        assert_eq!(
            lines[1],
            json!({"type": "stream_chunk", "id": 10, "chunk": {"seq": 0, "call_id": 99}})
        );
        assert_eq!(lines[2], json!({"type": "pong", "seq": 4}));
        assert_eq!(
            lines[3],
            json!({"type": "stream_chunk", "id": 10, "chunk": {"seq": 1, "call_id": 99}})
        );
        assert_eq!(
            lines[4],
            json!({"type": "stream_chunk", "id": 10, "chunk": {"seq": 2, "call_id": 99}})
        );
        assert_eq!(lines[5], json!({"type": "stream_end", "id": 10}));
        assert_eq!(
            lines[6],
            json!({"type": "stream_chunk", "id": 11, "chunk": {"seq": 0, "call_id": null}})
        );
        assert_eq!(lines[7]["type"], json!("stream_end"));
        assert_eq!(lines[7]["id"], json!(11));
        assert_eq!(lines[7]["err"]["code"], json!("host_cancel"));
    }

    #[test]
    fn stdio_worker_io_buffers_interleaved_req_configure_and_excises_cancelled_during_stream() {
        struct ConfiguredStreamHandler {
            mode: String,
        }
        impl StdioWorkerHandler for ConfiguredStreamHandler {
            fn capabilities(&self) -> Vec<String> {
                vec!["stream".to_string()]
            }
            fn on_configure(&mut self, config: Value) -> Result<(), WireErrorPayload> {
                if let Some(m) = config.get("mode").and_then(Value::as_str) {
                    self.mode = m.to_string();
                }
                Ok(())
            }
            fn handle(&mut self, req: WorkerRequest) -> Result<Value, WireErrorPayload> {
                Ok(json!({ "id": req.id, "mode": self.mode }))
            }
            fn handle_stream(
                &mut self,
                req: WorkerRequest,
                emit: &mut dyn FnMut(Value) -> Result<(), WireErrorPayload>,
            ) -> Result<(), WireErrorPayload> {
                let count = req.args["count"].as_u64().unwrap_or(0);
                for i in 0..count {
                    emit(json!({ "seq": i }))?;
                }
                Ok(())
            }
        }

        let input = concat!(
            r#"{"type":"req_stream","id":10,"method":"range","args":{"count":2},"initial_credits":1}"#,
            "\n",
            r#"{"type":"configure","id":11,"config":{"mode":"v2"}}"#,
            "\n",
            r#"{"type":"req","id":12,"method":"echo","args":{}}"#,
            "\n",
            r#"{"type":"req","id":13,"method":"echo","args":{}}"#,
            "\n",
            r#"{"type":"cancel","id":13,"reason":"host_cancel"}"#,
            "\n",
            r#"{"type":"ping","seq":5}"#,
            "\n",
            r#"{"type":"stream_credit","id":10,"credits":1}"#,
            "\n",
            r#"{"type":"shutdown","deadline_ms":100}"#,
            "\n",
        );
        let mut reader = Cursor::new(input.as_bytes());
        let mut output = Vec::new();
        run_stdio_worker_io(
            &mut reader,
            &mut output,
            "0.2.0",
            DEFAULT_MAX_FRAME_BYTES,
            ConfiguredStreamHandler {
                mode: "v1".to_string(),
            },
        )
        .expect("run_stdio_worker_io multiplexed");

        let lines: Vec<Value> = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines[0]["type"], json!("hello"));
        assert_eq!(
            lines[1],
            json!({"type": "stream_chunk", "id": 10, "chunk": {"seq": 0}})
        );
        assert_eq!(lines[2], json!({"type": "pong", "seq": 5}));
        assert_eq!(
            lines[3],
            json!({"type": "stream_chunk", "id": 10, "chunk": {"seq": 1}})
        );
        assert_eq!(lines[4], json!({"type": "stream_end", "id": 10}));
        assert_eq!(lines[5], json!({"type": "res", "id": 11, "ok": true}));
        assert_eq!(
            lines[6],
            json!({"type": "res", "id": 12, "ok": {"id": 12, "mode": "v2"}})
        );
        assert_eq!(
            lines.len(),
            7,
            "cancelled deferred Req(13) must be excised: {lines:?}"
        );
    }

    #[test]
    fn stdio_worker_io_handles_ignored_cancel_and_clean_eof_during_stream() {
        struct IgnoreEmitErrHandler;
        impl StdioWorkerHandler for IgnoreEmitErrHandler {
            fn capabilities(&self) -> Vec<String> {
                vec!["stream".to_string()]
            }
            fn handle(&mut self, _req: WorkerRequest) -> Result<Value, WireErrorPayload> {
                Ok(Value::Null)
            }
            fn handle_stream(
                &mut self,
                _req: WorkerRequest,
                emit: &mut dyn FnMut(Value) -> Result<(), WireErrorPayload>,
            ) -> Result<(), WireErrorPayload> {
                // Intentionally ignore Err returned by emit on Cancel/EOF and return Ok(()).
                let _ = emit(json!({ "seq": 0 }));
                let _ = emit(json!({ "seq": 1 }));
                Ok(())
            }
        }

        // 1. Handler ignoring emit Err on Cancel still emits StreamEnd with `host_cancel`.
        let input = concat!(
            r#"{"type":"req_stream","id":20,"method":"x","args":{},"initial_credits":1}"#,
            "\n",
            r#"{"type":"cancel","id":20,"reason":"host_cancel"}"#,
            "\n",
            r#"{"type":"shutdown","deadline_ms":100}"#,
            "\n",
        );
        let mut reader = Cursor::new(input.as_bytes());
        let mut output = Vec::new();
        run_stdio_worker_io(
            &mut reader,
            &mut output,
            "0.2.0",
            DEFAULT_MAX_FRAME_BYTES,
            IgnoreEmitErrHandler,
        )
        .expect("ignored cancel err");
        let lines: Vec<Value> = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines[2]["type"], json!("stream_end"));
        assert_eq!(lines[2]["id"], json!(20));
        assert_eq!(lines[2]["err"]["code"], json!("host_cancel"));

        // 2. Stdin EOF while waiting for StreamCredit exits cleanly even if stdout is BrokenPipe.
        struct BrokenAfterChunkWriter {
            writes: usize,
        }
        impl Write for BrokenAfterChunkWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.writes += 1;
                if self.writes > 2 {
                    return Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed"));
                }
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let eof_input = concat!(
            r#"{"type":"req_stream","id":21,"method":"x","args":{},"initial_credits":1}"#,
            "\n"
        );
        let mut eof_reader = Cursor::new(eof_input.as_bytes());
        let mut eof_writer = BrokenAfterChunkWriter { writes: 0 };
        run_stdio_worker_io(
            &mut eof_reader,
            &mut eof_writer,
            "0.2.0",
            DEFAULT_MAX_FRAME_BYTES,
            IgnoreEmitErrHandler,
        )
        .expect("stdin EOF during stream must exit cleanly without writing to closed pipe");
    }

    #[test]
    fn stdio_worker_io_bounds_oversized_stream_end_and_res_errors_without_exiting() {
        struct OversizedErrHandler;
        impl StdioWorkerHandler for OversizedErrHandler {
            fn capabilities(&self) -> Vec<String> {
                vec!["stream".to_string()]
            }
            fn handle(&mut self, req: WorkerRequest) -> Result<Value, WireErrorPayload> {
                if req.method == "ok" {
                    return Ok(json!({ "alive": true }));
                }
                Err(WireErrorPayload::new(
                    "worker.big_err",
                    "business",
                    "reported",
                    "never",
                    "e".repeat(2048),
                ))
            }
            fn handle_stream(
                &mut self,
                _req: WorkerRequest,
                _emit: &mut dyn FnMut(Value) -> Result<(), WireErrorPayload>,
            ) -> Result<(), WireErrorPayload> {
                Err(WireErrorPayload::new(
                    "worker.big_stream_err",
                    "business",
                    "reported",
                    "never",
                    "s".repeat(2048),
                ))
            }
        }

        let input = concat!(
            r#"{"type":"req","id":1,"method":"big_err","args":{}}"#,
            "\n",
            r#"{"type":"req_stream","id":2,"method":"big_stream","args":{},"initial_credits":1}"#,
            "\n",
            r#"{"type":"req","id":3,"method":"ok","args":{}}"#,
            "\n",
            r#"{"type":"shutdown","deadline_ms":100}"#,
            "\n",
        );
        let mut reader = Cursor::new(input.as_bytes());
        let mut output = Vec::new();
        run_stdio_worker_io(&mut reader, &mut output, "0.2.0", 1024, OversizedErrHandler)
            .expect("oversized Res(Err) and StreamEnd(Err) must downgrade without killing worker");

        let lines: Vec<Value> = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[1]["type"], json!("res"));
        assert_eq!(lines[1]["id"], json!(1));
        assert_eq!(lines[1]["err"]["code"], json!("process.protocol"));
        assert_eq!(lines[2]["type"], json!("stream_end"));
        assert_eq!(lines[2]["id"], json!(2));
        assert_eq!(lines[2]["err"]["code"], json!("process.protocol"));
        assert_eq!(
            lines[3],
            json!({"type": "res", "id": 3, "ok": {"alive": true}})
        );
    }
}
