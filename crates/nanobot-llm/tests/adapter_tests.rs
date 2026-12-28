//! Integration tests for nanobot-llm: ScriptedAdapter, BlockAssembler, LlmRuntime.

use futures_util::StreamExt;
use nanobot_llm::{
    BlockAssembler, LlmAdapter, LlmError, LlmRequest, LlmRuntime, Message, ReasoningBlock,
    RigAdapter, RetryPolicy, Role, StreamChunk, ToolCallDelta,
};

/// A one-shot HTTP server that answers every request with `status` and `body`.
fn serve_once(status_line: &str, body: &'static str) -> (String, std::thread::JoinHandle<()>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let status_line = status_line.to_string();
    let handle = std::thread::spawn(move || {
        use std::io::{Read, Write};
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        let mut buf = [0_u8; 4096];
        let _ = stream.read(&mut buf);
        // A 200 is an SSE stream: rig checks the content type before
        // framing it (an error status is a JSON body).
        let content_type = if status_line.contains(" 200 ") {
            "text/event-stream"
        } else {
            "application/json"
        };
        let response = format!(
            "{status_line}\r\nContent-Type: {content_type}\r\nConnection: close\r\n\
             Content-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(response.as_bytes());
    });
    (format!("http://{addr}/v1/"), handle)
}

/// A server that answers the first `failures` requests with `status_line` and
/// the rest with a 200 carrying `success_body`.
///
/// Returns how many requests it served, so a test can tell "retried" from "not
/// retried" apart. Non-blocking, so a client that stops early does not hang the
/// test.
fn serve_failures_then_success(
    failures: usize,
    status_line: &str,
    success_body: &'static str,
) -> (String, std::thread::JoinHandle<usize>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let status_line = status_line.to_string();
    let handle = std::thread::spawn(move || {
        use std::io::{Read, Write};
        let mut served = 0usize;
        let mut idle = 0usize;
        loop {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    idle = 0;
                    let mut buf = [0_u8; 4096];
                    let _ = stream.read(&mut buf);
                    let (line, body, content_type) = if served < failures {
                        (status_line.as_str(), "{}", "application/json")
                    } else {
                        ("HTTP/1.1 200 OK", success_body, "text/event-stream")
                    };
                    let response = format!(
                        "{line}\r\nContent-Type: {content_type}\r\nConnection: close\r\n\
                         Content-Length: {}\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes());
                    served += 1;
                }
                Err(ref error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    idle += 1;
                    if idle > 40 || served > failures + 4 {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
        served
    });
    (format!("http://{addr}/v1/"), handle)
}

/// A request that carries one user message.
fn request() -> LlmRequest {
    LlmRequest {
        model: "m".into(),
        messages: vec![Message::new(Role::User, "hi")],
        tools: vec![],
        temperature: None,
        max_tokens: None,
    }
}

#[test]
fn a_transient_failure_is_retried_and_then_succeeds() {
    let (base_url, server) = serve_failures_then_success(
        2,
        "HTTP/1.1 503 Service Unavailable",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\
         \"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
    );
    let adapter = RigAdapter::new(base_url, "key")
        .with_retry(RetryPolicy::transient(3))
        .with_sleep(std::sync::Arc::new(|_| {}));
    let mut stream = adapter.stream(request());

    let chunks = block_on(async {
        let mut out = Vec::new();
        while let Some(chunk) = stream.next().await {
            out.push(chunk);
        }
        out
    });
    let served = server.join().unwrap();

    assert_eq!(served, 3, "two failures, then the retry succeeded");
    assert!(
        chunks
            .iter()
            .any(|chunk| matches!(chunk, Ok(StreamChunk::Text(text)) if text == "ok")),
        "the successful response reached the consumer: {chunks:?}"
    );
}

#[test]
fn a_4xx_is_the_providers_answer_and_is_not_retried() {
    let (base_url, server) =
        serve_failures_then_success(3, "HTTP/1.1 404 Not Found", r#"{"error":{}}"#);
    let adapter = RigAdapter::new(base_url, "key")
        .with_retry(RetryPolicy::transient(3))
        .with_sleep(std::sync::Arc::new(|_| {}));
    let mut stream = adapter.stream(request());

    let first = block_on(async { stream.next().await });
    let served = server.join().unwrap();

    assert_eq!(served, 1, "a 404 is not retried");
    match first {
        Some(Err(LlmError::Http(message))) => assert!(message.contains("404"), "{message}"),
        other => panic!("expected an HTTP error, got {other:?}"),
    }
}

#[test]
fn the_retry_budget_bounds_the_attempts() {
    // Every request fails, so the chain stops at the budget.
    let (base_url, server) =
        serve_failures_then_success(99, "HTTP/1.1 500 Internal Server Error", "{}");
    let adapter = RigAdapter::new(base_url, "key")
        .with_retry(RetryPolicy::transient(2))
        .with_sleep(std::sync::Arc::new(|_| {}));
    let mut stream = adapter.stream(request());

    let first = block_on(async { stream.next().await });
    let served = server.join().unwrap();

    assert_eq!(served, 3, "one attempt plus two retries");
    assert!(matches!(first, Some(Err(LlmError::Http(_)))), "got {first:?}");
}

/// Drive a future on a current-thread tokio runtime.
///
/// reqwest needs a reactor, so the network tests cannot use a bare
/// `futures_executor::block_on`.
fn block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime")
        .block_on(future)
}

#[test]
fn a_non_2xx_status_is_an_http_error_not_an_empty_turn() {
    // A 404 used to be read as an SSE body: the stream either died with a
    // confusing "missing choices" error or produced a silent empty turn the
    // harness could not tell apart from the model saying nothing.
    let (base_url, server) = serve_once(
        "HTTP/1.1 404 Not Found",
        r#"{"error":{"message":"no such model"}}"#,
    );
    let adapter = RigAdapter::new(base_url, "key");
    let mut stream = adapter.stream(LlmRequest {
        model: "m".into(),
        messages: vec![Message::new(Role::User, "hi")],
        tools: vec![],
        temperature: None,
        max_tokens: None,
    });

    let mut first = None;
    block_on(async {
        if let Some(chunk) = stream.next().await {
            first = Some(chunk);
        }
    });
    server.join().unwrap();

    let err = first
        .expect("the request produces exactly one item")
        .expect_err("a 404 is an error, not an empty turn");
    match err {
        LlmError::Http(message) => {
            assert!(message.contains("404"), "{message}");
            assert!(message.contains("no such model"), "{message}");
        }
        other => panic!("expected LlmError::Http, got {other:?}"),
    }
}

#[test]
fn a_success_status_is_still_streamed() {
    // The guard must not reject a real 200: a minimal SSE stream still flows.
    let (base_url, server) = serve_once("HTTP/1.1 200 OK", "data: [DONE]\n\n");
    let adapter = RigAdapter::new(base_url, "key");
    let mut stream = adapter.stream(LlmRequest {
        model: "m".into(),
        messages: vec![Message::new(Role::User, "hi")],
        tools: vec![],
        temperature: None,
        max_tokens: None,
    });

    let mut items = Vec::new();
    block_on(async {
        while let Some(chunk) = stream.next().await {
            items.push(chunk);
        }
    });
    server.join().unwrap();

    // The 200 path yields no error (the [DONE] sentinel ends the stream).
    assert!(
        items.iter().all(|c| c.is_ok()),
        "a 200 must stream, got {items:?}"
    );
}

#[test]
fn scripted_adapter_yields_text() {
    let adapter = nanobot_llm::ScriptedAdapter::text("hello world");
    let mut runtime = LlmRuntime::new();
    runtime.register("scripted", std::sync::Arc::new(adapter));

    let mut stream = runtime.stream(
        "scripted",
        nanobot_llm::LlmRequest {
            model: "test".into(),
            messages: vec![Message::new(Role::User, "hi")],
            tools: vec![],
            temperature: None,
            max_tokens: None,
        },
    );

    let mut collected = Vec::new();
    futures_executor::block_on(async {
        while let Some(chunk) = stream.next().await {
            if let Ok(c) = chunk {
                collected.push(c);
            }
        }
    });
    assert_eq!(collected, vec![StreamChunk::Text("hello world".into())]);
}

#[test]
fn unknown_provider_yields_error() {
    let runtime = LlmRuntime::new();
    let mut stream = runtime.stream(
        "nope",
        nanobot_llm::LlmRequest {
            model: "test".into(),
            messages: vec![],
            tools: vec![],
            temperature: None,
            max_tokens: None,
        },
    );

    let mut got_err = false;
    futures_executor::block_on(async {
        while let Some(chunk) = stream.next().await {
            if let Err(LlmError::UnknownProvider(_)) = chunk {
                got_err = true;
            }
        }
    });
    assert!(got_err);
}

#[test]
fn block_assembler_reassembles_fragments() {
    let mut asm = BlockAssembler::new();
    let chunks = vec![
        StreamChunk::Text("Hello, ".into()),
        StreamChunk::Text("world!".into()),
    ];

    // No chunk marks a boundary: the block comes from `finish`.
    for c in chunks {
        asm.push(c);
    }

    let block = asm.finish().unwrap();
    assert_eq!(block.text, "Hello, world!");
    assert!(block.tool_calls.is_empty());
}

#[test]
fn block_assembler_reassembles_tool_calls() {
    let mut asm = BlockAssembler::new();
    asm.push(StreamChunk::ToolCall(ToolCallDelta {
        index: 0,
        id: Some("call_1".into()),
        name: Some("create_box".into()),
        arguments_fragment: String::from("{\"size\":"),
    }));
    asm.push(StreamChunk::ToolCall(ToolCallDelta {
        index: 0,
        id: None,
        name: None,
        arguments_fragment: String::from("10}"),
    }));

    let block = asm.finish().unwrap();
    assert_eq!(block.tool_calls.len(), 1);
    assert_eq!(block.tool_calls[0].id, "call_1");
    assert_eq!(block.tool_calls[0].name, "create_box");
    assert_eq!(block.tool_calls[0].arguments, "{\"size\":10}");
}

#[test]
fn a_streamed_tool_call_reassembles_with_usage_and_stop_reason() {
    // A real OpenAI-compatible SSE exchange: a tool call streamed in two
    // argument fragments, then the finish reason and the usage-only chunk.
    let body = "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":null,\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"measure\",\"arguments\":\"{\\\"a\\\":\"}}]},\"finish_reason\":null}]}\n\n\
data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"1}\"}}]},\"finish_reason\":null}]}\n\n\
data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n\
data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"m\",\"choices\":[],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":5,\"total_tokens\":16}}\n\n\
data: [DONE]\n\n";
    let (base_url, server) = serve_once("HTTP/1.1 200 OK", body);
    let adapter = RigAdapter::new(base_url, "key");
    let mut stream = adapter.stream(LlmRequest {
        model: "m".into(),
        messages: vec![Message::new(Role::User, "measure it")],
        tools: vec![nanobot_llm::ToolDefinition {
            name: "measure".into(),
            description: "measure the part".into(),
            parameters_schema: serde_json::json!({
                "type": "object",
                "properties": {"a": {"type": "number"}}
            }),
        }],
        temperature: None,
        max_tokens: None,
    });

    let mut assembler = BlockAssembler::new();
    let mut errors = Vec::new();
    block_on(async {
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(chunk) => assembler.push(chunk),
                Err(error) => errors.push(error),
            }
        }
    });
    server.join().unwrap();

    assert!(errors.is_empty(), "the SSE stream decoded cleanly: {errors:?}");
    let block = assembler.finish().expect("one response block");
    assert_eq!(block.text, "");
    assert_eq!(block.tool_calls.len(), 1);
    assert_eq!(block.tool_calls[0].id, "call_1");
    assert_eq!(block.tool_calls[0].name, "measure");
    assert_eq!(block.tool_calls[0].arguments, "{\"a\":1}");
    assert_eq!(
        block.usage,
        Some(nanobot_llm::Usage {
            prompt_tokens: 11,
            completion_tokens: 5,
            total_tokens: 16,
        })
    );
    assert_eq!(block.stop_reason, Some(nanobot_llm::StopReason::ToolUse));
}

/// Serve one request, capturing its full body, then answer a minimal SSE reply.
fn serve_capture() -> (String, std::thread::JoinHandle<Vec<u8>>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = std::thread::spawn(move || {
        use std::io::{Read, Write};
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = Vec::new();
        let mut buf = [0_u8; 4096];
        let mut header_end = None;
        let mut content_length = 0usize;
        loop {
            let n = stream.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            request.extend_from_slice(&buf[..n]);
            if header_end.is_none() {
                if let Some(pos) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    header_end = Some(pos + 4);
                    let headers = String::from_utf8_lossy(&request[..pos]);
                    for line in headers.lines() {
                        if let Some(rest) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                            content_length = rest.trim().parse().unwrap_or(0);
                        }
                    }
                }
            }
            if let Some(end) = header_end {
                if request.len() >= end + content_length {
                    break;
                }
            }
        }
        let body = request.split_off(header_end.unwrap_or(0)).to_vec();
        let sse = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\
                   \"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\
             Content-Length: {}\r\n\r\n{sse}",
            sse.len()
        );
        let _ = stream.write_all(response.as_bytes());
        body
    });
    (format!("http://{addr}/v1/"), handle)
}

#[test]
fn dotted_tool_names_and_reasoning_reach_the_provider_wire() {
    use nanobot_llm::{ReasoningBlock, ToolDefinition};
    use rig_core::message::{AssistantContent, Reasoning as RigReasoning};

    let decoded = AssistantContent::Reasoning(RigReasoning::new("think it through"))
        .with_native(serde_json::json!({"reasoning_content": "think it through"}));
    let AssistantContent::Reasoning(decoded) = decoded else {
        unreachable!()
    };
    let block = ReasoningBlock {
        text: "think it through".into(),
        redacted: false,
        native: decoded.native.as_ref().map(|n| serde_json::to_value(n).unwrap()),
    };
    let (base_url, server) = serve_capture();
    // A local proxy / gateway base URL hides the vendor host; the model name
    // still selects DeepSeek's wire so reasoning_content is replayed.
    let adapter = RigAdapter::new(base_url, "key");
    let mut stream = adapter.stream(LlmRequest {
        model: "deepseek-flash".into(),
        messages: vec![
            Message::user("hi"),
            Message::tool_call("call_1", "document.verify", "{}")
                .with_reasoning(vec![block]),
            Message::tool_result("call_1", "{}"),
        ],
        tools: vec![ToolDefinition {
            name: "document.verify".into(),
            description: "verify".into(),
            parameters_schema: serde_json::json!({"type": "object"}),
        }],
        temperature: None,
        max_tokens: None,
    });
    block_on(async {
        while let Some(_chunk) = stream.next().await {}
    });
    let body: serde_json::Value = serde_json::from_slice(&server.join().unwrap()).expect("json body");
    assert_eq!(body["tools"][0]["function"]["name"], "document_verify");
    let assistant = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "assistant" && m.get("tool_calls").is_some())
        .expect("assistant tool-call message");
    assert_eq!(
        assistant["reasoning_content"], "think it through",
        "messages: {}",
        serde_json::to_string(&body["messages"]).unwrap()
    );
    assert_eq!(
        assistant["tool_calls"][0]["function"]["name"],
        "document_verify"
    );
}


/// A one-shot server that captures the raw request body before answering with
/// an SSE completion.
fn serve_capturing_request(
    body: &'static str,
) -> (
    String,
    std::sync::mpsc::Receiver<String>,
    std::thread::JoinHandle<()>,
) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (sender, receiver) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        let mut buf = Vec::new();
        let mut header_end = None;
        let mut content_length = 0usize;
        let mut chunk = [0u8; 4096];
        loop {
            let read = stream.read(&mut chunk).unwrap_or(0);
            if read == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..read]);
            if header_end.is_none() {
                if let Some(position) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
                    header_end = Some(position + 4);
                    let head = String::from_utf8_lossy(&buf[..position]);
                    for line in head.lines() {
                        if let Some(value) = line
                            .to_ascii_lowercase()
                            .strip_prefix("content-length:")
                        {
                            content_length = value.trim().parse().unwrap_or(0);
                        }
                    }
                }
            }
            if let Some(end) = header_end {
                if buf.len() >= end + content_length {
                    break;
                }
            }
        }
        let start = header_end.unwrap_or(buf.len());
        let request_body = String::from_utf8_lossy(&buf[start..]).into_owned();
        let _ = sender.send(request_body);
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\
             Content-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(response.as_bytes());
    });
    (format!("http://{addr}/v1/"), receiver, handle)
}

#[test]
fn deepseek_reasoning_is_replayed_through_a_local_base_url() {
    // A gateway/local proxy hides `deepseek.com` from the base URL. The
    // adapter must still pick DeepSeek's wire so `reasoning_content` comes
    // back on the assistant turn (thinking-mode APIs reject the request
    // otherwise).
    let (base_url, captured, server) = serve_capturing_request(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\
         \"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
    );
    let adapter = RigAdapter::new(base_url, "key");
    let mut request = request();
    request.model = "deepseek-flash".into();
    request.messages = vec![
        Message::new(Role::User, "hi"),
        Message::assistant("hello")
            .with_reasoning(vec![ReasoningBlock::new("let me think")]),
        Message::new(Role::User, "again"),
    ];
    let mut stream = adapter.stream(request);
    block_on(async {
        while stream.next().await.is_some() {}
    });
    let captured = captured
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("the request body was captured");
    server.join().ok();

    let body: serde_json::Value =
        serde_json::from_str(&captured).expect("the request body is JSON");
    let assistant = body["messages"]
        .as_array()
        .expect("messages array")
        .iter()
        .find(|message| message["role"] == "assistant")
        .expect("assistant message");
    assert_eq!(
        assistant["reasoning_content"], "let me think",
        "thinking-mode reasoning must be replayed: {captured}"
    );
}
